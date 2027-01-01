//! The injectable OpenSandbox SDK boundary.
//!
//! Mirrors the Java package-private `OpenSandboxSdk` interface: the provider only talks to a
//! sandbox through this seam, so the whole lifecycle (create / connect / renew / kill / exec /
//! files) is testable offline with [`crate::fake::FakeOpenSandboxSdk`]. The production
//! implementation is the default reqwest-backed [`crate::http_sdk::HttpOpenSandboxSdk`] (there
//! is no official OpenSandbox Rust SDK).

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Arc;

use agentscope_extensions_sandbox::{RemoteExecOutput, SandboxExtensionError, SandboxResult};

use crate::options::{
    OpenSandboxSettings, ENTRYPOINT_EXTRA_KEY, IMAGE_EXTRA_KEY, RESOURCE_LIMITS_EXTRA_KEY,
    SANDBOX_TIMEOUT_EXTRA_KEY,
};

/// Creation parameters handed to [`OpenSandboxSdk::create`].
///
/// Mirrors the fields of the Java `OpenSandboxState` that drive `Sandbox.builder(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSandboxCreation {
    /// Container image (`image.uri`).
    pub image: String,
    /// Entrypoint command + arguments.
    pub entrypoint: Vec<String>,
    /// Resource limits (`cpu` / `memory`).
    pub resource_limits: BTreeMap<String, String>,
    /// Sandbox lifetime in seconds.
    pub sandbox_timeout_seconds: u64,
}

impl From<&OpenSandboxSettings> for OpenSandboxCreation {
    fn from(settings: &OpenSandboxSettings) -> Self {
        Self {
            image: settings.image.clone(),
            entrypoint: settings.entrypoint.clone(),
            resource_limits: settings.resource_limits.clone(),
            sandbox_timeout_seconds: settings.sandbox_timeout_seconds,
        }
    }
}

impl OpenSandboxCreation {
    /// Encodes the creation settings as persisted state `extra` entries.
    pub fn to_extra(&self) -> BTreeMap<String, String> {
        let mut extra = BTreeMap::new();
        extra.insert(IMAGE_EXTRA_KEY.to_string(), self.image.clone());
        if let Ok(entrypoint) = serde_json::to_string(&self.entrypoint) {
            extra.insert(ENTRYPOINT_EXTRA_KEY.to_string(), entrypoint);
        }
        if let Ok(limits) = serde_json::to_string(&self.resource_limits) {
            extra.insert(RESOURCE_LIMITS_EXTRA_KEY.to_string(), limits);
        }
        extra.insert(
            SANDBOX_TIMEOUT_EXTRA_KEY.to_string(),
            self.sandbox_timeout_seconds.to_string(),
        );
        extra
    }

    /// Rebuilds creation settings from `base` overlaid with persisted `extra` values.
    ///
    /// Java keeps `image` / `entrypoint` / `resourceLimits` / `sandboxTimeoutSeconds` in the
    /// serialized `OpenSandboxState`, so a resumed process recreates with the persisted values
    /// unless they are missing (old state) in which case the configured defaults apply.
    pub fn from_settings_and_extra(
        base: &OpenSandboxCreation,
        extra: &BTreeMap<String, String>,
    ) -> Self {
        let mut creation = base.clone();
        if let Some(image) = extra
            .get(IMAGE_EXTRA_KEY)
            .map(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            creation.image = image.to_string();
        }
        if let Some(entrypoint) = extra
            .get(ENTRYPOINT_EXTRA_KEY)
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .filter(|parts| !parts.is_empty())
        {
            creation.entrypoint = entrypoint;
        }
        if let Some(limits) = extra
            .get(RESOURCE_LIMITS_EXTRA_KEY)
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(raw).ok())
            .filter(|limits| !limits.is_empty())
        {
            creation.resource_limits = limits;
        }
        if let Some(seconds) = extra
            .get(SANDBOX_TIMEOUT_EXTRA_KEY)
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
        {
            creation.sandbox_timeout_seconds = seconds;
        }
        creation
    }
}

/// Handle + connection operations of a live OpenSandbox sandbox (Java `OpenSandboxSdk.Handle`).
#[async_trait::async_trait]
pub trait OpenSandboxHandle: Send + Sync + Debug {
    /// Sandbox id.
    fn id(&self) -> &str;

    /// Runs a shell command inside the sandbox and returns its captured output.
    async fn exec(
        &self,
        command: &str,
        working_directory: &str,
        timeout_seconds: u64,
    ) -> SandboxResult<RemoteExecOutput>;

    /// Downloads the file at an absolute in-sandbox path.
    async fn read(&self, absolute_path: &str) -> SandboxResult<Vec<u8>>;

    /// Uploads `content` to an absolute in-sandbox path (overwriting it).
    async fn write(&self, absolute_path: &str, content: &[u8]) -> SandboxResult<()>;

    /// Moves the sandbox expiration to at least `timeout_seconds` from now.
    async fn renew(&self, timeout_seconds: u64) -> SandboxResult<()>;

    /// Releases the client-side connection without destroying the sandbox.
    async fn close(&self) -> SandboxResult<()>;
}

/// Provider boundary that keeps the backend testable without a remote service.
///
/// `is_not_found` is the single predicate that decides whether a failed `connect` may rebuild
/// the sandbox (Java `OpenSandboxSdk#isNotFound`: only a 404 from the provider counts).
#[async_trait::async_trait]
pub trait OpenSandboxSdk: Send + Sync + Debug {
    /// Creates a new sandbox with the given creation settings.
    async fn create(
        &self,
        creation: &OpenSandboxCreation,
        settings: &OpenSandboxSettings,
    ) -> SandboxResult<Arc<dyn OpenSandboxHandle>>;

    /// Connects to an existing sandbox, verifying that it is alive.
    async fn connect(
        &self,
        sandbox_id: &str,
        settings: &OpenSandboxSettings,
    ) -> SandboxResult<Arc<dyn OpenSandboxHandle>>;

    /// Destroys the sandbox (owning control-plane call).
    async fn kill(&self, sandbox_id: &str, settings: &OpenSandboxSettings) -> SandboxResult<()>;

    /// Whether `err` definitively means the sandbox does not exist (provider HTTP 404).
    ///
    /// Default: [`SandboxExtensionError::Http`] with status 404.
    fn is_not_found(&self, err: &SandboxExtensionError) -> bool {
        matches!(err, SandboxExtensionError::Http { status: 404, .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::OpenSandboxClientOptions;

    #[test]
    fn creation_from_settings_matches_resolved_options() {
        let settings = OpenSandboxClientOptions::new()
            .with_image("python:3.12")
            .unwrap()
            .resolve()
            .unwrap();
        let creation = OpenSandboxCreation::from(&settings);
        assert_eq!(creation.image, "python:3.12");
        assert_eq!(creation.entrypoint, settings.entrypoint);
        assert_eq!(creation.resource_limits, settings.resource_limits);
        assert_eq!(creation.sandbox_timeout_seconds, 600);
    }

    #[test]
    fn creation_round_trips_through_extra() {
        let creation = OpenSandboxCreation {
            image: "node:20".to_string(),
            entrypoint: vec!["node".to_string(), "server.js".to_string()],
            resource_limits: BTreeMap::from([
                ("cpu".to_string(), "2".to_string()),
                ("memory".to_string(), "4Gi".to_string()),
            ]),
            sandbox_timeout_seconds: 1800,
        };
        let extra = creation.to_extra();
        let base = OpenSandboxCreation::from(&OpenSandboxClientOptions::new().resolve().unwrap());
        assert_eq!(
            OpenSandboxCreation::from_settings_and_extra(&base, &extra),
            creation
        );
    }

    #[test]
    fn missing_or_corrupt_extra_falls_back_to_configured_defaults() {
        let base = OpenSandboxCreation::from(&OpenSandboxClientOptions::new().resolve().unwrap());
        let mut extra = BTreeMap::new();
        extra.insert(IMAGE_EXTRA_KEY.to_string(), "   ".to_string());
        extra.insert(ENTRYPOINT_EXTRA_KEY.to_string(), "not-json".to_string());
        extra.insert(RESOURCE_LIMITS_EXTRA_KEY.to_string(), "[]".to_string());
        extra.insert(SANDBOX_TIMEOUT_EXTRA_KEY.to_string(), "0".to_string());
        assert_eq!(
            OpenSandboxCreation::from_settings_and_extra(&base, &extra),
            base
        );
    }
}
