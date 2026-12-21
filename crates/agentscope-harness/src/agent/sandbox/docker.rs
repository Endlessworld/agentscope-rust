//! Docker sandbox backend, mirroring
//! `io.agentscope.harness.agent.sandbox.impl.docker`.
//!
//! Commands run through the `docker` CLI, like the Java reference: comparable line by
//! line and dependency-free (see `history/adr.md`, B1).

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::{Error, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, warn};

use super::snapshot::SandboxSnapshot;
use super::state::{DockerSandboxState, SandboxSnapshotRef, SandboxState};
use super::workspace_spec::{ExecResult, WorkspaceSpec};
use super::{Sandbox, SandboxClient, SandboxClientOptions, SandboxSnapshotSpec};

const DEFAULT_IMAGE: &str = "ubuntu:22.04";
const DEFAULT_WORKSPACE_ROOT: &str = "/workspace";
/// Per-stream output cap, matching the Java backend.
const OUTPUT_TRUNCATE_BYTES: usize = 512 * 1024;
/// Cap for CLI plumbing output (container ids, error text).
const CLI_OUTPUT_BYTES: usize = 64 * 1024;
const CONTAINER_START_TIMEOUT_SECONDS: u64 = 60;
const CONTAINER_STOP_TIMEOUT_SECONDS: u64 = 30;
const TAR_TIMEOUT_SECONDS: u64 = 120;
const PROBE_TIMEOUT_SECONDS: u64 = 10;
const DEFAULT_EXEC_TIMEOUT_SECONDS: u64 = 120;
/// Keeps the container alive; traps SIGTERM so `docker stop` is prompt (Java parity).
const KEEP_ALIVE_COMMAND: &str = "trap 'exit 0' TERM; while :; do sleep 3600 & wait $!; done";
/// Fixed container-side wrapper for `exec`: stages the stdin script in a temp file, verifies
/// its byte count, runs it, then removes it (mirrors Java `EXEC_WRAPPER`, #2148).
const EXEC_WRAPPER: &str = "tmp=/tmp/agentscope-exec.$$; trap 'rm -f $tmp' EXIT; cat > $tmp; \
     bytes=$(wc -c < $tmp); if [ \"$bytes\" -ne \"$1\" ]; then exit 125; fi; \
     sh $tmp";

/// Factory for Docker-backed sandboxes.
#[derive(Debug, Default, Clone, Copy)]
pub struct DockerSandboxClient;

impl DockerSandboxClient {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl SandboxClient for DockerSandboxClient {
    async fn create(
        &self,
        workspace_spec: &WorkspaceSpec,
        snapshot_spec: Option<&dyn SandboxSnapshotSpec>,
        options: Option<&SandboxClientOptions>,
    ) -> Result<Box<dyn Sandbox>> {
        let options = options.cloned().unwrap_or_default();
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut state = DockerSandboxState {
            session_id: session_id.clone(),
            container_id: None,
            container_name: None,
            // The layout root is the authoritative workspace root: when a caller sets
            // `LayoutSpec::with_root(...)` but no explicit client option, the container must
            // use that root instead of the hard-coded default (#1729).
            workspace_root: options
                .workspace_root
                .clone()
                .filter(|root| !root.trim().is_empty())
                .unwrap_or_else(|| {
                    let root = workspace_spec.root.to_string_lossy().replace('\\', "/");
                    if root.trim().is_empty() {
                        DEFAULT_WORKSPACE_ROOT.to_string()
                    } else {
                        root
                    }
                }),
            image: options
                .docker_image
                .clone()
                .unwrap_or_else(|| DEFAULT_IMAGE.to_string()),
            container_owned: true,
            workspace_root_ready: false,
            memory_size_bytes: options.resource_limits.memory_limit,
            cpu_count: options.resource_limits.cpu_limit.map(|cpus| cpus as u64),
            exposed_ports: options.exposed_ports.clone(),
            network: options.network_mode.clone(),
            additional_run_args: options.additional_run_args.clone(),
            volumes: options.volumes,
            workspace_projection_hash: None,
            workspace_spec: Some(workspace_spec.clone()),
            metadata: std::collections::HashMap::new(),
            snapshot: None,
        };
        debug!(
            "[sandbox-docker] Creating new sandbox: id={}, image={}",
            state.session_id, state.image
        );
        let bound = match snapshot_spec {
            Some(spec) => Some(spec.build(&session_id)?),
            None => None,
        };
        if let Some(snapshot) = &bound {
            state.snapshot = Some(SandboxSnapshotRef::from_snapshot(snapshot.as_ref()));
        }
        let sandbox = DockerSandbox::new(SandboxState::Docker(state));
        let sandbox = match bound {
            Some(snapshot) => sandbox.with_snapshot(snapshot),
            None => sandbox,
        };
        Ok(Box::new(sandbox))
    }

    async fn resume(&self, state: &SandboxState) -> Result<Box<dyn Sandbox>> {
        match state {
            SandboxState::Docker(docker) => {
                debug!(
                    "[sandbox-docker] Resuming sandbox: id={}, containerId={:?}",
                    docker.session_id, docker.container_id
                );
                Ok(Box::new(DockerSandbox::new(state.clone())))
            }
            other => Err(Error::Other(format!(
                "Expected DockerSandboxState but got: {other:?}"
            ))),
        }
    }

    /// No-op: cleanup is handled by `DockerSandbox::shutdown()` (Java parity).
    async fn delete(&self, _sandbox: &dyn Sandbox) -> Result<()> {
        Ok(())
    }

    fn supports_retention(&self) -> bool {
        // Docker containers can be kept alive between calls (Java
        // `DockerSandboxClient#supportsRetention`).
        true
    }

    fn serialize_state(&self, state: &SandboxState) -> Result<String> {
        serde_json::to_string(state).map_err(Error::from)
    }

    fn deserialize_state(&self, json: &str) -> Result<SandboxState> {
        serde_json::from_str(json).map_err(Error::from)
    }
}

/// Docker-backed sandbox: runs shell commands inside a container through `docker exec`.
#[derive(Debug)]
pub struct DockerSandbox {
    state: SandboxState,
    running: AtomicBool,
    /// Whether the most recent `start()` attempt failed (Java `AbstractBaseSandbox#startFailed`).
    /// While set, `stop()` is a no-op so an uninitialized workspace cannot overwrite an existing
    /// snapshot.
    start_failed: AtomicBool,
    /// Workspace snapshot bound at create time (Java re-injects it from the builder on
    /// resume; the Rust `resume(state)` path has no spec, so it stays `None`).
    snapshot: Option<Arc<dyn SandboxSnapshot>>,
    /// Container id confirmed to have been created by *this* start attempt (Java
    /// `containerCreatedDuringStart`). Only this container may be removed by
    /// [`Sandbox::cleanup_after_start_failure`]; a pre-existing retained container is kept.
    container_created_during_start: Option<String>,
}

impl DockerSandbox {
    pub fn new(state: SandboxState) -> Self {
        Self {
            state,
            running: AtomicBool::new(false),
            start_failed: AtomicBool::new(false),
            snapshot: None,
            container_created_during_start: None,
        }
    }

    /// Binds a workspace snapshot used by `start`/`stop` for persistence.
    pub fn with_snapshot(mut self, snapshot: Arc<dyn SandboxSnapshot>) -> Self {
        self.snapshot = Some(snapshot);
        self
    }

    fn docker(&self) -> &DockerSandboxState {
        match &self.state {
            SandboxState::Docker(state) => state,
            other => unreachable!("DockerSandbox always holds a Docker state, found {other:?}"),
        }
    }

    fn docker_mut(&mut self) -> &mut DockerSandboxState {
        match &mut self.state {
            SandboxState::Docker(state) => state,
            other => unreachable!("DockerSandbox always holds a Docker state, found {other:?}"),
        }
    }

    /// Returns the live container id, or an error when the container is unknown.
    fn container_id(&self) -> Result<String> {
        self.docker()
            .container_id
            .clone()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::Other("Docker container is unavailable".to_string()))
    }

    /// Creates the workspace root directory inside the container.
    async fn setup_workspace(&self) -> Result<()> {
        let container_id = self.container_id()?;
        let root = self.docker().workspace_root.clone();
        run_docker_cli(30, &["exec", &container_id, "mkdir", "-p", &root]).await
    }

    /// Materializes the spec's directories and files inside the container workspace.
    ///
    /// The Java backend writes these with host `Files` calls, which cannot reach a container
    /// path; here they are materialized through `docker exec`. Materialization is idempotent,
    /// so it serves both the ephemeral-only (branch A) and the full (branch D) modes.
    async fn apply_workspace_spec(&self, spec: &WorkspaceSpec) -> Result<()> {
        let root = self.docker().workspace_root.clone();
        let mut dirs: Vec<String> = spec
            .directories
            .iter()
            .filter(|dir| !dir.trim().is_empty())
            .map(|dir| workspace_path(&root, dir))
            .collect();
        if let Some(cwd) = spec
            .working_directory
            .as_deref()
            .filter(|d| !d.trim().is_empty())
        {
            dirs.push(workspace_path(&root, cwd));
        }
        if !dirs.is_empty() {
            let mut command = String::from("mkdir -p");
            for dir in &dirs {
                command.push(' ');
                command.push_str(&shell_quote(dir));
            }
            self.exec_raw(&command, PROBE_TIMEOUT_SECONDS).await?;
        }

        for (path, content) in &spec.files {
            let target = workspace_path(&root, path);
            let parent = target
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_else(|| root.clone());
            let encoded = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                content.as_bytes(),
            );
            let command = format!(
                "mkdir -p {} && printf %s {} | base64 -d > {}",
                shell_quote(&parent),
                shell_quote(&encoded),
                shell_quote(&target)
            );
            self.exec_raw(&command, PROBE_TIMEOUT_SECONDS).await?;
        }

        if !spec.copy_in.is_empty() {
            warn!(
                "[sandbox-docker] skipping {} copy_in entries: host->container transfer is not implemented",
                spec.copy_in.len()
            );
        }
        Ok(())
    }

    /// Runs a command inside the workspace, failing the call when it exits non-zero.
    async fn exec_raw(&self, command: &str, timeout_seconds: u64) -> Result<()> {
        let result = self.exec(None, command, Some(timeout_seconds)).await?;
        if !result.is_success() {
            return Err(Error::Other(format!(
                "command failed (exit={}): {}",
                result.exit_code,
                result.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Probes whether the workspace root still exists (`test -d`), like the Java backend.
    async fn probe_workspace_root(&self) -> bool {
        let root = self.docker().workspace_root.clone();
        let command = format!("test -d {}", shell_quote(&root));
        match self.exec(None, &command, Some(PROBE_TIMEOUT_SECONDS)).await {
            Ok(result) => result.is_success(),
            Err(e) => {
                warn!("[sandbox-docker] Probe for workspace root failed, assuming lost: {e}");
                false
            }
        }
    }

    /// Ensures the backing container is running (Java parity): a running container is reused,
    /// a stopped one is restarted, and a missing/unknown one is replaced by a new container
    /// that forces a full workspace re-initialization.
    ///
    /// The recorded `container_id` is only a hint: the CLI can time out after the daemon
    /// already started a container, and a state write can be lost after `docker run`
    /// succeeded. The container is then still there under the name derived from the
    /// (persisted) sandbox session id, so an unusable id is reconciled **by name** before a
    /// new container is created: reusing it beats failing every later `docker run` with
    /// exit 125 because the name is taken.
    async fn ensure_container_running(&mut self) -> Result<()> {
        let container_id = self
            .docker()
            .container_id
            .clone()
            .filter(|id| !id.is_empty());
        if let Some(container_id) = container_id {
            match inspect_container_state(&container_id).await {
                ContainerState::Running => {
                    debug!("[sandbox-docker] Container already running: {container_id}");
                    return Ok(());
                }
                ContainerState::Stopped => {
                    debug!("[sandbox-docker] Restarting stopped container: {container_id}");
                    return run_docker_cli(
                        CONTAINER_START_TIMEOUT_SECONDS,
                        &["start", &container_id],
                    )
                    .await;
                }
                ContainerState::Unknown => {
                    warn!(
                        "[sandbox-docker] Container {container_id} not found, reconciling by name"
                    );
                    self.docker_mut().workspace_root_ready = false;
                }
            }
        }

        let container_name = self.container_name();
        match inspect_container_state(&container_name).await {
            ContainerState::Running => {
                debug!("[sandbox-docker] Adopting running container by name: {container_name}");
                self.adopt_container(&container_name);
                return Ok(());
            }
            ContainerState::Stopped => {
                debug!("[sandbox-docker] Starting existing container by name: {container_name}");
                run_docker_cli(CONTAINER_START_TIMEOUT_SECONDS, &["start", &container_name])
                    .await?;
                self.adopt_container(&container_name);
                return Ok(());
            }
            ContainerState::Unknown => {}
        }
        self.create_and_start_container().await
    }

    /// Deterministic container name for this session.
    fn container_name(&self) -> String {
        self.docker()
            .container_name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| container_name_for(&self.docker().session_id))
    }

    /// Records a container found by name as the current one.
    ///
    /// Docker accepts a name wherever an id is accepted, so the name can stand in for the
    /// id; `container_name` keeps the name visible to `shutdown`.
    fn adopt_container(&mut self, container_name: &str) {
        let state = self.docker_mut();
        state.container_id = Some(container_name.to_string());
        state.container_name = Some(container_name.to_string());
    }

    /// Runs a new detached container and records its id.
    async fn create_and_start_container(&mut self) -> Result<()> {
        let container_name = self.container_name();
        let args = build_docker_run_command(self.docker(), &container_name);
        debug!(
            "[sandbox-docker] Creating container: image={}, name={}",
            self.docker().image,
            container_name
        );

        let mut outcome = self.run_container(&args).await?;
        let mut stderr = outcome.stderr.trim().to_string();
        if outcome.exit_code == Some(125) && is_name_conflict(&stderr) {
            // A container left behind by a previous attempt holds the deterministic name.
            // Remove it (it carries no state we trust) and retry once instead of failing
            // every subsequent call with exit 125.
            warn!(
                "[sandbox-docker] Container name {container_name} is taken, removing it and retrying"
            );
            let _ = run_docker_cli(30, &["rm", "--force", &container_name]).await;
            outcome = self.run_container(&args).await?;
            stderr = outcome.stderr.trim().to_string();
        }

        let stdout = String::from_utf8_lossy(&outcome.stdout).trim().to_string();
        match outcome.exit_code {
            None => {
                return Err(Error::Other(format!(
                    "docker run timed out for image: {}",
                    self.docker().image
                )))
            }
            Some(0) => {}
            Some(code) => {
                return Err(Error::Other(format!(
                    "docker run failed (exit={code}): {stderr}"
                )))
            }
        }
        if stdout.is_empty() {
            return Err(Error::Other(format!(
                "docker run produced no container ID. stderr: {stderr}"
            )));
        }

        {
            let docker_state = self.docker_mut();
            docker_state.container_id = Some(stdout.clone());
            docker_state.container_name = Some(container_name);
        }
        // Only a container this start created may be removed after a failed start.
        self.container_created_during_start = Some(stdout.clone());
        debug!("[sandbox-docker] Container started: id={stdout}");
        Ok(())
    }

    /// Runs `docker run` with the given argv once.
    async fn run_container(&self, args: &[String]) -> Result<CliOutcome> {
        let mut command = docker_command();
        command.args(args);
        run_command(command, CONTAINER_START_TIMEOUT_SECONDS, CLI_OUTPUT_BYTES).await
    }

    /// Re-applies the host workspace projection on **every** start.
    ///
    /// The projection roots are the host definitions (`AGENTS.md`, `skills/`, `knowledge/`,
    /// ...). Replaying them unconditionally is what keeps a sandbox-side shell write from
    /// surviving: only fresh workspaces used to be projected, so a restorable snapshot
    /// carried the edited copy into the next session (#3388).
    ///
    /// `fresh_initialization` marks a workspace built from scratch in this start (Branch D,
    /// including a snapshot restore that degraded to a fresh workspace). Java #4716 needed the
    /// flag because a cold start could skip a projection whose stored hash merely looked
    /// unchanged; here [`projection_replay_required`] keeps the replay unconditional, so a
    /// fresh workspace can never skip the host definitions because of a matching hash.
    async fn replay_host_projection(&mut self, fresh_initialization: bool) -> Result<()> {
        let Some(spec) = self.docker().workspace_spec.clone() else {
            return Ok(());
        };
        let Some(payload) = projection_payload(&spec)? else {
            return Ok(());
        };
        let stored_hash = self.docker().workspace_projection_hash.clone();
        if !projection_replay_required(fresh_initialization, stored_hash.as_deref(), &payload.hash)
        {
            debug!(
                "[sandbox-docker] Host projection unchanged, skipping replay: hash={}",
                payload.hash
            );
            return Ok(());
        }
        debug!(
            "[sandbox-docker] Replaying host projection: {} files, hash={}, fresh={}",
            payload.file_count, payload.hash, fresh_initialization
        );
        let hash = payload.hash.clone();
        self.hydrate_workspace(&payload.tar_bytes).await?;
        self.docker_mut().workspace_projection_hash = Some(hash);
        Ok(())
    }

    /// Attempts to restore the workspace from the bound snapshot. Returns `true` when an
    /// archive was hydrated; `false` when no snapshot is bound, persistence is disabled, the
    /// snapshot is not restorable, or restore failed (degrading to a fresh workspace).
    async fn try_restore_snapshot(&self) -> Result<bool> {
        let Some(snapshot) = self.snapshot.clone() else {
            return Ok(false);
        };
        if !snapshot.is_persistence_enabled() {
            return Ok(false);
        }
        match snapshot.is_restorable().await {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) => {
                warn!("[sandbox-docker] Snapshot restorability check failed: {e}");
                return Ok(false);
            }
        }
        match snapshot.restore().await {
            Ok(bytes) => {
                self.setup_workspace().await?;
                self.hydrate_workspace(&bytes).await?;
                Ok(true)
            }
            Err(e) => {
                warn!("[sandbox-docker] Snapshot restore failed, falling back to fresh: {e}");
                Ok(false)
            }
        }
    }

    /// Runs the start sequence: backend preparation followed by the workspace-start branches.
    async fn start_workspace(&mut self) -> Result<()> {
        self.ensure_container_running().await?;
        let spec = self.docker().workspace_spec.clone().unwrap_or_default();

        let workspace_ready = self.docker().workspace_root_ready;
        let root_present = workspace_ready && self.probe_workspace_root().await;
        let restored_from_snapshot = if root_present {
            // Branch A: workspace preserved — re-materialize the spec entries.
            debug!("[sandbox-docker] Branch A: workspace preserved");
            self.apply_workspace_spec(&spec).await?;
            false
        } else if self.try_restore_snapshot().await? {
            // Branch B/C: workspace lost (or fresh container) but a snapshot is restorable —
            // hydrate the archive, then re-apply the spec (materialization is idempotent, so
            // non-ephemeral entries are refreshed and ephemeral entries are always re-applied).
            debug!("[sandbox-docker] Branch B/C: restored from snapshot");
            self.apply_workspace_spec(&spec).await?;
            true
        } else {
            // Branch D: fresh workspace initialization (includes a B/C start whose snapshot
            // was missing, not restorable, or failed to restore).
            debug!("[sandbox-docker] Branch D: fresh workspace initialization");
            self.setup_workspace().await?;
            self.apply_workspace_spec(&spec).await?;
            false
        };
        let fresh_initialization = is_fresh_initialization(root_present, restored_from_snapshot);

        self.docker_mut().workspace_root_ready = true;
        // Host definitions are replayed after the spec on every start, so an edited sandbox
        // copy never outlives the call that produced it.
        self.replay_host_projection(fresh_initialization).await?;
        self.running.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Records a `start()` outcome (Java `AbstractBaseSandbox#start`): a failed attempt flags
    /// the startup, clears `running`, and returns the original error unwrapped; `stop()` then
    /// skips snapshot persistence so an uninitialized workspace cannot overwrite an existing
    /// snapshot.
    fn record_start_outcome(&mut self, outcome: Result<()>) -> Result<()> {
        if outcome.is_err() {
            self.start_failed.store(true, Ordering::SeqCst);
            self.running.store(false, Ordering::SeqCst);
        }
        outcome
    }
}

#[async_trait::async_trait]
impl Sandbox for DockerSandbox {
    async fn start(&mut self) -> Result<()> {
        self.start_failed.store(false, Ordering::SeqCst);
        self.container_created_during_start = None;
        let outcome = self.start_workspace().await;
        self.record_start_outcome(outcome)
    }

    async fn stop(&mut self) -> Result<()> {
        // Java `AbstractBaseSandbox#stop`: a failed `start()` leaves the workspace uninitialized;
        // skip persist/readiness updates so the existing snapshot is not overwritten.
        if self.start_failed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let snapshot = self.snapshot.clone();
        if let Some(snapshot) = snapshot {
            // Noop snapshots report persistence disabled; skip the expensive archive step.
            if snapshot.is_persistence_enabled() {
                match self.persist_workspace().await {
                    Ok(bytes) => match snapshot.persist(&bytes).await {
                        Ok(()) => debug!(
                            "[sandbox-docker] Persisted workspace snapshot ({} bytes)",
                            bytes.len()
                        ),
                        Err(e) => warn!("[sandbox-docker] Snapshot persist failed: {e}"),
                    },
                    Err(e) => warn!("[sandbox-docker] Workspace archive failed: {e}"),
                }
            }
        }
        self.docker_mut().workspace_root_ready = true;
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        let (container_id, container_name, owned) = {
            let state = self.docker();
            (
                state.container_id.clone().filter(|id| !id.is_empty()),
                state.container_name.clone().filter(|name| !name.is_empty()),
                state.container_owned,
            )
        };
        if container_id.is_none() && container_name.is_none() {
            return Ok(());
        }
        let recorded = container_id.clone().or_else(|| container_name.clone());
        if !owned {
            let label = recorded.clone().unwrap_or_default();
            debug!("[sandbox-docker] Skipping shutdown: container is user-managed: {label}");
            return Ok(());
        }
        // Both handles are removed: the id is the container this instance recorded, the name
        // is the deterministic one that a leaked/reconciled container answers to.
        let mut targets: Vec<String> = Vec::new();
        if let Some(id) = container_id {
            targets.push(id);
        }
        if let Some(name) = container_name {
            if !targets.iter().any(|target| target == &name) {
                targets.push(name);
            }
        }
        let stop_arg = format!("--time={CONTAINER_STOP_TIMEOUT_SECONDS}");
        for target in &targets {
            if let Err(e) = run_docker_cli(
                CONTAINER_STOP_TIMEOUT_SECONDS * 2,
                &["stop", &stop_arg, target],
            )
            .await
            {
                warn!("[sandbox-docker] Failed to stop container {target}: {e}");
            }
            if let Err(e) = run_docker_cli(30, &["rm", "--force", target]).await {
                warn!("[sandbox-docker] Failed to remove container {target}: {e}");
            }
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn state(&self) -> &SandboxState {
        &self.state
    }

    fn is_start_failed(&self) -> bool {
        self.start_failed.load(Ordering::SeqCst)
    }

    async fn cleanup_after_start_failure(&mut self) -> Result<()> {
        // Destroy only the container confirmed to have been created by this start; a pre-existing
        // retained container stays untouched (Java `DockerSandbox#cleanupAfterStartFailure`).
        let created = match self.container_created_during_start.clone() {
            Some(id) => id,
            None => return Ok(()),
        };
        if !self.docker().container_owned {
            return Ok(());
        }
        let stop_arg = format!("--time={CONTAINER_STOP_TIMEOUT_SECONDS}");
        if let Err(e) = run_docker_cli(
            CONTAINER_STOP_TIMEOUT_SECONDS * 2,
            &["stop", &stop_arg, &created],
        )
        .await
        {
            warn!("[sandbox-docker] Failed to stop container {created}: {e}");
        }
        run_docker_cli(30, &["rm", "--force", &created]).await?;
        self.container_created_during_start = None;
        self.running.store(false, Ordering::SeqCst);
        if self.docker().container_id.as_deref() == Some(created.as_str()) {
            let docker_state = self.docker_mut();
            docker_state.container_id = None;
            docker_state.container_name = None;
            docker_state.workspace_root_ready = false;
            docker_state.workspace_projection_hash = None;
        }
        Ok(())
    }

    async fn exec(
        &self,
        _runtime_context: Option<&RuntimeContext>,
        command: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<ExecResult> {
        let container_id = self.container_id()?;
        let root = self.docker().workspace_root.clone();
        let timeout = timeout_seconds.unwrap_or(DEFAULT_EXEC_TIMEOUT_SECONDS);
        let script = command.as_bytes();
        let mut cli = docker_command();
        cli.args(exec_command_args(&container_id, &root, script.len()));
        let outcome =
            run_command_with_stdin(cli, timeout, OUTPUT_TRUNCATE_BYTES, Some(script.to_vec()))
                .await?;
        Ok(ExecResult {
            stdout: String::from_utf8_lossy(&outcome.stdout).into_owned(),
            stderr: outcome.stderr,
            // A timed-out command reports `-1`, the crate-wide convention (`ExecuteResponse`).
            exit_code: outcome.exit_code.unwrap_or(-1),
            truncated: outcome.truncated,
        })
    }

    async fn persist_workspace(&self) -> Result<Vec<u8>> {
        let container_id = self.container_id()?;
        let root = self.docker().workspace_root.clone();
        let mut cli = docker_command();
        cli.args(["exec", &container_id, "tar", "-cf", "-", "-C", &root, "."]);
        let outcome = run_command(cli, TAR_TIMEOUT_SECONDS, usize::MAX).await?;
        match outcome.exit_code {
            Some(0) => Ok(outcome.stdout),
            Some(code) => Err(Error::Other(format!(
                "docker tar command failed (exit={code}): {}",
                outcome.stderr.trim()
            ))),
            None => Err(Error::Other(format!(
                "docker tar command timed out for container: {container_id}"
            ))),
        }
    }

    async fn hydrate_workspace(&self, archive: &[u8]) -> Result<()> {
        let container_id = self.container_id()?;
        let root = self.docker().workspace_root.clone();
        run_docker_cli(30, &["exec", &container_id, "mkdir", "-p", &root]).await?;

        let mut cli = docker_command();
        cli.args(["exec", "-i", &container_id, "tar", "-xf", "-", "-C", &root])
            .stdin(Stdio::piped());
        let mut child = cli.spawn().map_err(Error::Io)?;
        let pid = child.id().unwrap_or(0);
        let mut stdout_stream = child.stdout.take();
        let mut stderr_stream = child.stderr.take();
        // Drain both pipes while the archive is written, otherwise a full pipe stalls `tar`.
        let drain = tokio::spawn(async move {
            let mut stdout = Vec::new();
            if let Some(stream) = stdout_stream.as_mut() {
                let _ = stream.read_to_end(&mut stdout).await;
            }
            let mut stderr = Vec::new();
            if let Some(stream) = stderr_stream.as_mut() {
                let _ = stream.read_to_end(&mut stderr).await;
            }
            stderr
        });

        let timed_out = format!("docker tar extract timed out for container: {container_id}");
        if let Some(mut stdin) = child.stdin.take() {
            let write = async {
                let _ = stdin.write_all(archive).await;
                let _ = stdin.shutdown().await;
            };
            if tokio::time::timeout(Duration::from_secs(TAR_TIMEOUT_SECONDS), write)
                .await
                .is_err()
            {
                crate::filesystem::sandbox::kill_process_tree(pid);
                let _ = child.wait().await;
                return Err(Error::Other(timed_out));
            }
        }

        let status = match tokio::time::timeout(
            Duration::from_secs(TAR_TIMEOUT_SECONDS),
            child.wait(),
        )
        .await
        {
            Ok(status) => status.map_err(Error::Io)?,
            Err(_) => {
                crate::filesystem::sandbox::kill_process_tree(pid);
                let _ = child.wait().await;
                return Err(Error::Other(timed_out));
            }
        };
        let stderr = drain.await.unwrap_or_default();
        if !status.success() {
            return Err(Error::Other(format!(
                "docker tar extract failed (exit={:?}): {}",
                status.code(),
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        Ok(())
    }
}

/// Builds the `docker run` argv for a new container (mirrors Java's `buildDockerRunCommand`).
fn build_docker_run_command(state: &DockerSandboxState, container_name: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        // `--rm` is what keeps a failed/interrupted run from leaving a container behind
        // under the deterministic name (the next `docker run` would fail with exit 125).
        "--rm".into(),
        "--name".into(),
        container_name.to_string(),
    ];

    if let Some(spec) = &state.workspace_spec {
        // Sorted so the argv stays deterministic (the spec uses a HashMap).
        let mut env: Vec<(&String, &String)> = spec.environment.iter().collect();
        env.sort();
        for (key, value) in env {
            args.push("-e".into());
            args.push(format!("{key}={value}"));
        }
    }
    if let Some(memory) = state.memory_size_bytes {
        args.push(format!("--memory={memory}"));
    }
    if let Some(cpus) = state.cpu_count {
        args.push(format!("--cpus={cpus}"));
    }
    for port in &state.exposed_ports {
        args.push("-p".into());
        args.push(format!("{port}:{port}"));
    }
    let network = state
        .network
        .as_deref()
        .map(str::trim)
        .filter(|network| !network.is_empty())
        .unwrap_or("none");
    args.push(format!("--network={network}"));
    for volume in &state.volumes {
        let mode = if volume.read_only { "ro" } else { "rw" };
        args.push("-v".into());
        args.push(format!(
            "{}:{}:{mode}",
            volume.host_path, volume.container_path
        ));
    }
    args.extend(state.additional_run_args.iter().cloned());

    args.push(state.image.clone());
    args.push("sh".into());
    args.push("-c".into());
    args.push(KEEP_ALIVE_COMMAND.into());
    args
}

/// Builds the fixed `docker exec` argv that streams the script over stdin.
///
/// The user script never enters the host argv (Windows quoting and command-line length
/// limits); the wrapper verifies the byte count before running it (#2148).
fn exec_command_args(container_id: &str, workspace_root: &str, script_bytes: usize) -> Vec<String> {
    vec![
        "exec".to_string(),
        "-i".to_string(),
        "-w".to_string(),
        workspace_root.to_string(),
        container_id.to_string(),
        "sh".to_string(),
        "-c".to_string(),
        EXEC_WRAPPER.to_string(),
        "sh".to_string(),
        script_bytes.to_string(),
    ]
}

/// Creates a `docker` CLI command with piped output and no inherited stdin.
fn docker_command() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("docker");
    // Never inherit the parent's stdin: under ACP stdio it is a pipe the client keeps open,
    // which makes the CLI wait for input instead of exiting.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Result of a `docker` CLI round trip. `exit_code == None` means the command timed out.
struct CliOutcome {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
    truncated: bool,
}

/// Reads a stream to EOF, keeping at most `cap` bytes but draining the rest so the child
/// process never blocks on a full pipe.
async fn read_capped<R>(mut stream: R, cap: usize) -> (Vec<u8>, bool)
where
    R: AsyncReadExt + Unpin,
{
    let mut collected = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if collected.len() < cap {
                    let room = cap - collected.len();
                    collected.extend_from_slice(&buf[..read.min(room)]);
                }
            }
        }
    }
    let truncated = collected.len() >= cap;
    (collected, truncated)
}

/// Runs a `docker` CLI command, draining both pipes concurrently and killing the process
/// tree on timeout (an orphaned child would otherwise hold the pipes open forever).
async fn run_command(
    command: tokio::process::Command,
    timeout_seconds: u64,
    cap: usize,
) -> Result<CliOutcome> {
    run_command_with_stdin(command, timeout_seconds, cap, None).await
}

/// Like [`run_command`], optionally streaming `stdin` bytes from a background task so a
/// large script cannot deadlock on the pipe buffer while the child waits on its output.
async fn run_command_with_stdin(
    mut command: tokio::process::Command,
    timeout_seconds: u64,
    cap: usize,
    stdin: Option<Vec<u8>>,
) -> Result<CliOutcome> {
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().map_err(Error::Io)?;
    let pid = child.id().unwrap_or(0);
    let stdout_stream = child.stdout.take();
    let stderr_stream = child.stderr.take();
    let stdin_stream = child.stdin.take();

    let stdout_task = tokio::spawn(async move {
        match stdout_stream {
            Some(stream) => read_capped(stream, cap).await,
            None => (Vec::new(), false),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_stream {
            Some(stream) => {
                let (bytes, truncated) = read_capped(stream, cap).await;
                (String::from_utf8_lossy(&bytes).into_owned(), truncated)
            }
            None => (String::new(), false),
        }
    });
    let stdin_task = tokio::spawn(async move {
        if let (Some(bytes), Some(mut pipe)) = (stdin, stdin_stream) {
            let _ = pipe.write_all(&bytes).await;
            let _ = pipe.shutdown().await;
        }
    });

    let timeout = Duration::from_secs(timeout_seconds.max(1));
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => status.map_err(Error::Io)?,
        Err(_) => {
            crate::filesystem::sandbox::kill_process_tree(pid);
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                let _ = stdout_task.await;
                let _ = stderr_task.await;
                let _ = stdin_task.await;
            })
            .await;
            return Ok(CliOutcome {
                exit_code: None,
                stdout: Vec::new(),
                stderr: "Command timed out".to_string(),
                truncated: true,
            });
        }
    };

    let (stdout, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (stderr, stderr_truncated) = stderr_task.await.unwrap_or_default();
    let _ = tokio::time::timeout(Duration::from_secs(2), stdin_task).await;
    Ok(CliOutcome {
        exit_code: status.code(),
        stdout,
        stderr,
        truncated: stdout_truncated || stderr_truncated,
    })
}

/// Runs a `docker` CLI command that must succeed, discarding its output.
async fn run_docker_cli(timeout_seconds: u64, args: &[&str]) -> Result<()> {
    let mut command = docker_command();
    command.args(args);
    let subcommand = args.first().copied().unwrap_or_default();
    let outcome = run_command(command, timeout_seconds, CLI_OUTPUT_BYTES).await?;
    match outcome.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(Error::Other(format!(
            "docker {subcommand} failed (exit={code}): {}",
            outcome.stderr.trim()
        ))),
        None => Err(Error::Other(format!("docker {subcommand} timed out"))),
    }
}

/// Container state as reported by `docker inspect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerState {
    Running,
    Stopped,
    Unknown,
}

/// Inspects a container through `docker inspect -f {{.State.Running}}`.
async fn inspect_container_state(container_id: &str) -> ContainerState {
    let mut command = docker_command();
    command.args(["inspect", "-f", "{{.State.Running}}", container_id]);
    let outcome = match run_command(command, 10, 1024).await {
        Ok(outcome) => outcome,
        Err(e) => {
            debug!("[sandbox-docker] Failed to inspect container {container_id}: {e}");
            return ContainerState::Unknown;
        }
    };
    match outcome.exit_code {
        Some(0) => match String::from_utf8_lossy(&outcome.stdout).trim() {
            "true" => ContainerState::Running,
            _ => ContainerState::Stopped,
        },
        _ => ContainerState::Unknown,
    }
}

/// Single-quotes a value for `sh -c`, escaping embedded single quotes.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Deterministic container name for a sandbox session.
fn container_name_for(session_id: &str) -> String {
    format!("agentscope-sandbox-{session_id}")
}

/// Whether `docker run` failed because the deterministic name is already taken.
///
/// The daemon answers with exit 125 and wording that changed across Docker versions
/// ("is already in use by container", "Conflict. The container name ..."), so both the
/// exit code and the text are considered by the caller; this helper is the text half.
fn is_name_conflict(stderr: &str) -> bool {
    let text = stderr.to_ascii_lowercase();
    text.contains("already in use")
        || (text.contains("container name") && text.contains("conflict"))
}

/// Builds the host-projection archive for a workspace spec, if it declares one.
fn projection_payload(spec: &WorkspaceSpec) -> Result<Option<super::helpers::ProjectionPayload>> {
    let Some(projection) = &spec.workspace_projection else {
        return Ok(None);
    };
    if projection.source_root.trim().is_empty() {
        return Ok(None);
    }
    let layout = super::layout::LayoutSpec::default()
        .with_root(spec.root.to_string_lossy().replace('\\', "/"))
        .entry(
            "workspace_projection",
            super::layout::WorkspaceEntry::WorkspaceProjection(projection.clone()),
        );
    super::helpers::WorkspaceProjectionApplier::build(&layout)
}

/// Whether this start built the workspace from scratch (Java `freshInitialization`, #4716).
///
/// True for Branch D and for Branch B/C that degraded to a fresh workspace (no restorable
/// snapshot, or its restore failed); false for a preserved workspace (Branch A) and for a
/// successful snapshot restore.
fn is_fresh_initialization(root_present: bool, restored_from_snapshot: bool) -> bool {
    !root_present && !restored_from_snapshot
}

/// Whether the host projection must be hydrated during this start.
///
/// Unconditional on purpose: a fresh workspace has no host copy to keep (Java #4716: a cold
/// start must never skip a projection because the stored hash happens to match), and a
/// preserved or snapshot-restored workspace must not keep a sandbox-side rewrite of
/// `AGENTS.md` / `skills/` either (#3388). Keeping the decision in one place means any future
/// hash-based skip has to honour both rules.
fn projection_replay_required(
    _fresh_initialization: bool,
    _stored_hash: Option<&str>,
    _current_hash: &str,
) -> bool {
    true
}

/// Joins a container-absolute workspace root with a workspace-relative path.
fn workspace_path(root: &str, relative: &str) -> String {
    let relative = relative.replace('\\', "/");
    format!(
        "{}/{}",
        root.trim_end_matches('/'),
        relative.trim_start_matches('/')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::sandbox::{LocalSandboxState, VolumeMount};

    fn sample_state() -> DockerSandboxState {
        DockerSandboxState {
            session_id: "session-1".to_string(),
            container_id: None,
            container_name: None,
            workspace_root: DEFAULT_WORKSPACE_ROOT.to_string(),
            image: DEFAULT_IMAGE.to_string(),
            container_owned: true,
            workspace_root_ready: false,
            memory_size_bytes: None,
            cpu_count: None,
            exposed_ports: Vec::new(),
            network: None,
            additional_run_args: Vec::new(),
            volumes: Vec::new(),
            workspace_projection_hash: None,
            workspace_spec: None,
            metadata: std::collections::HashMap::new(),
            snapshot: None,
        }
    }

    #[tokio::test]
    async fn client_creates_state_from_options() {
        let client = DockerSandboxClient::new();
        let mut options = SandboxClientOptions {
            docker_image: Some("python:3.12-slim".to_string()),
            workspace_root: Some("/home/agent/workspace".to_string()),
            network_mode: Some("bridge".to_string()),
            exposed_ports: vec![8080],
            additional_run_args: vec!["--init".to_string()],
            ..Default::default()
        };
        options.resource_limits.memory_limit = Some(512 * 1024 * 1024);
        options.resource_limits.cpu_limit = Some(2.0);

        let spec = WorkspaceSpec::new("/ignored").with_directory("src");
        let sandbox = client.create(&spec, None, Some(&options)).await.unwrap();
        match sandbox.state() {
            SandboxState::Docker(state) => {
                assert_eq!(state.image, "python:3.12-slim");
                assert_eq!(state.workspace_root, "/home/agent/workspace");
                assert_eq!(state.network.as_deref(), Some("bridge"));
                assert_eq!(state.exposed_ports, vec![8080]);
                assert_eq!(state.memory_size_bytes, Some(512 * 1024 * 1024));
                assert_eq!(state.cpu_count, Some(2));
                assert!(state.container_owned);
                assert!(!state.workspace_root_ready);
                assert_eq!(
                    state.workspace_spec.as_ref().unwrap().directories,
                    vec!["src"]
                );
            }
            other => panic!("expected Docker state, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn client_defaults_image_and_workspace_root() {
        let client = DockerSandboxClient::new();
        let sandbox = client
            .create(&WorkspaceSpec::default(), None, None)
            .await
            .unwrap();
        match sandbox.state() {
            SandboxState::Docker(state) => {
                assert_eq!(state.image, DEFAULT_IMAGE);
                assert_eq!(state.workspace_root, DEFAULT_WORKSPACE_ROOT);
                assert!(state.container_id.is_none());
            }
            other => panic!("expected Docker state, got {other:?}"),
        }
    }

    /// The layout root is the authority when no client option overrides it (#1729): the
    /// prompt and the container must agree on the workspace root.
    #[tokio::test]
    async fn client_takes_the_workspace_root_from_the_layout() {
        let client = DockerSandboxClient::new();
        let spec = WorkspaceSpec::new("/home/agent/ws");
        let sandbox = client.create(&spec, None, None).await.unwrap();
        match sandbox.state() {
            SandboxState::Docker(state) => assert_eq!(state.workspace_root, "/home/agent/ws"),
            other => panic!("expected Docker state, got {other:?}"),
        }

        // An explicit client option still wins.
        let options = SandboxClientOptions {
            workspace_root: Some("/opt/ws".to_string()),
            ..Default::default()
        };
        let sandbox = client
            .create(&WorkspaceSpec::new("/home/agent/ws"), None, Some(&options))
            .await
            .unwrap();
        match sandbox.state() {
            SandboxState::Docker(state) => assert_eq!(state.workspace_root, "/opt/ws"),
            other => panic!("expected Docker state, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn client_resume_rejects_other_backends() {
        let client = DockerSandboxClient::new();
        let state = SandboxState::Local(LocalSandboxState {
            session_id: "s".to_string(),
            temp_dir: "/tmp/s".to_string(),
            workspace_root_ready: false,
            workspace_projection_hash: None,
            metadata: std::collections::HashMap::new(),
            snapshot: None,
        });
        assert!(client.resume(&state).await.is_err());
        assert!(client
            .resume(&SandboxState::Docker(sample_state()))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn client_state_round_trips_through_json() {
        let client = DockerSandboxClient::new();
        let state = SandboxState::Docker(DockerSandboxState {
            container_id: Some("abc123".to_string()),
            ..sample_state()
        });
        let json = client.serialize_state(&state).unwrap();
        let restored = client.deserialize_state(&json).unwrap();
        assert_eq!(restored.session_id(), "session-1");
        match restored {
            SandboxState::Docker(restored) => {
                assert_eq!(restored.container_id.as_deref(), Some("abc123"));
                assert!(restored.container_owned);
            }
            other => panic!("expected Docker state, got {other:?}"),
        }
    }

    #[test]
    fn run_command_defaults_network_and_keepalive() {
        let args = build_docker_run_command(&sample_state(), "agentscope-sandbox-session-1");
        assert_eq!(
            &args[..5],
            [
                "run",
                "-d",
                "--rm",
                "--name",
                "agentscope-sandbox-session-1"
            ]
        );
        assert!(args.contains(&"--network=none".to_string()));
        assert_eq!(args[args.len() - 4], DEFAULT_IMAGE);
        assert_eq!(&args[args.len() - 3..], ["sh", "-c", KEEP_ALIVE_COMMAND]);
    }

    #[test]
    fn container_names_are_deterministic_per_session() {
        assert_eq!(
            container_name_for("s-1"),
            "agentscope-sandbox-s-1",
            "the name is what lets a new instance adopt a leaked container"
        );
        let state = sample_state();
        let sandbox = DockerSandbox::new(SandboxState::Docker(state.clone()));
        assert_eq!(
            sandbox.container_name(),
            container_name_for(&state.session_id)
        );

        let mut named = state.clone();
        named.container_name = Some("explicit-name".to_string());
        let sandbox = DockerSandbox::new(SandboxState::Docker(named));
        assert_eq!(sandbox.container_name(), "explicit-name");
    }

    #[test]
    fn name_conflict_is_recognised_across_docker_wordings() {
        assert!(is_name_conflict(
            "docker: Error response from daemon: Conflict. The container name \"/agentscope-sandbox-s-1\" is already in use by container \"abc\"."
        ));
        assert!(is_name_conflict(
            "The container name \"/x\" is already in use by container\n"
        ));
        assert!(!is_name_conflict("no such image: ubuntu:22.04"));
        assert!(!is_name_conflict(""));
    }

    #[test]
    fn projection_payload_carries_the_host_definition_files() {
        let root = std::env::temp_dir().join(format!(
            "asr_docker_projection_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(root.join("skills/demo")).unwrap();
        std::fs::write(root.join("AGENTS.md"), "# Host rules").unwrap();
        std::fs::write(root.join("skills/demo/SKILL.md"), "# Skill").unwrap();

        let spec = WorkspaceSpec {
            workspace_projection: Some(crate::agent::sandbox::WorkspaceProjectionEntry {
                ephemeral: false,
                source_root: root.to_string_lossy().replace('\\', "/"),
                include_roots: vec!["AGENTS.md".to_string(), "skills".to_string()],
            }),
            ..WorkspaceSpec::default()
        };
        let payload = projection_payload(&spec).unwrap().expect("projection");
        assert_eq!(payload.file_count, 2, "AGENTS.md + skills/demo/SKILL.md");
        let archive = String::from_utf8_lossy(&payload.tar_bytes).into_owned();
        assert!(archive.contains("AGENTS.md"));
        assert!(archive.contains("# Host rules"));

        // No projection declared → nothing to replay.
        assert!(projection_payload(&WorkspaceSpec::default())
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fresh_workspace_never_skips_the_projection_on_a_matching_hash() {
        // Branch D (no preserved workspace, no snapshot restored) is a fresh initialization;
        // a degraded snapshot restore lands here too because try_restore_snapshot reported no
        // restore. Branch A (preserved) and a successful snapshot restore are not fresh.
        assert!(is_fresh_initialization(false, false));
        assert!(!is_fresh_initialization(false, true));
        assert!(!is_fresh_initialization(true, false));

        // A cold start must replay the host projection even when the stored hash matches the
        // current one (Java #4716): the workspace has no host copy to keep.
        assert!(projection_replay_required(true, Some("same"), "same"));
        // Preserved and snapshot-restored workspaces keep the unconditional replay, so a
        // sandbox-side rewrite of AGENTS.md cannot survive into the next start (#3388).
        assert!(projection_replay_required(false, Some("same"), "same"));
        assert!(projection_replay_required(false, Some("old"), "new"));
        assert!(projection_replay_required(false, None, "new"));
    }

    #[test]
    fn run_command_includes_limits_ports_volumes_and_env() {
        let mut state = sample_state();
        state.image = "alpine:3".to_string();
        state.network = Some(" bridge ".to_string());
        state.memory_size_bytes = Some(1024);
        state.cpu_count = Some(2);
        state.exposed_ports = vec![8080, 9090];
        state.additional_run_args = vec!["--init".to_string()];
        state.volumes = vec![VolumeMount {
            host_path: "/host/data".to_string(),
            container_path: "/workspace/data".to_string(),
            read_only: true,
        }];
        state.workspace_spec = Some(
            WorkspaceSpec::new("/workspace")
                .with_env("B", "2")
                .with_env("A", "1"),
        );

        let args = build_docker_run_command(&state, "name");
        assert_eq!(args.iter().filter(|arg| arg.as_str() == "-e").count(), 2);
        assert!(args.contains(&"--memory=1024".to_string()));
        assert!(args.contains(&"--cpus=2".to_string()));
        assert!(args.contains(&"--network=bridge".to_string()));
        assert!(args.contains(&"8080:8080".to_string()));
        assert!(args.contains(&"9090:9090".to_string()));
        assert!(args.contains(&"/host/data:/workspace/data:ro".to_string()));
        assert!(args.contains(&"--init".to_string()));
        let image_index = args.iter().position(|arg| arg == "alpine:3").unwrap();
        assert!(args.iter().position(|arg| arg == "A=1").unwrap() < image_index);
        assert!(args.iter().position(|arg| arg == "--init").unwrap() < image_index);
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("/workspace/it's"), "'/workspace/it'\\''s'");
    }

    #[test]
    fn workspace_path_joins_relative_paths() {
        assert_eq!(
            workspace_path("/workspace", "src/main.rs"),
            "/workspace/src/main.rs"
        );
        assert_eq!(workspace_path("/workspace/", "/src"), "/workspace/src");
        assert_eq!(workspace_path("/", "a"), "/a");
        assert_eq!(
            workspace_path("/workspace", "src\\main.rs"),
            "/workspace/src/main.rs"
        );
    }

    #[test]
    fn docker_client_supports_retention() {
        assert!(DockerSandboxClient::new().supports_retention());
    }

    #[tokio::test]
    async fn retained_start_failure_does_not_delete_a_preexisting_container() {
        // A failed start under RETAIN must only clean up the container this start created; the
        // retained container keeps its id, name and readiness.
        let mut state = sample_state();
        state.container_id = Some("old-container".to_string());
        state.container_name = Some("agentscope-sandbox-session-1".to_string());
        state.workspace_root_ready = true;
        state.workspace_projection_hash = Some("hash".to_string());
        let mut sandbox = DockerSandbox::new(SandboxState::Docker(state));

        assert!(sandbox
            .record_start_outcome(Err(Error::Other("start failed".to_string())))
            .is_err());
        assert!(sandbox.is_start_failed());
        // No container was created by this start, so cleanup must not touch anything.
        sandbox.cleanup_after_start_failure().await.unwrap();
        assert!(sandbox.container_created_during_start.is_none());
        assert_eq!(
            sandbox.docker().container_id.as_deref(),
            Some("old-container")
        );
        assert_eq!(
            sandbox.docker().container_name.as_deref(),
            Some("agentscope-sandbox-session-1")
        );
        assert!(sandbox.docker().workspace_root_ready);
        assert_eq!(
            sandbox.docker().workspace_projection_hash.as_deref(),
            Some("hash")
        );
        assert!(sandbox.docker().container_owned);
    }

    #[tokio::test]
    async fn commands_require_a_container() {
        let sandbox = DockerSandbox::new(SandboxState::Docker(sample_state()));
        assert!(sandbox.exec(None, "echo hi", Some(1)).await.is_err());
        assert!(sandbox.persist_workspace().await.is_err());
        assert!(sandbox.hydrate_workspace(b"not-a-tar").await.is_err());
    }

    #[tokio::test]
    async fn stop_marks_workspace_ready_and_shutdown_is_noop_without_container() {
        let mut sandbox = DockerSandbox::new(SandboxState::Docker(sample_state()));
        sandbox.stop().await.unwrap();
        assert!(sandbox.state().is_workspace_root_ready());
        assert!(!sandbox.is_running());
        sandbox.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn create_binds_snapshot_spec_and_restore_degrades_without_archive() {
        use super::super::snapshot::{LocalSnapshotSpec, NoopSandboxSnapshot};
        use std::sync::Arc;

        // No snapshot bound.
        let bare = DockerSandbox::new(SandboxState::Docker(sample_state()));
        assert!(!bare.try_restore_snapshot().await.unwrap());

        // Noop snapshot: persistence disabled → no restore attempt.
        let noop = DockerSandbox::new(SandboxState::Docker(sample_state()))
            .with_snapshot(Arc::new(NoopSandboxSnapshot));
        assert!(!noop.try_restore_snapshot().await.unwrap());

        // Local snapshot with no archive on disk → not restorable.
        let dir = std::env::temp_dir().join(format!("asr_docker_snap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spec = LocalSnapshotSpec::new(dir.to_string_lossy().to_string());
        let local = DockerSandbox::new(SandboxState::Docker(sample_state()))
            .with_snapshot(spec.build("sess").unwrap());
        assert!(!local.try_restore_snapshot().await.unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_skips_archive_for_noop_snapshot_without_container() {
        use super::super::snapshot::NoopSandboxSnapshot;
        use std::sync::Arc;
        // Persistence disabled → stop must not attempt `persist_workspace` (which would fail
        // without a container), so it completes cleanly.
        let mut sandbox = DockerSandbox::new(SandboxState::Docker(sample_state()))
            .with_snapshot(Arc::new(NoopSandboxSnapshot));
        sandbox.stop().await.unwrap();
        assert!(!sandbox.is_running());
    }

    /// Snapshot double that records how many times `persist` was called.
    #[derive(Debug, Default)]
    struct RecordingSnapshot {
        persisted: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SandboxSnapshot for RecordingSnapshot {
        async fn persist(&self, _workspace_archive: &[u8]) -> Result<()> {
            self.persisted
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

    #[tokio::test]
    async fn stop_after_failed_start_keeps_existing_snapshot_and_readiness() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        let snapshot = Arc::new(RecordingSnapshot::default());
        let mut sandbox = DockerSandbox::new(SandboxState::Docker(sample_state()))
            .with_snapshot(snapshot.clone());

        // A failed `start()` records the failure, clears `running`, and returns the original
        // error unwrapped (Java `AbstractBaseSandbox#start`).
        let err = sandbox
            .record_start_outcome(Err(Error::Other("docker run failed".to_string())))
            .expect_err("the original start error must be propagated");
        assert_eq!(err.to_string(), "docker run failed");
        assert!(sandbox.is_start_failed());
        assert!(!sandbox.is_running());

        // Cleanup calls `stop()`: the uninitialized workspace must not overwrite the existing
        // snapshot nor flip the workspace readiness.
        sandbox.stop().await.unwrap();
        assert_eq!(snapshot.persisted.load(Ordering::SeqCst), 0);
        assert!(!sandbox.state().is_workspace_root_ready());
        assert!(sandbox.is_start_failed());
        assert!(!sandbox.is_running());
    }

    #[test]
    fn exec_command_args_streams_the_script_over_stdin() {
        let args = exec_command_args("cid-1", "/workspace", 42);
        assert_eq!(
            args,
            vec![
                "exec".to_string(),
                "-i".to_string(),
                "-w".to_string(),
                "/workspace".to_string(),
                "cid-1".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                EXEC_WRAPPER.to_string(),
                "sh".to_string(),
                "42".to_string(),
            ]
        );
        // The user script never enters the host argv: the only payload is the byte count.
        assert!(args.iter().all(|arg| !arg.contains("echo")));
    }

    #[test]
    fn exec_wrapper_verifies_byte_count_and_cleans_up() {
        assert!(EXEC_WRAPPER.contains("trap 'rm -f $tmp' EXIT"));
        assert!(EXEC_WRAPPER.contains("cat > $tmp"));
        assert!(EXEC_WRAPPER.contains("wc -c < $tmp"));
        assert!(EXEC_WRAPPER.contains("exit 125"));
        assert!(EXEC_WRAPPER.ends_with("sh $tmp"));
    }

    #[tokio::test]
    async fn run_command_with_stdin_delivers_the_script_to_the_child() {
        let mut command = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/c", "findstr", "."]);
            c
        } else {
            tokio::process::Command::new("cat")
        };
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let outcome =
            run_command_with_stdin(command, 10, 64 * 1024, Some(b"hello-stdin\n".to_vec()))
                .await
                .unwrap();
        assert_eq!(outcome.exit_code, Some(0));
        assert!(
            String::from_utf8_lossy(&outcome.stdout).contains("hello-stdin"),
            "stdout was {:?}",
            String::from_utf8_lossy(&outcome.stdout)
        );
    }
}
