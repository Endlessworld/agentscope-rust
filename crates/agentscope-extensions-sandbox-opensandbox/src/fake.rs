//! Offline fake [`OpenSandboxSdk`] for tests.
//!
//! Records every call so lifecycle tests can assert ordering and counts (create / connect /
//! renew / kill / exec / read / write / close) and can inject failures: connect errors
//! (including the provider 404 that is the *only* trigger for a rebuild), renew failures, kill
//! failures, and exec failures.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentscope_extensions_sandbox::{
    RemoteExecOutput, SandboxErrorCode, SandboxExtensionError, SandboxResult,
};

use crate::options::OpenSandboxSettings;
use crate::sdk::{OpenSandboxCreation, OpenSandboxHandle, OpenSandboxSdk};

/// One recorded fake-SDK call (kind + primary argument).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeCall {
    /// `create` (creation image).
    Create(String),
    /// `connect` (sandbox id).
    Connect(String),
    /// `kill` (sandbox id).
    Kill(String),
    /// `handle.exec` (sandbox id, command, working directory, timeout seconds).
    Exec(String, String, String, u64),
    /// `handle.read` (sandbox id, absolute path).
    Read(String, String),
    /// `handle.write` (sandbox id, absolute path, byte length).
    Write(String, String, usize),
    /// `handle.renew` (sandbox id, timeout seconds).
    Renew(String, u64),
    /// `handle.close` (sandbox id).
    Close(String),
}

/// Shared fake-SDK state injected by the test.
#[derive(Debug, Default)]
pub struct FakeSdkState {
    /// Every call, in order.
    pub calls: Vec<FakeCall>,
    /// Result of the next `exec` call (consumed in order; once exhausted the default
    /// `{exit 0, stdout: "ok", stderr: ""}` applies).
    pub exec_outputs: HashMap<String, RemoteExecOutput>,
    /// Optional error returned by `exec` for a command containing the key.
    pub exec_errors: HashMap<String, SandboxExtensionError>,
    /// Queue of errors returned by `connect` (consumed per call).
    pub connect_errors: Vec<SandboxExtensionError>,
    /// Error returned by every `renew` when set.
    pub renew_error: Option<SandboxExtensionError>,
    /// Error returned by every `kill` when set.
    pub kill_error: Option<SandboxExtensionError>,
    /// Files written through `write`, mirrored in `read`.
    pub files: HashMap<String, Vec<u8>>,
}

/// Offline fake SDK (cheap to clone: state is shared).
#[derive(Debug, Clone)]
pub struct FakeOpenSandboxSdk {
    state: Arc<Mutex<FakeSdkState>>,
    created: Arc<AtomicUsize>,
    connect_calls: Arc<AtomicUsize>,
    kill_calls: Arc<AtomicUsize>,
    renew_calls: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
}

impl FakeOpenSandboxSdk {
    /// Creates an empty fake (no injected failures).
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeSdkState::default())),
            created: Arc::new(AtomicUsize::new(0)),
            connect_calls: Arc::new(AtomicUsize::new(0)),
            kill_calls: Arc::new(AtomicUsize::new(0)),
            renew_calls: Arc::new(AtomicUsize::new(0)),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Runs `f` over the shared state.
    pub fn with_state<R>(&self, f: impl FnOnce(&mut FakeSdkState) -> R) -> R {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    /// Every recorded call.
    pub fn calls(&self) -> Vec<FakeCall> {
        self.with_state(|state| state.calls.clone())
    }

    /// Count of `create` calls.
    pub fn created_count(&self) -> usize {
        self.created.load(Ordering::SeqCst)
    }

    /// Count of `connect` calls.
    pub fn connect_count(&self) -> usize {
        self.connect_calls.load(Ordering::SeqCst)
    }

    /// Count of `kill` calls.
    pub fn kill_count(&self) -> usize {
        self.kill_calls.load(Ordering::SeqCst)
    }

    /// Count of `renew` calls.
    pub fn renew_count(&self) -> usize {
        self.renew_calls.load(Ordering::SeqCst)
    }

    /// Enqueues a connect error (consumed by the next `connect`).
    pub fn push_connect_error(&self, error: SandboxExtensionError) {
        self.with_state(|state| state.connect_errors.push(error));
    }

    /// Enqueues a provider 404 for the next `connect` (not found).
    pub fn push_connect_not_found(&self) {
        self.push_connect_error(SandboxExtensionError::Http {
            status: 404,
            body: "sandbox not found".to_string(),
        });
    }

    /// Enqueues a transport error for the next `connect`.
    pub fn push_connect_transport_error(&self) {
        self.push_connect_error(SandboxExtensionError::Transport(
            "connection refused".to_string(),
        ));
    }

    /// Makes every `renew` fail with `error`.
    pub fn set_renew_error(&self, error: SandboxExtensionError) {
        self.with_state(|state| state.renew_error = Some(error));
    }

    /// Makes every `kill` fail with `error`.
    pub fn set_kill_error(&self, error: SandboxExtensionError) {
        self.with_state(|state| state.kill_error = Some(error));
    }

    /// Makes `exec` fail for commands containing `needle`.
    pub fn set_exec_error(&self, needle: impl Into<String>, error: SandboxExtensionError) {
        self.with_state(|state| {
            state.exec_errors.insert(needle.into(), error);
        });
    }

    /// Fixes the output of `exec` for commands containing `needle`.
    pub fn set_exec_output(&self, needle: impl Into<String>, output: RemoteExecOutput) {
        self.with_state(|state| {
            state.exec_outputs.insert(needle.into(), output);
        });
    }

    /// Prepopulates a remote file (so `read` succeeds without a `write`).
    pub fn seed_file(&self, absolute_path: impl Into<String>, content: impl Into<Vec<u8>>) {
        self.with_state(|state| {
            state.files.insert(absolute_path.into(), content.into());
        });
    }

    /// Whether any handle was closed.
    pub fn any_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Whether a handle with `id` was closed.
    pub fn was_closed(&self, id: &str) -> bool {
        self.calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Close(closed) if closed == id))
    }
}

impl Default for FakeOpenSandboxSdk {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl OpenSandboxSdk for FakeOpenSandboxSdk {
    async fn create(
        &self,
        creation: &OpenSandboxCreation,
        _settings: &OpenSandboxSettings,
    ) -> SandboxResult<Arc<dyn OpenSandboxHandle>> {
        let index = self.created.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!("sbx-{index}");
        self.with_state(|state| state.calls.push(FakeCall::Create(creation.image.clone())));
        self.closed.store(false, Ordering::SeqCst);
        Ok(Arc::new(FakeHandle {
            sdk: self.clone(),
            id,
        }))
    }

    async fn connect(
        &self,
        sandbox_id: &str,
        _settings: &OpenSandboxSettings,
    ) -> SandboxResult<Arc<dyn OpenSandboxHandle>> {
        self.connect_calls.fetch_add(1, Ordering::SeqCst);
        self.with_state(|state| {
            state.calls.push(FakeCall::Connect(sandbox_id.to_string()));
            if !state.connect_errors.is_empty() {
                let error = state.connect_errors.remove(0);
                return Err(error);
            }
            Ok(())
        })?;
        Ok(Arc::new(FakeHandle {
            sdk: self.clone(),
            id: sandbox_id.to_string(),
        }))
    }

    async fn kill(&self, sandbox_id: &str, _settings: &OpenSandboxSettings) -> SandboxResult<()> {
        self.kill_calls.fetch_add(1, Ordering::SeqCst);
        self.with_state(|state| {
            state.calls.push(FakeCall::Kill(sandbox_id.to_string()));
            match &state.kill_error {
                Some(error) => Err(clone_error(error)),
                None => Ok(()),
            }
        })
    }
}

/// Clones the cloneable error variants used by the fake's injected failures.
fn clone_error(error: &SandboxExtensionError) -> SandboxExtensionError {
    match error {
        SandboxExtensionError::Configuration(msg) => {
            SandboxExtensionError::Configuration(msg.clone())
        }
        SandboxExtensionError::Runtime(code, msg) => {
            SandboxExtensionError::Runtime(*code, msg.clone())
        }
        SandboxExtensionError::Transport(msg) => SandboxExtensionError::Transport(msg.clone()),
        SandboxExtensionError::Http { status, body } => SandboxExtensionError::Http {
            status: *status,
            body: body.clone(),
        },
        SandboxExtensionError::Serialization(msg) => {
            SandboxExtensionError::Serialization(msg.clone())
        }
        SandboxExtensionError::Unsupported(msg) => SandboxExtensionError::Unsupported(msg.clone()),
    }
}

/// Handle handed out by [`FakeOpenSandboxSdk`].
#[derive(Debug)]
struct FakeHandle {
    sdk: FakeOpenSandboxSdk,
    id: String,
}

#[async_trait::async_trait]
impl OpenSandboxHandle for FakeHandle {
    fn id(&self) -> &str {
        &self.id
    }

    async fn exec(
        &self,
        command: &str,
        working_directory: &str,
        timeout_seconds: u64,
    ) -> SandboxResult<RemoteExecOutput> {
        self.sdk.with_state(|state| {
            state.calls.push(FakeCall::Exec(
                self.id.clone(),
                command.to_string(),
                working_directory.to_string(),
                timeout_seconds,
            ));
            if let Some(error) = state
                .exec_errors
                .iter()
                .find(|(needle, _)| command.contains(needle.as_str()))
                .map(|(_, error)| clone_error(error))
            {
                return Err(error);
            }
            if let Some(output) = state
                .exec_outputs
                .iter()
                .find(|(needle, _)| command.contains(needle.as_str()))
                .map(|(_, output)| output.clone())
            {
                return Ok(output);
            }
            // Emulate `tar [excludes] -cf <archive> -C <root> .`: the archive appears on the
            // fake filesystem so the subsequent `handle.read(<archive>)` succeeds.
            if let Some(archive_path) = tar_archive_target(command) {
                state.files.insert(archive_path, FAKE_ARCHIVE.to_vec());
            }
            Ok(RemoteExecOutput::new(0, "ok".to_string(), String::new()))
        })
    }

    async fn read(&self, absolute_path: &str) -> SandboxResult<Vec<u8>> {
        self.sdk.with_state(|state| {
            state
                .calls
                .push(FakeCall::Read(self.id.clone(), absolute_path.to_string()));
            match state.files.get(absolute_path) {
                Some(content) => Ok(content.clone()),
                None => Err(SandboxExtensionError::Http {
                    status: 404,
                    body: format!("no such file: {absolute_path}"),
                }),
            }
        })
    }

    async fn write(&self, absolute_path: &str, content: &[u8]) -> SandboxResult<()> {
        if !absolute_path.starts_with('/') {
            return Err(SandboxExtensionError::Configuration(format!(
                "OpenSandbox file path must be absolute: {absolute_path}"
            )));
        }
        self.sdk.with_state(|state| {
            state.calls.push(FakeCall::Write(
                self.id.clone(),
                absolute_path.to_string(),
                content.len(),
            ));
            state
                .files
                .insert(absolute_path.to_string(), content.to_vec());
            Ok(())
        })
    }

    async fn renew(&self, timeout_seconds: u64) -> SandboxResult<()> {
        self.sdk.renew_calls.fetch_add(1, Ordering::SeqCst);
        self.sdk.with_state(|state| {
            state
                .calls
                .push(FakeCall::Renew(self.id.clone(), timeout_seconds));
            match &state.renew_error {
                Some(error) => Err(clone_error(error)),
                None => Ok(()),
            }
        })
    }

    async fn close(&self) -> SandboxResult<()> {
        self.sdk.closed.store(true, Ordering::SeqCst);
        self.sdk
            .with_state(|state| state.calls.push(FakeCall::Close(self.id.clone())));
        Ok(())
    }
}

/// Archive bytes the fake materializes for a `tar ... -cf <archive> ...` command.
pub const FAKE_ARCHIVE: &[u8] = b"fake-tar-archive";

/// Extracts the archive path from a `tar ... -cf <path> ...` command (file output only;
/// `tar ... -cf -` writes to stdout and yields `None`).
fn tar_archive_target(command: &str) -> Option<String> {
    let mut tokens = command.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "-cf" {
            return tokens
                .next()
                .filter(|path| path.starts_with('/'))
                .map(str::to_string);
        }
    }
    None
}

/// Convenience: an `ExecStatusUnknown` error used by tests injecting exec failures.
pub fn exec_failure(message: &str) -> SandboxExtensionError {
    SandboxExtensionError::Runtime(SandboxErrorCode::CommandExecutionError, message.to_string())
}
