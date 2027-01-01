//! Default reqwest-backed implementation of the [`OpenSandboxSdk`] boundary.
//!
//! There is no official OpenSandbox Rust SDK, so this module speaks the OpenSandbox HTTP wire
//! contracts directly (see `specs/sandbox-lifecycle.yml` for the control plane and
//! `specs/execd-api.yaml` for the in-sandbox `execd` data plane):
//!
//! | Operation | Request |
//! |---|---|
//! | create | `POST {base}/sandboxes` (body from [`OpenSandboxSettings::create_request_body`]) |
//! | connect | `GET {base}/sandboxes/{id}` (404 = not found) |
//! | kill | `DELETE {base}/sandboxes/{id}` (404 = already gone) |
//! | renew | `POST {base}/sandboxes/{id}/renew-expiration` `{"expiresAt": RFC3339}` |
//! | execd lookup | `GET {base}/sandboxes/{id}/endpoints/{port}` (optional `?use_server_proxy=true`) |
//! | exec | `POST {execd}/command` -> SSE stream of `ServerStreamEvent`s |
//! | read | `GET {execd}/files/download?path=<abs>` |
//! | write | `POST {execd}/files/upload` multipart (`metadata` JSON + `file` octets) |
//!
//! Control-plane requests carry `OPEN-SANDBOX-API-KEY` when an API key is configured. Requests
//! to `execd` replay every header returned by the endpoint lookup (the spec: *prepend a scheme
//! to `endpoint`, append the request path, and send every entry of `headers` unchanged*).
//!
//! Known approximations (see the SANDBOX tracker): the execd access token
//! (`X-EXECD-ACCESS-TOKEN`) is not obtained from the provider by this implementation; it is
//! only sent when the endpoint lookup already returns it as a header. When the endpoint lookup
//! fails, the code falls back to `{scheme}://{host}:44772` (the documented local execd port) and
//! logs a warning. All request-shape builders and parsers are pure functions with unit tests;
//! the HTTP wiring itself is exercised only against a real service.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agentscope_extensions_sandbox::http::{bypass_proxy_for_loopback, client_builder, join_url};
use agentscope_extensions_sandbox::{
    HttpOptions, RemoteExecOutput, SandboxErrorCode, SandboxExtensionError, SandboxResult,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::options::OpenSandboxSettings;
use crate::sdk::{OpenSandboxCreation, OpenSandboxHandle, OpenSandboxSdk};

/// Header carrying the control-plane API key (`OPEN-SANDBOX-API-KEY`).
pub const API_KEY_HEADER: &str = "OPEN-SANDBOX-API-KEY";
/// Header carrying the execd access token (`X-EXECD-ACCESS-TOKEN`).
pub const EXECD_TOKEN_HEADER: &str = "X-EXECD-ACCESS-TOKEN";
/// Port the sandbox `execd` daemon listens on.
pub const EXECD_PORT: u16 = 44772;
/// Control-plane collection path for sandboxes.
pub const SANDBOXES_PATH: &str = "sandboxes";
/// execd shell-command endpoint.
pub const EXECD_COMMAND_PATH: &str = "command";
/// execd file upload endpoint.
pub const EXECD_UPLOAD_PATH: &str = "files/upload";
/// execd file download endpoint.
pub const EXECD_DOWNLOAD_PATH: &str = "files/download";

/// Resolved data-plane base URL plus the headers that must accompany every request to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEndpoint {
    /// Base URL including scheme (and any path prefix returned by the server).
    pub base_url: String,
    /// Headers returned by the endpoint lookup, sent unchanged on data-plane requests.
    pub headers: BTreeMap<String, String>,
}

/// Output assembled from an execd SSE command stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStreamOutcome {
    /// Process exit code (`-1` when the stream carried no trustworthy status).
    pub exit_code: i32,
    /// Concatenated `stdout` event text.
    pub stdout: String,
    /// Concatenated `stderr` event text.
    pub stderr: String,
}

/// Percent-encodes a path segment (unreserved characters stay verbatim).
pub fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let c = *byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Builds the endpoint lookup path for `port` (optionally asking for a server-proxied URL).
pub fn endpoint_lookup_path(sandbox_id: &str, port: u16, use_server_proxy: bool) -> String {
    let path = format!(
        "{}/{}/endpoints/{}",
        SANDBOXES_PATH,
        encode_segment(sandbox_id),
        port
    );
    if use_server_proxy {
        format!("{path}?use_server_proxy=true")
    } else {
        path
    }
}

/// Parses the endpoint lookup response (`Endpoint{endpoint, headers}`).
///
/// The `endpoint` value carries no scheme (`host[:port]` with an optional path prefix); the
/// control-plane scheme is prepended here.
pub fn parse_endpoint_response(protocol: &str, value: &Value) -> SandboxResult<ResolvedEndpoint> {
    let endpoint = value
        .get("endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .ok_or_else(|| {
            SandboxExtensionError::Serialization(
                "endpoint lookup response carried no endpoint".to_string(),
            )
        })?;
    let base_url = if endpoint.contains("://") {
        endpoint.trim_end_matches('/').to_string()
    } else {
        format!(
            "{}://{}",
            protocol,
            endpoint.trim_start_matches('/').trim_end_matches('/')
        )
    };
    let mut headers = BTreeMap::new();
    if let Some(map) = value.get("headers").and_then(Value::as_object) {
        for (key, value) in map {
            if let Some(text) = value.as_str() {
                headers.insert(key.clone(), text.to_string());
            }
        }
    }
    Ok(ResolvedEndpoint { base_url, headers })
}

/// Fallback data-plane base URL used when the endpoint lookup fails:
/// `{scheme}://{host}:{EXECD_PORT}` (control-plane port and path discarded).
pub fn fallback_exec_base_url(protocol: &str, domain: &str) -> String {
    let host = if let Some(rest) = domain.strip_prefix('[') {
        // IPv6 literal: `[::1]:8080` -> `[::1]`.
        match rest.split_once(']') {
            Some((addr, _)) => format!("[{addr}]"),
            None => domain.to_string(),
        }
    } else {
        domain
            .rsplit_once(':')
            .map(|(host, _)| host.to_string())
            .unwrap_or_else(|| domain.to_string())
    };
    format!("{protocol}://{host}:{EXECD_PORT}")
}

/// Extracts the sandbox id from a `POST /sandboxes` (or `GET /sandboxes/{id}`) response body.
pub fn parse_sandbox_id_response(value: &Value) -> SandboxResult<String> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            SandboxExtensionError::Serialization(
                "OpenSandbox response carried no sandbox id".to_string(),
            )
        })?;
    Ok(id.to_string())
}

/// Builds the `RunCommandRequest` body for `POST /command`.
///
/// The execd timeout is expressed in **milliseconds**, and the Java provider clamps every
/// timeout to at least one second.
pub fn build_run_command_body(
    command: &str,
    working_directory: &str,
    timeout_seconds: u64,
) -> Value {
    let timeout_ms = timeout_seconds.max(1).saturating_mul(1000);
    json!({
        "command": command,
        "cwd": working_directory,
        "background": false,
        "timeout": timeout_ms,
    })
}

/// Builds the `RenewSandboxExpirationRequest` body (absolute UTC expiry in RFC 3339).
pub fn build_renew_body(now: DateTime<Utc>, timeout_seconds: u64) -> Value {
    let expires_at =
        now + chrono::Duration::seconds(i64::try_from(timeout_seconds.max(1)).unwrap_or(i64::MAX));
    json!({ "expiresAt": expires_at.to_rfc3339_opts(SecondsFormat::Secs, true) })
}

/// Builds the upload `metadata` JSON part (`FileMetadata`).
pub fn build_file_metadata(path: &str) -> Value {
    json!({ "path": path })
}

/// Splits an SSE body into the payload of each `data:` event.
///
/// Multiple `data:` lines inside one event are joined with `\n`; blank lines terminate an event
/// and comment lines (`:`) are ignored, per the Server-Sent Events framing rules.
pub fn parse_sse_data(body: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let flush = |current: &mut Vec<&str>, events: &mut Vec<String>| {
        if !current.is_empty() {
            events.push(current.join("\n"));
            current.clear();
        }
    };
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            flush(&mut current, &mut events);
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            current.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut current, &mut events);
    events
}

/// Folds the `ServerStreamEvent` records of one command into a final result.
///
/// - `stdout` / `stderr` events append their `text` to the corresponding stream.
/// - `error` events carry `error.exit_code` for a command that ran and exited non-zero
///   (`CommandExecError` / `CommandTimeout`).
/// - `execution_complete` carries `exit_code: 0` for a successful foreground command; when it
///   omits `exit_code` the older-server guarantee "absence does not imply success" is honored
///   and a previously seen error exit status is kept.
/// - Payloads that are not valid JSON events are skipped with a warning.
pub fn parse_command_stream(body: &str) -> CommandStreamOutcome {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code: Option<i32> = None;
    for data in parse_sse_data(body) {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(e) => {
                tracing::warn!("opensandbox: skipping unparsable command stream event: {e}");
                continue;
            }
        };
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let text = event.get("text").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "stdout" => stdout.push_str(text),
            "stderr" => stderr.push_str(text),
            "error" => {
                if let Some(code) = event
                    .get("error")
                    .and_then(|error| error.get("exit_code"))
                    .and_then(Value::as_i64)
                {
                    exit_code = Some(code as i32);
                }
            }
            "execution_complete" => {
                if let Some(code) = event.get("exit_code").and_then(Value::as_i64) {
                    exit_code = Some(code as i32);
                } else if exit_code.is_none() {
                    // Older execd servers omit exit_code on execution_complete; keep the
                    // "absence does not imply success" rule (exit stays untrusted: -1).
                }
            }
            _ => {}
        }
    }
    CommandStreamOutcome {
        exit_code: exit_code.unwrap_or(-1),
        stdout,
        stderr,
    }
}

/// Maps a non-success HTTP status onto [`SandboxExtensionError::Http`].
fn http_error(status: u16, body: String) -> SandboxExtensionError {
    SandboxExtensionError::Http {
        status,
        body: truncate_body(body),
    }
}

fn truncate_body(body: String) -> String {
    const LIMIT: usize = 512;
    if body.len() <= LIMIT {
        return body;
    }
    let mut end = LIMIT;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &body[..end])
}

fn transport_error(context: &str, error: impl std::fmt::Display) -> SandboxExtensionError {
    SandboxExtensionError::Transport(format!("OpenSandbox {context}: {error}"))
}

/// SDK implementation speaking the OpenSandbox HTTP APIs through reqwest.
#[derive(Debug, Clone)]
pub struct HttpOpenSandboxSdk {
    client: reqwest::Client,
}

impl HttpOpenSandboxSdk {
    /// Builds the SDK from resolved settings (HTTP client timeouts come from them).
    pub fn new(settings: &OpenSandboxSettings) -> SandboxResult<Self> {
        let http_options = HttpOptions {
            connect_timeout_seconds: settings.ready_timeout_seconds,
            read_timeout_seconds: settings.request_timeout_seconds,
            max_retries: 0,
        };
        let builder = bypass_proxy_for_loopback(
            client_builder(&http_options),
            &[settings.endpoint_raw.as_str()],
        );
        let client = builder
            .build()
            .map_err(|e| transport_error("client build", e))?;
        Ok(Self { client })
    }

    fn control_request(
        &self,
        method: reqwest::Method,
        settings: &OpenSandboxSettings,
        path: &str,
    ) -> reqwest::RequestBuilder {
        let url = join_url(&settings.endpoint.base_url(), path);
        let mut request = self
            .client
            .request(method, url)
            .timeout(Duration::from_secs(settings.request_timeout_seconds));
        if let Some(key) = settings.api_key.as_deref() {
            request = request.header(API_KEY_HEADER, key);
        }
        request
    }

    async fn response_text(response: reqwest::Response, context: &str) -> SandboxResult<String> {
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| transport_error(context, e))?;
        if !(200..300).contains(&status) {
            return Err(http_error(status, body));
        }
        Ok(body)
    }
}

#[async_trait::async_trait]
impl OpenSandboxSdk for HttpOpenSandboxSdk {
    async fn create(
        &self,
        creation: &OpenSandboxCreation,
        settings: &OpenSandboxSettings,
    ) -> SandboxResult<Arc<dyn OpenSandboxHandle>> {
        // The creation body is driven by the persisted creation settings, not only by the
        // configured defaults, so a resumed state recreates the same image/limits.
        let mut effective = settings.clone();
        effective.image = creation.image.clone();
        effective.entrypoint = creation.entrypoint.clone();
        effective.resource_limits = creation.resource_limits.clone();
        effective.sandbox_timeout_seconds = creation.sandbox_timeout_seconds;
        let body = effective.create_request_body();
        let response = self
            .control_request(reqwest::Method::POST, settings, SANDBOXES_PATH)
            .json(&body)
            .send()
            .await
            .map_err(|e| transport_error("create", e))?;
        let text = Self::response_text(response, "create").await?;
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            SandboxExtensionError::Serialization(format!(
                "invalid OpenSandbox create response: {e}"
            ))
        })?;
        let sandbox_id = parse_sandbox_id_response(&value)?;
        Ok(Arc::new(HttpOpenSandboxHandle::new(
            self.client.clone(),
            sandbox_id,
            settings.clone(),
        )))
    }

    async fn connect(
        &self,
        sandbox_id: &str,
        settings: &OpenSandboxSettings,
    ) -> SandboxResult<Arc<dyn OpenSandboxHandle>> {
        let path = format!("{}/{}", SANDBOXES_PATH, encode_segment(sandbox_id));
        let response = self
            .control_request(reqwest::Method::GET, settings, &path)
            .send()
            .await
            .map_err(|e| transport_error("connect", e))?;
        let text = Self::response_text(response, "connect").await?;
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            SandboxExtensionError::Serialization(format!(
                "invalid OpenSandbox connect response: {e}"
            ))
        })?;
        let id = parse_sandbox_id_response(&value).unwrap_or_else(|_| sandbox_id.to_string());
        Ok(Arc::new(HttpOpenSandboxHandle::new(
            self.client.clone(),
            id,
            settings.clone(),
        )))
    }

    async fn kill(&self, sandbox_id: &str, settings: &OpenSandboxSettings) -> SandboxResult<()> {
        let path = format!("{}/{}", SANDBOXES_PATH, encode_segment(sandbox_id));
        let response = self
            .control_request(reqwest::Method::DELETE, settings, &path)
            .send()
            .await
            .map_err(|e| transport_error("kill", e))?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        if (200..300).contains(&status) || status == 404 {
            // 404 means the sandbox is already gone: kill is best effort.
            return Ok(());
        }
        Err(http_error(status, body))
    }
}

/// Live sandbox handle talking to the control plane and the in-sandbox `execd` daemon.
#[derive(Debug)]
pub struct HttpOpenSandboxHandle {
    client: reqwest::Client,
    sandbox_id: String,
    settings: OpenSandboxSettings,
    /// Cached data-plane target (`None` = not resolved yet).
    execd: RwLock<Option<ResolvedEndpoint>>,
}

impl HttpOpenSandboxHandle {
    fn new(client: reqwest::Client, sandbox_id: String, settings: OpenSandboxSettings) -> Self {
        Self {
            client,
            sandbox_id,
            settings,
            execd: RwLock::new(None),
        }
    }

    fn control_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = join_url(&self.settings.endpoint.base_url(), path);
        let mut request = self
            .client
            .request(method, url)
            .timeout(Duration::from_secs(self.settings.request_timeout_seconds));
        if let Some(key) = self.settings.api_key.as_deref() {
            request = request.header(API_KEY_HEADER, key);
        }
        request
    }

    async fn execd_target(&self) -> ResolvedEndpoint {
        if let Some(cached) = self.execd.read().await.clone() {
            return cached;
        }
        let lookup_path =
            endpoint_lookup_path(&self.sandbox_id, EXECD_PORT, self.settings.use_server_proxy);
        let resolved = match self
            .control_request(reqwest::Method::GET, &lookup_path)
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status().as_u16();
                match response.text().await {
                    Ok(body) if (200..300).contains(&status) => {
                        serde_json::from_str::<Value>(&body)
                            .map_err(|e| format!("invalid JSON: {e}"))
                            .and_then(|value| {
                                parse_endpoint_response(&self.settings.endpoint.protocol, &value)
                                    .map_err(|e| e.to_string())
                            })
                            .unwrap_or_else(|e| {
                                tracing::warn!(
                                    "opensandbox: endpoint lookup for sandbox {} failed ({}); falling back to direct execd port {}",
                                    self.sandbox_id,
                                    e,
                                    EXECD_PORT
                                );
                                self.fallback_target()
                            })
                    }
                    Ok(body) => {
                        tracing::warn!(
                            "opensandbox: endpoint lookup for sandbox {} returned HTTP {} ({}); falling back to direct execd port {}",
                            self.sandbox_id,
                            status,
                            truncate_body(body),
                            EXECD_PORT
                        );
                        self.fallback_target()
                    }
                    Err(e) => {
                        tracing::warn!(
                            "opensandbox: reading endpoint lookup for sandbox {} failed ({}); falling back to direct execd port {}",
                            self.sandbox_id,
                            e,
                            EXECD_PORT
                        );
                        self.fallback_target()
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    "opensandbox: endpoint lookup for sandbox {} failed ({}); falling back to direct execd port {}",
                    self.sandbox_id,
                    e,
                    EXECD_PORT
                );
                self.fallback_target()
            }
        };
        *self.execd.write().await = Some(resolved.clone());
        resolved
    }

    fn fallback_target(&self) -> ResolvedEndpoint {
        ResolvedEndpoint {
            base_url: fallback_exec_base_url(
                &self.settings.endpoint.protocol,
                &self.settings.endpoint.domain,
            ),
            headers: BTreeMap::new(),
        }
    }

    fn with_execd_headers(
        &self,
        request: reqwest::RequestBuilder,
        target: &ResolvedEndpoint,
    ) -> reqwest::RequestBuilder {
        let mut request = request;
        for (key, value) in &target.headers {
            request = request.header(key.as_str(), value.as_str());
        }
        request
    }

    async fn response_text(response: reqwest::Response, context: &str) -> SandboxResult<String> {
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| transport_error(context, e))?;
        if !(200..300).contains(&status) {
            return Err(http_error(status, body));
        }
        Ok(body)
    }
}

#[async_trait::async_trait]
impl OpenSandboxHandle for HttpOpenSandboxHandle {
    fn id(&self) -> &str {
        &self.sandbox_id
    }

    async fn exec(
        &self,
        command: &str,
        working_directory: &str,
        timeout_seconds: u64,
    ) -> SandboxResult<RemoteExecOutput> {
        if command.trim().is_empty() {
            return Err(SandboxExtensionError::Runtime(
                SandboxErrorCode::CommandExecutionError,
                "empty command rejected by OpenSandbox".to_string(),
            ));
        }
        let target = self.execd_target().await;
        let url = join_url(&target.base_url, EXECD_COMMAND_PATH);
        let body = build_run_command_body(command, working_directory, timeout_seconds);
        // The response only completes after the command finished, so the HTTP budget must exceed
        // the command timeout; the request timeout is the grace period on top.
        let budget = timeout_seconds
            .max(1)
            .saturating_add(self.settings.request_timeout_seconds);
        let request = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(budget))
            .json(&body);
        let request = self.with_execd_headers(request, &target);
        let response = request
            .send()
            .await
            .map_err(|e| transport_error("command", e))?;
        let text = Self::response_text(response, "command").await?;
        let outcome = parse_command_stream(&text);
        Ok(RemoteExecOutput {
            exit_code: outcome.exit_code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            truncated: false,
        })
    }

    async fn read(&self, absolute_path: &str) -> SandboxResult<Vec<u8>> {
        require_absolute_path(absolute_path)?;
        let target = self.execd_target().await;
        let url = join_url(&target.base_url, EXECD_DOWNLOAD_PATH);
        let request = self
            .client
            .get(&url)
            .query(&[("path", absolute_path)])
            .timeout(Duration::from_secs(self.settings.request_timeout_seconds));
        let request = self.with_execd_headers(request, &target);
        let response = request
            .send()
            .await
            .map_err(|e| transport_error("download", e))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(status, body));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| transport_error("download body", e))?;
        Ok(bytes.to_vec())
    }

    async fn write(&self, absolute_path: &str, content: &[u8]) -> SandboxResult<()> {
        require_absolute_path(absolute_path)?;
        let target = self.execd_target().await;
        let url = join_url(&target.base_url, EXECD_UPLOAD_PATH);
        let metadata = build_file_metadata(absolute_path).to_string();
        let metadata_part = reqwest::multipart::Part::text(metadata)
            .mime_str("application/json")
            .map_err(|e| transport_error("upload metadata part", e))?;
        let filename = absolute_path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("file")
            .to_string();
        let file_part = reqwest::multipart::Part::bytes(content.to_vec())
            .file_name(filename)
            .mime_str("application/octet-stream")
            .map_err(|e| transport_error("upload file part", e))?;
        let form = reqwest::multipart::Form::new()
            .part("metadata", metadata_part)
            .part("file", file_part);
        let request = self
            .client
            .post(&url)
            .timeout(Duration::from_secs(self.settings.request_timeout_seconds))
            .multipart(form);
        let request = self.with_execd_headers(request, &target);
        let response = request
            .send()
            .await
            .map_err(|e| transport_error("upload", e))?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(http_error(status, body));
        }
        Ok(())
    }

    async fn renew(&self, timeout_seconds: u64) -> SandboxResult<()> {
        let path = format!(
            "{}/{}/renew-expiration",
            SANDBOXES_PATH,
            encode_segment(&self.sandbox_id)
        );
        let body = build_renew_body(Utc::now(), timeout_seconds);
        let response = self
            .control_request(reqwest::Method::POST, &path)
            .json(&body)
            .send()
            .await
            .map_err(|e| transport_error("renew", e))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| transport_error("renew body", e))?;
        if !(200..300).contains(&status) {
            return Err(http_error(status, text));
        }
        // The response body (`{"expiresAt": ...}`) is informational; a 2xx means renewed.
        Ok(())
    }

    async fn close(&self) -> SandboxResult<()> {
        // Closing the client-side handle is a no-op: the sandbox stays alive (stop/retain).
        Ok(())
    }
}

fn require_absolute_path(path: &str) -> SandboxResult<()> {
    if !path.starts_with('/') {
        return Err(SandboxExtensionError::Configuration(format!(
            "OpenSandbox file path must be absolute: {path}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn endpoint_lookup_path_encodes_the_id_and_proxy_flag() {
        assert_eq!(
            endpoint_lookup_path("sbx-1", 44772, false),
            "sandboxes/sbx-1/endpoints/44772"
        );
        assert_eq!(
            endpoint_lookup_path("sbx/1", 8080, true),
            "sandboxes/sbx%2F1/endpoints/8080?use_server_proxy=true"
        );
    }

    #[test]
    fn parses_endpoint_response_with_scheme_and_headers() {
        let resolved = parse_endpoint_response(
            "https",
            &json!({
                "endpoint": "gateway.example.com/sbx-1/44772/",
                "headers": { "X-Sandbox-Route": "abc", "X-Other": "1" }
            }),
        )
        .unwrap();
        assert_eq!(resolved.base_url, "https://gateway.example.com/sbx-1/44772");
        assert_eq!(resolved.headers.get("X-Sandbox-Route").unwrap(), "abc");
        assert_eq!(resolved.headers.len(), 2);
    }

    #[test]
    fn parses_host_port_endpoint_response() {
        let resolved = parse_endpoint_response(
            "http",
            &json!({ "endpoint": "sbx-1-44772.sandbox.example.com" }),
        )
        .unwrap();
        assert_eq!(resolved.base_url, "http://sbx-1-44772.sandbox.example.com");
        assert!(resolved.headers.is_empty());
        assert!(parse_endpoint_response("http", &json!({})).is_err());
    }

    #[test]
    fn fallback_exec_base_url_drops_control_plane_port_and_path() {
        assert_eq!(
            fallback_exec_base_url("http", "localhost:8080"),
            "http://localhost:44772"
        );
        assert_eq!(
            fallback_exec_base_url("https", "gateway.example.com"),
            "https://gateway.example.com:44772"
        );
        assert_eq!(
            fallback_exec_base_url("http", "[::1]:8080"),
            "http://[::1]:44772"
        );
    }

    #[test]
    fn parses_create_response_id_at_root_or_under_data() {
        assert_eq!(
            parse_sandbox_id_response(&json!({"id": "sbx-1", "status": {}})).unwrap(),
            "sbx-1"
        );
        assert_eq!(
            parse_sandbox_id_response(&json!({"data": {"id": "sbx-2"}})).unwrap(),
            "sbx-2"
        );
        assert!(parse_sandbox_id_response(&json!({"id": "  "})).is_err());
        assert!(parse_sandbox_id_response(&json!({})).is_err());
    }

    #[test]
    fn run_command_body_uses_milliseconds_and_minimum_one_second() {
        assert_eq!(
            build_run_command_body("ls", "/workspace", 30),
            json!({
                "command": "ls",
                "cwd": "/workspace",
                "background": false,
                "timeout": 30000,
            })
        );
        assert_eq!(build_run_command_body("ls", "/", 0)["timeout"], json!(1000));
        assert_eq!(
            build_run_command_body("ls", "/", u64::MAX)["timeout"],
            json!(u64::MAX)
        );
    }

    #[test]
    fn renew_body_carries_an_absolute_utc_rfc3339_expiry() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
        assert_eq!(
            build_renew_body(now, 600),
            json!({ "expiresAt": "2026-01-01T10:10:00Z" })
        );
    }

    #[test]
    fn file_metadata_only_carries_the_path() {
        assert_eq!(
            build_file_metadata("/workspace/a.txt"),
            json!({"path": "/workspace/a.txt"})
        );
    }

    #[test]
    fn sse_data_joins_multiline_events_and_skips_comments() {
        let body = ": keepalive\n\ndata: {\"a\":1}\n\ndata: line1\ndata: line2\n\n";
        assert_eq!(
            parse_sse_data(body),
            vec!["{\"a\":1}".to_string(), "line1\nline2".to_string()]
        );
    }

    #[test]
    fn command_stream_collects_stdout_stderr_and_success_exit_code() {
        let body = concat!(
            "event: stdout\ndata: {\"type\":\"init\"}\n\n",
            "data: {\"type\":\"stdout\",\"text\":\"hello\\n\"}\n\n",
            "data: {\"type\":\"stderr\",\"text\":\"oops\"}\n\n",
            "data: {\"type\":\"stdout\",\"text\":\"world\"}\n\n",
            "data: {\"type\":\"execution_complete\",\"exit_code\":0,\"execution_time\":12}\n\n",
        );
        let outcome = parse_command_stream(body);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.stdout, "hello\nworld");
        assert_eq!(outcome.stderr, "oops");
    }

    #[test]
    fn command_stream_uses_the_error_exit_code_for_a_non_zero_command() {
        let body = concat!(
            "data: {\"type\":\"stdout\",\"text\":\"partial\"}\n\n",
            "data: {\"type\":\"error\",\"error\":{\"ename\":\"CommandExecError\",\"evalue\":\"exit status 3\",\"exit_code\":3}}\n\n",
        );
        let outcome = parse_command_stream(body);
        assert_eq!(outcome.exit_code, 3);
        assert_eq!(outcome.stdout, "partial");
    }

    #[test]
    fn command_stream_reports_timeout_error_exit_code() {
        let body = "data: {\"type\":\"error\",\"error\":{\"ename\":\"CommandTimeout\",\"exit_code\":137}}\n\n";
        let outcome = parse_command_stream(body);
        assert_eq!(outcome.exit_code, 137);
    }

    #[test]
    fn command_stream_without_a_trusted_status_is_minus_one() {
        let outcome = parse_command_stream("data: {\"type\":\"execution_complete\"}\n\n");
        assert_eq!(outcome.exit_code, -1);
        let outcome = parse_command_stream("");
        assert_eq!(outcome.exit_code, -1);
        assert!(outcome.stdout.is_empty());
    }

    #[test]
    fn command_stream_skips_invalid_json_events() {
        let body = concat!(
            "data: not-json\n\n",
            "data: {\"type\":\"stdout\",\"text\":\"ok\"}\n\n",
            "data: {\"type\":\"execution_complete\",\"exit_code\":0}\n\n",
        );
        let outcome = parse_command_stream(body);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.stdout, "ok");
    }

    #[test]
    fn relative_file_paths_are_rejected() {
        assert!(require_absolute_path("/workspace/a").is_ok());
        let err = require_absolute_path("workspace/a").unwrap_err();
        assert!(err
            .to_string()
            .contains("OpenSandbox file path must be absolute"));
    }

    #[test]
    fn long_error_bodies_are_truncated_on_a_char_boundary() {
        let long = "\u{00e9}".repeat(400);
        let shortened = truncate_body(long);
        assert!(shortened.ends_with("..."));
        assert!(shortened.len() <= 515);
        assert!(truncate_body("short".to_string()) == "short");
    }
}
