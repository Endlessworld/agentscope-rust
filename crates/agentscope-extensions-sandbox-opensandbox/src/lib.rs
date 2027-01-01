//! `agentscope-extensions-sandbox-opensandbox` — OpenSandbox sandbox backend.
//!
//! Mirrors the Java `agentscope-extensions-sandbox-opensandbox` module (commit `dba58d730`
//! #2655). There is no official OpenSandbox Rust SDK, so the provider is split into:
//!
//! - a narrow **injectable SDK boundary** ([`sdk`]: [`sdk::OpenSandboxSdk`],
//!   [`sdk::OpenSandboxHandle`]) — the only way the provider talks to a sandbox,
//!   which makes the whole lifecycle testable offline with
//!   [`fake::FakeOpenSandboxSdk`]; and
//! - the **default HTTP implementation** ([`http_sdk`]) speaking the OpenSandbox control-plane
//!   (`specs/sandbox-lifecycle.yml`) and in-sandbox `execd` (`specs/execd-api.yaml`) wire
//!   contracts directly through reqwest.
//!
//! [`backend::OpenSandboxBackend`] adapts the provider onto the shared
//! [`agentscope_extensions_sandbox::RemoteBackend`] glue, so it reuses the same harness
//! `Sandbox`/`SandboxClient` integration as the AgentRun / Daytona / E2B / Kubernetes backends:
//! state projection, snapshot re-binding, retention and start-failure cleanup.
//!
//! | Java type | Rust module |
//! |---|---|
//! | `OpenSandboxEndpoint` | [`endpoint::OpenSandboxEndpoint`] |
//! | `OpenSandboxClientOptions` | [`options::OpenSandboxClientOptions`] |
//! | `OpenSandboxSdk` / `Handle` | [`sdk::OpenSandboxSdk`] / [`sdk::OpenSandboxHandle`] |
//! | `OfficialOpenSandboxSdk` | [`http_sdk::HttpOpenSandboxSdk`] |
//! | `OpenSandbox` | [`backend::OpenSandboxBackend`] (`RemoteBackend`) |
//! | `OpenSandboxClient` | [`backend::OpenSandboxSandboxClient`] / [`backend::opensandbox_client`] |
//!
//! Not migrated yet (see the SANDBOX tracker): `OpenSandboxFilesystemSpec` (the Java fluent
//! filesystem spec) and the facade/store wiring in `agentscope-rs` / `xtask`.

pub mod backend;
pub mod endpoint;
pub mod fake;
pub mod http_sdk;
pub mod options;
pub mod sdk;

pub use backend::{
    opensandbox_client, opensandbox_client_with_sdk, OpenSandboxBackend, OpenSandboxFileTransfer,
    OpenSandboxSandboxClient,
};
pub use endpoint::OpenSandboxEndpoint;
pub use fake::{FakeCall, FakeOpenSandboxSdk, FakeSdkState};
pub use http_sdk::{
    build_file_metadata, build_renew_body, build_run_command_body, fallback_exec_base_url,
    parse_command_stream, parse_endpoint_response, parse_sandbox_id_response, parse_sse_data,
    CommandStreamOutcome, HttpOpenSandboxHandle, HttpOpenSandboxSdk, ResolvedEndpoint,
};
pub use options::{
    require_absolute_workspace_root, OpenSandboxClientOptions, OpenSandboxSettings,
    DEFAULT_ENDPOINT, DEFAULT_IMAGE, DEFAULT_READY_TIMEOUT_SECONDS,
    DEFAULT_REQUEST_TIMEOUT_SECONDS, DEFAULT_SANDBOX_TIMEOUT_SECONDS, DEFAULT_WORKSPACE_ROOT,
};
pub use sdk::{OpenSandboxCreation, OpenSandboxHandle, OpenSandboxSdk};
