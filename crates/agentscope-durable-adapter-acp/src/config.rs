//! Configuration for the ACP harness adapter and executor.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use agentscope_durable::{DurableError, Result};
use serde::{Deserialize, Serialize};

/// `HarnessAdapter::harness_type()` for this crate.
pub const HARNESS_TYPE: &str = "acp";
/// `AdapterCapabilities::state_version` for this crate; a checkpoint is only restorable under it.
pub const STATE_VERSION: &str = "acp-adapter/1";
/// Default `definition_version` used when the host builds the thread binding.
pub const DEFAULT_DEFINITION_VERSION: &str = "acp/1";
/// Default tool name an `AcpAgentExecutor` answers to.
pub const DEFAULT_TOOL_NAME: &str = "acp";
/// Default harness name (`acp:<profile-id>` is the per-agent form).
pub const DEFAULT_HARNESS: &str = "acp";

/// How long a turn waits for the user to answer an interaction before the wait expires.
pub const DEFAULT_INTERACT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a cancelled prompt may take to answer before the peer is dropped.
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(10);
/// How often the adapter renews its lease and polls the turn's control state.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Lease TTL the adapter renews under (matches durable's default claim TTL).
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(30);
/// How long `initialize` / `session/new` / `session/load` may take.
pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// The shortest heartbeat the adapter accepts.
pub const MIN_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// One ACP agent this process can talk to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpAgentProfile {
    /// Stable id; it names the harness (`acp:<id>`) and is recorded in the checkpoint.
    pub id: String,
    /// Executable and its arguments (stdio transport).
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl AcpAgentProfile {
    /// Builds a profile for `command[0]` with the rest as arguments.
    pub fn new(
        id: impl Into<String>,
        command: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self> {
        let profile = Self {
            id: id.into(),
            command: command.into_iter().map(Into::into).collect(),
            cwd: None,
            env: BTreeMap::new(),
        };
        profile.validate()?;
        Ok(profile)
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Checks the identity and the executable part of the profile.
    pub fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() {
            return Err(DurableError::invalid(
                "ACP agent profile id must not be empty",
            ));
        }
        if self.command.is_empty() || self.command[0].trim().is_empty() {
            return Err(DurableError::invalid("ACP agent command must not be empty"));
        }
        Ok(())
    }

    /// The harness name a host registers this profile's adapter under.
    pub fn harness_name(&self) -> String {
        format!("{HARNESS_TYPE}:{}", self.id)
    }
}

/// What the client does when the agent asks the user something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionPolicy {
    /// Park the turn in `Waiting` and wait for a `Signal` with the answer.
    #[default]
    Ask,
    /// Pick the first allow option (or `cancelled` when the agent offers none).
    AutoAllow,
    /// `cancelled` (or the first reject option when the agent offers one).
    AutoDeny,
}

/// Whether a prompt whose send was recorded may be sent again after a host crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PromptReplay {
    /// Never resend a prompt whose outcome is unknown (at-most-once).
    #[default]
    Never,
    /// Resend only when the input declares `idempotent: true`.
    Safe,
}

/// How client-side filesystem requests from the agent are answered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FsPolicy {
    /// Do not advertise the capability and answer every `fs/*` request with an error.
    #[default]
    DenyAll,
    /// Serve `fs/read_text_file` / `fs/write_text_file` inside `path` only.
    Root { path: PathBuf, read_only: bool },
}

/// How client-side terminal requests from the agent are answered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TerminalPolicy {
    /// Do not advertise the capability and answer every `terminal/*` request with an error.
    #[default]
    Unsupported,
    /// Run the agent's terminal commands on this host, keeping at most `max_output_bytes`
    /// of output per terminal.
    Host { max_output_bytes: usize },
}

impl TerminalPolicy {
    /// Default output cap of [`TerminalPolicy::Host`].
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

    /// A terminal host with the default output cap.
    pub fn host() -> Self {
        Self::Host {
            max_output_bytes: Self::DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

/// Everything [`crate::AcpHarnessAdapter`] needs.
#[derive(Debug, Clone, PartialEq)]
pub struct AcpAdapterConfig {
    pub profile: AcpAgentProfile,
    pub definition_version: String,
    pub permission: PermissionPolicy,
    pub prompt_replay: PromptReplay,
    pub resume_from_checkpoint: bool,
    pub interact_timeout: Duration,
    pub cancel_grace: Duration,
    pub heartbeat_interval: Duration,
    pub lease_ttl: Duration,
    pub initialize_timeout: Duration,
    pub fs: FsPolicy,
    pub terminal: TerminalPolicy,
    /// Mode to select with `session/set_mode` right after the session is established.
    pub mode: Option<String>,
    pub client_name: String,
    pub client_version: String,
}

impl AcpAdapterConfig {
    /// The default configuration for `profile`.
    pub fn new(profile: AcpAgentProfile) -> Result<Self> {
        profile.validate()?;
        Ok(Self {
            profile,
            definition_version: DEFAULT_DEFINITION_VERSION.to_string(),
            permission: PermissionPolicy::Ask,
            prompt_replay: PromptReplay::Never,
            resume_from_checkpoint: false,
            interact_timeout: DEFAULT_INTERACT_TIMEOUT,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            lease_ttl: DEFAULT_LEASE_TTL,
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
            fs: FsPolicy::DenyAll,
            terminal: TerminalPolicy::Unsupported,
            mode: None,
            client_name: env!("CARGO_PKG_NAME").to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
        })
    }

    pub fn with_permission(mut self, policy: PermissionPolicy) -> Self {
        self.permission = policy;
        self
    }

    pub fn with_prompt_replay(mut self, replay: PromptReplay) -> Self {
        self.prompt_replay = replay;
        self
    }

    pub fn with_resume_from_checkpoint(mut self, resume: bool) -> Self {
        self.resume_from_checkpoint = resume;
        self
    }

    pub fn with_interact_timeout(mut self, timeout: Duration) -> Self {
        self.interact_timeout = timeout;
        self
    }

    pub fn with_cancel_grace(mut self, grace: Duration) -> Self {
        self.cancel_grace = grace;
        self
    }

    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.lease_ttl = ttl;
        self
    }

    pub fn with_initialize_timeout(mut self, timeout: Duration) -> Self {
        self.initialize_timeout = timeout;
        self
    }

    pub fn with_fs(mut self, policy: FsPolicy) -> Self {
        self.fs = policy;
        self
    }

    pub fn with_terminal(mut self, policy: TerminalPolicy) -> Self {
        self.terminal = policy;
        self
    }

    pub fn with_mode(mut self, mode: impl Into<String>) -> Self {
        self.mode = Some(mode.into());
        self
    }

    pub fn with_definition_version(mut self, version: impl Into<String>) -> Self {
        self.definition_version = version.into();
        self
    }

    /// The heartbeat interval actually used (never below [`MIN_HEARTBEAT_INTERVAL`]).
    pub fn effective_heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval.max(MIN_HEARTBEAT_INTERVAL)
    }
}
