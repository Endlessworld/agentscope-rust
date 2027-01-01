//! Options for the OpenSandbox sandbox backend.
//!
//! Mirrors the Java `OpenSandboxClientOptions` (+ its `*Set` flags) with one Rust
//! difference: an unset field is `None`, which makes the Java merge semantics ("a call-level
//! option only overrides the client default when it was explicitly set") structural rather
//! than flag-driven.

use std::collections::BTreeMap;

use agentscope_extensions_sandbox::{SandboxExtensionError, SandboxResult};

use crate::endpoint::OpenSandboxEndpoint;

/// Default control-plane endpoint (Java `DEFAULT_ENDPOINT`).
pub const DEFAULT_ENDPOINT: &str = "http://localhost:8080";
/// Default sandbox image (Java `DEFAULT_IMAGE`).
pub const DEFAULT_IMAGE: &str = "ubuntu:22.04";
/// Default sandbox entrypoint (Java `entrypoint` default).
pub const DEFAULT_ENTRYPOINT: [&str; 3] = ["tail", "-f", "/dev/null"];
/// Default CPU limit (Java `resourceLimits` default `cpu=1`).
pub const DEFAULT_CPU: &str = "1";
/// Default memory limit (Java `resourceLimits` default `memory=2Gi`).
pub const DEFAULT_MEMORY: &str = "2Gi";
/// Default sandbox lifetime in seconds (Java `sandboxTimeoutSeconds` default).
pub const DEFAULT_SANDBOX_TIMEOUT_SECONDS: u64 = 600;
/// Default "ready" (connect / startup) timeout in seconds.
pub const DEFAULT_READY_TIMEOUT_SECONDS: u64 = 30;
/// Default per-request timeout in seconds.
pub const DEFAULT_REQUEST_TIMEOUT_SECONDS: u64 = 30;
/// Minimum `renewalExtendSeconds` when enabled (Java `RenewalPolicy.MIN_EXTEND_SECONDS`).
pub const MIN_RENEWAL_EXTEND_SECONDS: u64 = 300;
/// Maximum `renewalExtendSeconds` (Java `RenewalPolicy.MAX_EXTEND_SECONDS`).
pub const MAX_RENEWAL_EXTEND_SECONDS: u64 = 86_400;
/// Default in-sandbox workspace root (Java `OpenSandboxState.DEFAULT_WORKSPACE_ROOT`).
pub const DEFAULT_WORKSPACE_ROOT: &str = "/workspace";

/// Extra-state key holding the created sandbox image.
pub const IMAGE_EXTRA_KEY: &str = "opensandbox.image";
/// Extra-state key holding the JSON-encoded entrypoint array.
pub const ENTRYPOINT_EXTRA_KEY: &str = "opensandbox.entrypoint";
/// Extra-state key holding the JSON-encoded resource-limits object.
pub const RESOURCE_LIMITS_EXTRA_KEY: &str = "opensandbox.resourceLimits";
/// Extra-state key holding the sandbox lifetime in seconds.
pub const SANDBOX_TIMEOUT_EXTRA_KEY: &str = "opensandbox.sandboxTimeoutSeconds";

/// Options for the OpenSandbox backend; `None` means "not explicitly set".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenSandboxClientOptions {
    endpoint: Option<String>,
    api_key: Option<String>,
    image: Option<String>,
    entrypoint: Option<Vec<String>>,
    resource_limits: Option<BTreeMap<String, String>>,
    sandbox_timeout_seconds: Option<u64>,
    ready_timeout_seconds: Option<u64>,
    request_timeout_seconds: Option<u64>,
    renewal_extend_seconds: Option<u64>,
    use_server_proxy: Option<bool>,
    workspace_root: Option<String>,
}

/// Fully resolved options (defaults applied, validated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSandboxSettings {
    /// Parsed control-plane endpoint.
    pub endpoint: OpenSandboxEndpoint,
    /// Trimmed endpoint string as supplied (or the default).
    pub endpoint_raw: String,
    /// API key sent as `OPEN-SANDBOX-API-KEY` on control-plane requests.
    pub api_key: Option<String>,
    /// Sandbox image (`image.uri` in the create request).
    pub image: String,
    /// Sandbox entrypoint command + arguments.
    pub entrypoint: Vec<String>,
    /// Resource limits (`cpu`/`memory` keys in the create request).
    pub resource_limits: BTreeMap<String, String>,
    /// Sandbox lifetime in seconds.
    pub sandbox_timeout_seconds: u64,
    /// Startup / connect readiness timeout in seconds.
    pub ready_timeout_seconds: u64,
    /// Per-request HTTP timeout in seconds.
    pub request_timeout_seconds: u64,
    /// Server-side renew-on-access extension (0 = policy unset).
    pub renewal_extend_seconds: u64,
    /// Whether endpoint lookups ask for a server-proxied URL.
    pub use_server_proxy: bool,
    /// Default in-sandbox workspace root (used when the caller's spec carries none).
    pub workspace_root: String,
}

impl OpenSandboxClientOptions {
    /// Creates an empty option set (every field unset, defaults apply on resolve).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the control-plane endpoint (validated eagerly, stored trimmed).
    pub fn with_endpoint(mut self, value: impl Into<String>) -> SandboxResult<Self> {
        let value = value.into();
        OpenSandboxEndpoint::parse(&value)?;
        self.endpoint = Some(value.trim().to_string());
        Ok(self)
    }

    /// Sets the API key.
    pub fn with_api_key(mut self, value: impl Into<String>) -> Self {
        self.api_key = Some(value.into());
        self
    }

    /// Sets the sandbox image.
    pub fn with_image(mut self, value: impl Into<String>) -> SandboxResult<Self> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(SandboxExtensionError::Configuration(
                "image must not be blank".to_string(),
            ));
        }
        self.image = Some(value);
        Ok(self)
    }

    /// Sets the sandbox entrypoint.
    pub fn with_entrypoint<I, S>(mut self, values: I) -> SandboxResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let entrypoint: Vec<String> = values.into_iter().map(Into::into).collect();
        if entrypoint.is_empty() || entrypoint.iter().any(|part| part.trim().is_empty()) {
            return Err(SandboxExtensionError::Configuration(
                "entrypoint must contain at least one command".to_string(),
            ));
        }
        self.entrypoint = Some(entrypoint);
        Ok(self)
    }

    /// Sets the resource limits (`cpu` / `memory` keys, non-blank entries).
    pub fn with_resource_limits<K, V, I>(mut self, entries: I) -> SandboxResult<Self>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut limits = BTreeMap::new();
        for (key, value) in entries {
            let key = key.into();
            let value = value.into();
            if key.trim().is_empty() || value.trim().is_empty() {
                return Err(SandboxExtensionError::Configuration(
                    "resourceLimits must contain nonblank entries".to_string(),
                ));
            }
            limits.insert(key, value);
        }
        self.resource_limits = Some(limits);
        Ok(self)
    }

    /// Sets the sandbox lifetime in seconds (must be positive).
    pub fn with_sandbox_timeout_seconds(mut self, seconds: u64) -> SandboxResult<Self> {
        require_positive(seconds, "sandboxTimeoutSeconds")?;
        self.sandbox_timeout_seconds = Some(seconds);
        Ok(self)
    }

    /// Sets the startup / connect readiness timeout in seconds (must be positive).
    pub fn with_ready_timeout_seconds(mut self, seconds: u64) -> SandboxResult<Self> {
        require_positive(seconds, "readyTimeoutSeconds")?;
        self.ready_timeout_seconds = Some(seconds);
        Ok(self)
    }

    /// Sets the per-request HTTP timeout in seconds (must be positive).
    pub fn with_request_timeout_seconds(mut self, seconds: u64) -> SandboxResult<Self> {
        require_positive(seconds, "requestTimeoutSeconds")?;
        self.request_timeout_seconds = Some(seconds);
        Ok(self)
    }

    /// Sets the server-side renewal policy extension; `0` disables it.
    pub fn with_renewal_extend_seconds(mut self, seconds: u64) -> SandboxResult<Self> {
        if seconds != 0
            && !(MIN_RENEWAL_EXTEND_SECONDS..=MAX_RENEWAL_EXTEND_SECONDS).contains(&seconds)
        {
            return Err(SandboxExtensionError::Configuration(format!(
                "renewalExtendSeconds must be 0 or between {MIN_RENEWAL_EXTEND_SECONDS} and {MAX_RENEWAL_EXTEND_SECONDS}"
            )));
        }
        self.renewal_extend_seconds = Some(seconds);
        Ok(self)
    }

    /// Sets whether endpoint lookups ask for a server-proxied URL.
    pub fn with_use_server_proxy(mut self, value: bool) -> Self {
        self.use_server_proxy = Some(value);
        self
    }

    /// Sets the default in-sandbox workspace root (must be absolute).
    pub fn with_workspace_root(mut self, value: impl Into<String>) -> SandboxResult<Self> {
        let value = value.into();
        require_absolute_workspace_root(&value)?;
        self.workspace_root = Some(value.trim().to_string());
        Ok(self)
    }

    /// Whether the sandbox lifetime was explicitly set (Java `isSandboxTimeoutSecondsSet`).
    pub fn is_sandbox_timeout_seconds_set(&self) -> bool {
        self.sandbox_timeout_seconds.is_some()
    }

    /// Explicitly-set sandbox lifetime, if any.
    pub fn sandbox_timeout_seconds(&self) -> Option<u64> {
        self.sandbox_timeout_seconds
    }

    /// Explicitly-set API key (`None` stays unset when merged).
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// Merges this option set (client defaults) with an optional call-level set.
    ///
    /// Only fields explicitly set on `call` override the defaults (Java
    /// `OpenSandboxClient#merge`).
    pub fn merge(&self, call: Option<&OpenSandboxClientOptions>) -> OpenSandboxClientOptions {
        let mut merged = self.clone();
        let Some(call) = call else {
            return merged;
        };
        if call.endpoint.is_some() {
            merged.endpoint = call.endpoint.clone();
        }
        if call.api_key.is_some() {
            merged.api_key = call.api_key.clone();
        }
        if call.image.is_some() {
            merged.image = call.image.clone();
        }
        if call.entrypoint.is_some() {
            merged.entrypoint = call.entrypoint.clone();
        }
        if call.resource_limits.is_some() {
            merged.resource_limits = call.resource_limits.clone();
        }
        if call.sandbox_timeout_seconds.is_some() {
            merged.sandbox_timeout_seconds = call.sandbox_timeout_seconds;
        }
        if call.ready_timeout_seconds.is_some() {
            merged.ready_timeout_seconds = call.ready_timeout_seconds;
        }
        if call.request_timeout_seconds.is_some() {
            merged.request_timeout_seconds = call.request_timeout_seconds;
        }
        if call.renewal_extend_seconds.is_some() {
            merged.renewal_extend_seconds = call.renewal_extend_seconds;
        }
        if call.use_server_proxy.is_some() {
            merged.use_server_proxy = call.use_server_proxy;
        }
        if call.workspace_root.is_some() {
            merged.workspace_root = call.workspace_root.clone();
        }
        merged
    }

    /// Applies defaults and validates every explicitly-set field.
    pub fn resolve(&self) -> SandboxResult<OpenSandboxSettings> {
        let endpoint_raw = self
            .endpoint
            .clone()
            .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
        let endpoint = OpenSandboxEndpoint::parse(&endpoint_raw)?;
        let image = self
            .image
            .clone()
            .unwrap_or_else(|| DEFAULT_IMAGE.to_string());
        if image.trim().is_empty() {
            return Err(SandboxExtensionError::Configuration(
                "image must not be blank".to_string(),
            ));
        }
        let entrypoint = self
            .entrypoint
            .clone()
            .unwrap_or_else(|| DEFAULT_ENTRYPOINT.iter().map(|s| s.to_string()).collect());
        if entrypoint.is_empty() || entrypoint.iter().any(|part| part.trim().is_empty()) {
            return Err(SandboxExtensionError::Configuration(
                "entrypoint must contain at least one command".to_string(),
            ));
        }
        let resource_limits = self.resource_limits.clone().unwrap_or_else(|| {
            BTreeMap::from([
                ("cpu".to_string(), DEFAULT_CPU.to_string()),
                ("memory".to_string(), DEFAULT_MEMORY.to_string()),
            ])
        });
        if resource_limits
            .iter()
            .any(|(k, v)| k.trim().is_empty() || v.trim().is_empty())
        {
            return Err(SandboxExtensionError::Configuration(
                "resourceLimits must contain nonblank entries".to_string(),
            ));
        }
        let sandbox_timeout_seconds = self
            .sandbox_timeout_seconds
            .unwrap_or(DEFAULT_SANDBOX_TIMEOUT_SECONDS);
        require_positive(sandbox_timeout_seconds, "sandboxTimeoutSeconds")?;
        let ready_timeout_seconds = self
            .ready_timeout_seconds
            .unwrap_or(DEFAULT_READY_TIMEOUT_SECONDS);
        require_positive(ready_timeout_seconds, "readyTimeoutSeconds")?;
        let request_timeout_seconds = self
            .request_timeout_seconds
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECONDS);
        require_positive(request_timeout_seconds, "requestTimeoutSeconds")?;
        let renewal_extend_seconds = self.renewal_extend_seconds.unwrap_or(0);
        if renewal_extend_seconds != 0
            && !(MIN_RENEWAL_EXTEND_SECONDS..=MAX_RENEWAL_EXTEND_SECONDS)
                .contains(&renewal_extend_seconds)
        {
            return Err(SandboxExtensionError::Configuration(format!(
                "renewalExtendSeconds must be 0 or between {MIN_RENEWAL_EXTEND_SECONDS} and {MAX_RENEWAL_EXTEND_SECONDS}"
            )));
        }
        Ok(OpenSandboxSettings {
            endpoint,
            endpoint_raw: endpoint_raw.trim().to_string(),
            api_key: self.api_key.clone(),
            image,
            entrypoint,
            resource_limits,
            sandbox_timeout_seconds,
            ready_timeout_seconds,
            request_timeout_seconds,
            renewal_extend_seconds,
            use_server_proxy: self.use_server_proxy.unwrap_or(false),
            workspace_root: self
                .workspace_root
                .clone()
                .unwrap_or_else(|| DEFAULT_WORKSPACE_ROOT.to_string()),
        })
    }
}

impl OpenSandboxSettings {
    /// Encodes the creation settings carried in the persisted sandbox state extra map.
    pub fn creation_extra(&self) -> BTreeMap<String, String> {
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

    /// Builds the create request body for `POST /sandboxes` (see `specs/sandbox-lifecycle.yml`).
    pub fn create_request_body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "image": { "uri": self.image },
            "entrypoint": self.entrypoint,
            "resourceLimits": self.resource_limits,
            "timeout": self.sandbox_timeout_seconds,
        });
        if self.renewal_extend_seconds > 0 {
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "lifecycle".to_string(),
                    serde_json::json!({
                        "renewalPolicy": { "extendSeconds": self.renewal_extend_seconds }
                    }),
                );
            }
        }
        body
    }
}

/// Rejects a workspace root that is blank or not an absolute in-sandbox path.
///
/// Mirrors the Java `OpenSandboxClient#requireAbsoluteWorkspaceRoot`.
pub fn require_absolute_workspace_root(workspace_root: &str) -> SandboxResult<()> {
    if workspace_root.trim().is_empty() || !workspace_root.trim().starts_with('/') {
        return Err(SandboxExtensionError::Configuration(format!(
            "OpenSandbox workspaceRoot must be an absolute in-sandbox path but was: {workspace_root}"
        )));
    }
    Ok(())
}

fn require_positive(value: u64, name: &str) -> SandboxResult<()> {
    if value == 0 {
        return Err(SandboxExtensionError::Configuration(format!(
            "{name} must be positive"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_resolve_to_the_java_defaults() {
        let settings = OpenSandboxClientOptions::new().resolve().unwrap();
        assert_eq!(settings.endpoint.base_url(), "http://localhost:8080");
        assert_eq!(settings.image, "ubuntu:22.04");
        assert_eq!(settings.entrypoint, vec!["tail", "-f", "/dev/null"]);
        assert_eq!(settings.resource_limits.get("cpu").unwrap(), "1");
        assert_eq!(settings.resource_limits.get("memory").unwrap(), "2Gi");
        assert_eq!(settings.sandbox_timeout_seconds, 600);
        assert_eq!(settings.ready_timeout_seconds, 30);
        assert_eq!(settings.request_timeout_seconds, 30);
        assert_eq!(settings.renewal_extend_seconds, 0);
        assert!(!settings.use_server_proxy);
        assert_eq!(settings.workspace_root, "/workspace");
        assert!(settings.api_key.is_none());
    }

    #[test]
    fn merge_only_overrides_explicitly_set_call_values() {
        let defaults = OpenSandboxClientOptions::new()
            .with_endpoint("http://gateway.example.com:8080")
            .unwrap()
            .with_api_key("default-key")
            .with_image("python:3.12")
            .unwrap()
            .with_sandbox_timeout_seconds(900)
            .unwrap();
        let call = OpenSandboxClientOptions::new()
            .with_image("node:20")
            .unwrap()
            .with_request_timeout_seconds(45)
            .unwrap();
        let merged = defaults.merge(Some(&call));
        let settings = merged.resolve().unwrap();
        assert_eq!(
            settings.endpoint.base_url(),
            "http://gateway.example.com:8080"
        );
        assert_eq!(settings.api_key.as_deref(), Some("default-key"));
        assert_eq!(settings.image, "node:20");
        assert_eq!(settings.sandbox_timeout_seconds, 900);
        assert_eq!(settings.request_timeout_seconds, 45);
        assert_eq!(settings.ready_timeout_seconds, 30);
        // The merge must not mutate the defaults.
        assert_eq!(defaults.resolve().unwrap().image, "python:3.12");
    }

    #[test]
    fn an_unset_api_key_never_erases_the_default_key() {
        let defaults = OpenSandboxClientOptions::new().with_api_key("default-key");
        let call = OpenSandboxClientOptions::new();
        let merged = defaults.merge(Some(&call)).resolve().unwrap();
        assert_eq!(merged.api_key.as_deref(), Some("default-key"));
    }

    #[test]
    fn explicit_zero_renewal_overrides_a_configured_default() {
        let defaults = OpenSandboxClientOptions::new()
            .with_renewal_extend_seconds(600)
            .unwrap();
        let call = OpenSandboxClientOptions::new()
            .with_renewal_extend_seconds(0)
            .unwrap();
        assert_eq!(defaults.resolve().unwrap().renewal_extend_seconds, 600);
        assert_eq!(
            defaults
                .merge(Some(&call))
                .resolve()
                .unwrap()
                .renewal_extend_seconds,
            0
        );
    }

    #[test]
    fn renewal_policy_bounds_are_enforced() {
        for seconds in [1, 299, 86_401] {
            let err = OpenSandboxClientOptions::new()
                .with_renewal_extend_seconds(seconds)
                .unwrap_err();
            assert!(err
                .to_string()
                .contains("renewalExtendSeconds must be 0 or between 300 and 86400"));
        }
        assert_eq!(
            OpenSandboxClientOptions::new()
                .with_renewal_extend_seconds(300)
                .unwrap()
                .resolve()
                .unwrap()
                .renewal_extend_seconds,
            300
        );
        assert_eq!(
            OpenSandboxClientOptions::new()
                .with_renewal_extend_seconds(86_400)
                .unwrap()
                .resolve()
                .unwrap()
                .renewal_extend_seconds,
            86_400
        );
    }

    #[test]
    fn blank_or_zero_values_are_rejected() {
        assert!(OpenSandboxClientOptions::new().with_image("  ").is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_entrypoint(Vec::<String>::new())
            .is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_entrypoint(["tail", " "])
            .is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_resource_limits([("cpu", "")])
            .is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_resource_limits([(" ", "1")])
            .is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_sandbox_timeout_seconds(0)
            .is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_ready_timeout_seconds(0)
            .is_err());
        assert!(OpenSandboxClientOptions::new()
            .with_request_timeout_seconds(0)
            .is_err());
    }

    #[test]
    fn invalid_endpoint_is_rejected_when_set() {
        let err = OpenSandboxClientOptions::new()
            .with_endpoint("http://example.com/prefix")
            .unwrap_err();
        assert!(err.to_string().contains("Invalid OpenSandbox endpoint"));
        let err = OpenSandboxClientOptions::new()
            .with_endpoint("  ")
            .unwrap_err();
        assert!(err.to_string().contains("endpoint must not be blank"));
    }

    #[test]
    fn workspace_root_must_be_absolute() {
        assert!(require_absolute_workspace_root("/workspace").is_ok());
        assert!(require_absolute_workspace_root("/").is_ok());
        for bad in ["", "   ", "workspace", "./workspace"] {
            let err = require_absolute_workspace_root(bad).unwrap_err();
            assert!(err
                .to_string()
                .contains("OpenSandbox workspaceRoot must be an absolute in-sandbox path"));
        }
    }

    #[test]
    fn create_request_body_matches_the_lifecycle_spec() {
        let settings = OpenSandboxClientOptions::new().resolve().unwrap();
        assert_eq!(
            settings.create_request_body(),
            serde_json::json!({
                "image": { "uri": "ubuntu:22.04" },
                "entrypoint": ["tail", "-f", "/dev/null"],
                "resourceLimits": { "cpu": "1", "memory": "2Gi" },
                "timeout": 600,
            })
        );

        let with_policy = OpenSandboxClientOptions::new()
            .with_renewal_extend_seconds(600)
            .unwrap()
            .resolve()
            .unwrap()
            .create_request_body();
        assert_eq!(
            with_policy["lifecycle"]["renewalPolicy"]["extendSeconds"],
            serde_json::json!(600)
        );
    }

    #[test]
    fn creation_extra_round_trips() {
        let settings = OpenSandboxClientOptions::new()
            .with_image("python:3.12")
            .unwrap()
            .with_entrypoint(["python", "/app/main.py"])
            .unwrap()
            .with_resource_limits([("cpu", "500m"), ("memory", "512Mi")])
            .unwrap()
            .with_sandbox_timeout_seconds(1200)
            .unwrap()
            .resolve()
            .unwrap();
        let extra = settings.creation_extra();
        assert_eq!(extra.get(IMAGE_EXTRA_KEY).unwrap(), "python:3.12");
        assert_eq!(
            serde_json::from_str::<Vec<String>>(extra.get(ENTRYPOINT_EXTRA_KEY).unwrap()).unwrap(),
            vec!["python", "/app/main.py"]
        );
        assert_eq!(
            serde_json::from_str::<BTreeMap<String, String>>(
                extra.get(RESOURCE_LIMITS_EXTRA_KEY).unwrap()
            )
            .unwrap()
            .get("cpu")
            .unwrap(),
            "500m"
        );
        assert_eq!(extra.get(SANDBOX_TIMEOUT_EXTRA_KEY).unwrap(), "1200");
    }
}
