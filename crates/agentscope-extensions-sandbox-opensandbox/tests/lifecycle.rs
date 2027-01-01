//! End-to-end OpenSandbox lifecycle tests driven by the offline `FakeOpenSandboxSdk`.
//!
//! Everything here runs without a network or a live OpenSandbox service: the SDK boundary
//! (`OpenSandboxSdk`) is replaced by the fake, which records create / connect / renew / kill /
//! exec / read / write / close calls and lets tests inject connect (404 vs transport), renew,
//! kill and exec failures.

use std::collections::BTreeMap;
use std::sync::Arc;

use agentscope_extensions_sandbox::kubernetes_files::SandboxFileTransfer;
use agentscope_extensions_sandbox::{
    RemoteBackend, RemoteSandbox, RemoteSandboxHandle, RemoteSandboxStateData,
    SandboxExtensionError,
};
use agentscope_extensions_sandbox_opensandbox::fake::{exec_failure, FAKE_ARCHIVE};
use agentscope_extensions_sandbox_opensandbox::options::SANDBOX_TIMEOUT_EXTRA_KEY;
use agentscope_extensions_sandbox_opensandbox::{
    opensandbox_client_with_sdk, FakeCall, FakeOpenSandboxSdk, OpenSandboxBackend,
    OpenSandboxClientOptions, OpenSandboxSandboxClient,
};
use agentscope_harness::agent::sandbox::{
    Sandbox, SandboxClient, SandboxClientOptions, WorkspaceSpec,
};

fn fake_sdk() -> Arc<FakeOpenSandboxSdk> {
    Arc::new(FakeOpenSandboxSdk::new())
}

fn client(sdk: Arc<FakeOpenSandboxSdk>) -> OpenSandboxSandboxClient {
    opensandbox_client_with_sdk(OpenSandboxClientOptions::new(), sdk).unwrap()
}

fn default_spec() -> WorkspaceSpec {
    WorkspaceSpec::new("/workspace").with_file("README.md", "hi")
}

fn resumed_data(sandbox_id: Option<&str>, owned: bool) -> RemoteSandboxStateData {
    RemoteSandboxStateData {
        session_id: "sess-test".to_string(),
        backend: "opensandbox".to_string(),
        sandbox_id: sandbox_id.map(str::to_string),
        endpoint: "http://localhost:8080".to_string(),
        token: None,
        workspace_root: "/workspace".to_string(),
        sandbox_owned: owned,
        workspace_root_ready: false,
        workspace_projection_hash: None,
        extra: BTreeMap::new(),
        workspace_spec: Some(WorkspaceSpec::new("/workspace")),
        snapshot: None,
    }
}

fn state_data(sandbox: &dyn Sandbox) -> RemoteSandboxStateData {
    RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap()
}

fn exec_calls(sdk: &FakeOpenSandboxSdk) -> Vec<(String, String, String, u64)> {
    sdk.calls()
        .into_iter()
        .filter_map(|call| match call {
            FakeCall::Exec(id, command, cwd, timeout) => Some((id, command, cwd, timeout)),
            _ => None,
        })
        .collect()
}

fn read_calls(sdk: &FakeOpenSandboxSdk) -> Vec<(String, String)> {
    sdk.calls()
        .into_iter()
        .filter_map(|call| match call {
            FakeCall::Read(id, path) => Some((id, path)),
            _ => None,
        })
        .collect()
}

fn write_calls(sdk: &FakeOpenSandboxSdk) -> Vec<(String, String, usize)> {
    sdk.calls()
        .into_iter()
        .filter_map(|call| match call {
            FakeCall::Write(id, path, len) => Some((id, path, len)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn start_creates_once_without_connecting_or_renewing_and_exec_runs_in_the_workspace_root() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    assert!(!sandbox.is_running());

    sandbox.start().await.unwrap();
    assert!(sandbox.is_running());
    assert_eq!(sdk.created_count(), 1);
    assert_eq!(sdk.connect_count(), 0, "a fresh start must not connect");
    assert_eq!(
        sdk.renew_count(),
        0,
        "a fresh sandbox is never renewed on create"
    );
    assert_eq!(
        state_data(sandbox.as_ref()).sandbox_id.as_deref(),
        Some("sbx-1")
    );

    let result = sandbox.exec(None, "echo hi", Some(5)).await.unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "ok");
    let execs = exec_calls(&sdk);
    assert!(
        execs.iter().any(|(id, command, cwd, timeout)| id == "sbx-1"
            && command == "echo hi"
            && cwd == "/workspace"
            && *timeout == 5),
        "exec runs inside the workspace root with the requested timeout: {execs:?}"
    );
}

#[tokio::test]
async fn exec_without_a_timeout_uses_the_default_120_seconds() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    sandbox.exec(None, "sleep 1", None).await.unwrap();
    let execs = exec_calls(&sdk);
    assert!(
        execs
            .iter()
            .any(|(_, command, _, timeout)| command == "sleep 1" && *timeout == 120),
        "the shared glue defaults to 120 seconds: {execs:?}"
    );
}

#[tokio::test]
async fn resuming_an_owned_sandbox_connects_and_renews_the_provider_timeout() {
    let sdk = fake_sdk();
    let options = OpenSandboxClientOptions::new()
        .with_sandbox_timeout_seconds(900)
        .unwrap();
    let client = opensandbox_client_with_sdk(options.clone(), sdk.clone()).unwrap();
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    let json = client.serialize_state(sandbox.state()).unwrap();
    let parsed = client.deserialize_state(&json).unwrap();
    drop(sandbox);

    // A fresh client/backend (empty handle cache) resumes the persisted state.
    let resumed_client = opensandbox_client_with_sdk(options, sdk.clone()).unwrap();
    let mut resumed = resumed_client.resume(&parsed).await.unwrap();
    resumed.start().await.unwrap();

    assert_eq!(
        sdk.created_count(),
        1,
        "resume must not create a second sandbox"
    );
    assert_eq!(sdk.connect_count(), 1);
    assert_eq!(
        sdk.renew_count(),
        1,
        "an owned resumed sandbox is renewed on start"
    );
    assert!(sdk.calls().iter().any(
        |call| matches!(call, FakeCall::Renew(id, seconds) if id == "sbx-1" && *seconds == 900)
    ));
    assert_eq!(
        state_data(resumed.as_ref()).sandbox_id.as_deref(),
        Some("sbx-1")
    );
}

#[tokio::test]
async fn an_unowned_resumed_sandbox_connects_but_is_never_renewed() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let data = resumed_data(Some("sbx-external"), false);
    let mut sandbox = client.resume(&data.to_harness_state()).await.unwrap();
    sandbox.start().await.unwrap();

    assert_eq!(sdk.created_count(), 0);
    assert_eq!(sdk.connect_count(), 1);
    assert_eq!(sdk.renew_count(), 0, "an unowned sandbox is never renewed");
    assert!(sandbox.is_running());
}

#[tokio::test]
async fn connect_transport_failure_keeps_the_existing_sandbox() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let data = resumed_data(Some("sbx-1"), true);
    sdk.push_connect_transport_error();
    let mut sandbox = client.resume(&data.to_harness_state()).await.unwrap();

    let err = sandbox
        .start()
        .await
        .expect_err("a transport failure must surface");
    assert!(err.to_string().contains("connection refused"), "{err}");
    assert_eq!(
        sdk.created_count(),
        0,
        "a transport failure must not recreate"
    );
    assert_eq!(sdk.kill_count(), 0);
    assert!(!sandbox.is_running());
    assert!(sandbox.is_start_failed());
    let data = state_data(sandbox.as_ref());
    assert_eq!(data.sandbox_id.as_deref(), Some("sbx-1"));
    assert!(!data.workspace_root_ready);
}

#[tokio::test]
async fn connect_404_recreates_the_sandbox_without_renewing_it() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let data = resumed_data(Some("gone-sbx"), true);
    sdk.push_connect_not_found();
    let mut sandbox = client.resume(&data.to_harness_state()).await.unwrap();

    sandbox.start().await.unwrap();
    assert_eq!(sdk.connect_count(), 1);
    assert_eq!(
        sdk.created_count(),
        1,
        "only a provider 404 triggers a rebuild"
    );
    assert_eq!(
        sdk.renew_count(),
        0,
        "a recreated sandbox receives its creation timeout"
    );
    assert!(sandbox.is_running());
    let data = state_data(sandbox.as_ref());
    assert_eq!(data.sandbox_id.as_deref(), Some("sbx-1"));
    assert!(data.workspace_root_ready);
}

#[tokio::test]
async fn a_failed_renew_closes_the_handle_and_keeps_the_sandbox_id() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut data = resumed_data(Some("sbx-1"), true);
    data.extra
        .insert(SANDBOX_TIMEOUT_EXTRA_KEY.to_string(), "900".to_string());
    sdk.set_renew_error(SandboxExtensionError::Transport(
        "renew unavailable".to_string(),
    ));
    let mut sandbox = client.resume(&data.to_harness_state()).await.unwrap();

    let err = sandbox
        .start()
        .await
        .expect_err("a renew failure must surface");
    assert!(err.to_string().contains("renew unavailable"), "{err}");
    assert_eq!(sdk.renew_count(), 1);
    assert_eq!(
        sdk.kill_count(),
        0,
        "a renew failure never kills the sandbox"
    );
    assert_eq!(
        sdk.created_count(),
        0,
        "a renew failure never recreates the sandbox"
    );
    assert!(
        sdk.was_closed("sbx-1"),
        "the connected handle is closed on a renew failure"
    );
    assert!(!sandbox.is_running());
    assert!(sandbox.is_start_failed());
    let persisted = state_data(sandbox.as_ref());
    assert_eq!(persisted.sandbox_id.as_deref(), Some("sbx-1"));

    // The handle was discarded, so a later start reconnects (no create) and renews again.
    sdk.with_state(|state| state.renew_error = None);
    sandbox.start().await.unwrap();
    assert_eq!(sdk.connect_count(), 2);
    assert_eq!(sdk.renew_count(), 2);
    assert_eq!(sdk.created_count(), 0);
    assert!(sandbox.is_running());
    assert!(sdk.calls().iter().any(
        |call| matches!(call, FakeCall::Renew(id, seconds) if id == "sbx-1" && *seconds == 900)
    ));
}

#[tokio::test]
async fn stop_keeps_the_sandbox_alive_and_on_retained_releases_the_handle() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    assert!(
        client.supports_retention(),
        "a stopped OpenSandbox stays alive"
    );
    assert_eq!(client.backend_name(), "opensandbox");
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();

    sandbox.stop().await.unwrap();
    assert!(!sandbox.is_running());
    assert_eq!(sdk.kill_count(), 0, "stop must not destroy the sandbox");
    assert!(!sdk.was_closed("sbx-1"), "stop keeps the handle for reuse");

    sandbox.on_retained().await.unwrap();
    assert!(
        sdk.was_closed("sbx-1"),
        "Retain releases the cached connection"
    );
    assert_eq!(
        sdk.kill_count(),
        0,
        "on_retained must not destroy the instance"
    );

    // A later start reconnects the retained instance, renews it and never recreates it. The
    // retained hook released the cached live handle, so the start connects once and the renew
    // reuses that freshly cached handle.
    sandbox.start().await.unwrap();
    assert!(sandbox.is_running());
    assert_eq!(sdk.created_count(), 1);
    assert_eq!(sdk.connect_count(), 1);
    assert_eq!(sdk.renew_count(), 1);

    sandbox.shutdown().await.unwrap();
    assert_eq!(sdk.kill_count(), 1);
    assert!(sdk
        .calls()
        .iter()
        .any(|call| matches!(call, FakeCall::Kill(id) if id == "sbx-1")));
    let data = state_data(sandbox.as_ref());
    assert!(data.sandbox_id.is_none(), "shutdown clears the sandbox id");
    assert!(!sandbox.is_running());
}

#[tokio::test]
async fn delete_kills_an_owned_sandbox_and_skips_an_unowned_one() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    client.delete(sandbox.as_ref()).await.unwrap();
    assert_eq!(sdk.kill_count(), 1);
    assert!(sdk
        .calls()
        .iter()
        .any(|call| matches!(call, FakeCall::Kill(id) if id == "sbx-1")));

    let unowned = resumed_data(Some("sbx-external"), false);
    let sandbox = client.resume(&unowned.to_harness_state()).await.unwrap();
    client.delete(sandbox.as_ref()).await.unwrap();
    assert_eq!(sdk.kill_count(), 1, "an unowned sandbox is never destroyed");
}

#[tokio::test]
async fn persist_workspace_tars_with_bind_mount_excludes_and_reads_the_archive_via_the_handle() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let spec = default_spec().with_bind_mount("mnt", "/host/mnt");
    let mut sandbox = client.create(&spec, None, None).await.unwrap();
    sandbox.start().await.unwrap();

    let archive = sandbox.persist_workspace().await.unwrap();
    assert_eq!(archive, FAKE_ARCHIVE);

    let execs = exec_calls(&sdk);
    let archive_exec_index = execs
        .iter()
        .position(|(_, command, cwd, timeout)| {
            command.starts_with("tar --exclude=./mnt -cf /tmp/agentscope-persist-")
                && cwd == "/workspace"
                && *timeout == 120
        })
        .unwrap_or_else(|| panic!("persist tar command with excludes expected: {execs:?}"));
    let command = &execs[archive_exec_index].1;

    let temp = command
        .split_whitespace()
        .skip_while(|token| *token != "-cf")
        .nth(1)
        .expect("the tar command names the temporary archive")
        .to_string();
    assert!(
        temp.starts_with("/tmp/agentscope-persist-") && temp.ends_with(".tar"),
        "{temp}"
    );

    let reads = read_calls(&sdk);
    assert!(
        reads
            .iter()
            .any(|(id, path)| id == "sbx-1" && *path == temp),
        "the archive is downloaded through the handle file API: {reads:?}"
    );
    let cleanup = execs
        .iter()
        .position(|(_, command, _, timeout)| *command == format!("rm -f {temp}") && *timeout == 30)
        .unwrap_or_else(|| panic!("a best-effort cleanup removes the temp archive: {execs:?}"));
    assert!(
        cleanup > archive_exec_index,
        "the cleanup runs after the archive was produced"
    );
}

#[tokio::test]
async fn persist_workspace_failure_propagates_as_an_error() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    sdk.set_exec_error("tar ", exec_failure("archive failed"));

    let err = sandbox
        .persist_workspace()
        .await
        .expect_err("a failing tar must surface");
    assert!(err.to_string().contains("archive failed"), "{err}");
}

#[tokio::test]
async fn hydrate_workspace_writes_the_archive_then_mkdirs_and_extracts_it() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    let execs_before = exec_calls(&sdk).len();

    sandbox.hydrate_workspace(b"payload").await.unwrap();

    let writes = write_calls(&sdk);
    assert_eq!(
        writes.len(),
        1,
        "the archive is uploaded through the handle file API"
    );
    let (id, temp, len) = writes[0].clone();
    assert_eq!(id, "sbx-1");
    assert!(
        temp.starts_with("/tmp/agentscope-hydrate-") && temp.ends_with(".tar"),
        "{temp}"
    );
    assert_eq!(len, 7);

    let execs = exec_calls(&sdk);
    let hydrate_execs = &execs[execs_before..];
    assert_eq!(
        hydrate_execs.len(),
        3,
        "mkdir + extract + cleanup: {hydrate_execs:?}"
    );
    assert_eq!(
        hydrate_execs[0],
        (
            "sbx-1".to_string(),
            "mkdir -p /workspace".to_string(),
            "/".to_string(),
            30
        ),
        "mkdir -p runs from / because the workspace root may not exist yet"
    );
    assert_eq!(
        hydrate_execs[1],
        (
            "sbx-1".to_string(),
            format!("tar -xpf {temp} -C /workspace"),
            "/workspace".to_string(),
            120
        )
    );
    assert_eq!(
        hydrate_execs[2],
        (
            "sbx-1".to_string(),
            format!("rm -f {temp}"),
            "/workspace".to_string(),
            30
        )
    );
}

#[tokio::test]
async fn hydrate_workspace_with_an_empty_archive_is_a_no_op() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    let calls_before = sdk.calls().len();

    sandbox.hydrate_workspace(&[]).await.unwrap();
    assert_eq!(
        sdk.calls().len(),
        calls_before,
        "an empty archive touches nothing"
    );
}

#[tokio::test]
async fn hydrate_workspace_extract_failure_still_cleans_the_temp_archive() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    sdk.set_exec_error("tar -xpf", exec_failure("extract failed"));

    let err = sandbox
        .hydrate_workspace(b"payload")
        .await
        .expect_err("a failing extract must surface");
    assert!(err.to_string().contains("extract failed"), "{err}");
    let execs = exec_calls(&sdk);
    assert!(
        execs.iter().any(|(_, command, _, timeout)| command
            .starts_with("rm -f /tmp/agentscope-hydrate-")
            && *timeout == 30),
        "the best-effort cleanup still removes the temp archive: {execs:?}"
    );
}

#[tokio::test]
async fn workspace_spec_root_overrides_the_configured_default_workspace_root() {
    let sdk = fake_sdk();
    let options = OpenSandboxClientOptions::new()
        .with_workspace_root("/srv/default")
        .unwrap();
    let client = opensandbox_client_with_sdk(options, sdk.clone()).unwrap();

    // No workspace spec root -> the backend's configured default applies.
    let mut sandbox = client
        .create(&WorkspaceSpec::default(), None, None)
        .await
        .unwrap();
    sandbox.start().await.unwrap();
    sandbox.exec(None, "pwd", Some(5)).await.unwrap();
    let execs = exec_calls(&sdk);
    assert!(
        execs
            .iter()
            .any(|(_, command, cwd, _)| command == "pwd" && cwd == "/srv/default"),
        "{execs:?}"
    );
    assert_eq!(state_data(sandbox.as_ref()).workspace_root, "/srv/default");

    // An explicit workspace spec root wins over the backend default.
    let spec = WorkspaceSpec::new("/srv/custom/").with_file("a.txt", "hi");
    let mut sandbox = client.create(&spec, None, None).await.unwrap();
    sandbox.start().await.unwrap();
    sandbox.exec(None, "ls", Some(5)).await.unwrap();
    let execs = exec_calls(&sdk);
    assert!(
        execs
            .iter()
            .any(|(_, command, cwd, _)| command == "ls" && cwd == "/srv/custom"),
        "{execs:?}"
    );
    let data = state_data(sandbox.as_ref());
    assert_eq!(data.workspace_root, "/srv/custom");
    assert_eq!(
        data.workspace_spec.unwrap().root.to_string_lossy(),
        "/srv/custom"
    );
}

#[tokio::test]
async fn state_round_trip_preserves_the_creation_settings_and_workspace_root() {
    let sdk = fake_sdk();
    let options = OpenSandboxClientOptions::new()
        .with_endpoint("https://gateway.example.com:8443")
        .unwrap()
        .with_api_key("secret-key")
        .with_image("python:3.12")
        .unwrap()
        .with_entrypoint(["python", "-m", "http.server"])
        .unwrap()
        .with_resource_limits([("cpu", "2"), ("memory", "4Gi")])
        .unwrap()
        .with_sandbox_timeout_seconds(900)
        .unwrap()
        .with_workspace_root("/srv/ws")
        .unwrap();
    let client = opensandbox_client_with_sdk(options.clone(), sdk.clone()).unwrap();

    let mut sandbox = client
        .create(&WorkspaceSpec::default(), None, None)
        .await
        .unwrap();
    sandbox.start().await.unwrap();
    let state = sandbox.state().clone();
    let json = client.serialize_state(&state).unwrap();
    let parsed = client.deserialize_state(&json).unwrap();
    let data = RemoteSandboxStateData::from_harness_state(&parsed).unwrap();

    assert_eq!(data.backend, "opensandbox");
    assert_eq!(data.endpoint, "https://gateway.example.com:8443");
    assert_eq!(data.workspace_root, "/srv/ws");
    assert_eq!(data.sandbox_id.as_deref(), Some("sbx-1"));
    assert_eq!(
        data.extra.get("opensandbox.image").map(String::as_str),
        Some("python:3.12")
    );
    assert_eq!(
        data.extra.get("opensandbox.entrypoint").map(String::as_str),
        Some("[\"python\",\"-m\",\"http.server\"]")
    );
    assert_eq!(
        data.extra
            .get(SANDBOX_TIMEOUT_EXTRA_KEY)
            .map(String::as_str),
        Some("900")
    );

    // Resume against a client whose configured defaults differ: the persisted creation settings
    // must drive the rebuilt backend (`for_resumed_state`). A 404 forces a recreate so the
    // create request shows which creation settings were used.
    let fresh_sdk = fake_sdk();
    let resuming_client =
        opensandbox_client_with_sdk(OpenSandboxClientOptions::new(), fresh_sdk.clone()).unwrap();
    fresh_sdk.push_connect_not_found();
    let mut resumed = resuming_client.resume(&parsed).await.unwrap();
    resumed.start().await.unwrap();

    assert_eq!(fresh_sdk.connect_count(), 1);
    assert_eq!(fresh_sdk.created_count(), 1);
    assert!(
        fresh_sdk
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Create(image) if image == "python:3.12")),
        "the persisted creation image is reused by the rebuilt backend: {:?}",
        fresh_sdk.calls()
    );
    let resumed_data = state_data(resumed.as_ref());
    assert_eq!(resumed_data.workspace_root, "/srv/ws");
    assert_eq!(
        resumed_data
            .extra
            .get("opensandbox.image")
            .map(String::as_str),
        Some("python:3.12")
    );
}

#[tokio::test]
async fn resume_with_options_overrides_the_persisted_workspace_root() {
    let sdk = fake_sdk();
    let client = client(sdk.clone());
    let mut sandbox = client.create(&default_spec(), None, None).await.unwrap();
    sandbox.start().await.unwrap();
    let state = sandbox.state().clone();
    drop(sandbox);

    let options = SandboxClientOptions {
        workspace_root: Some("/custom/root".to_string()),
        ..Default::default()
    };
    let mut resumed = client
        .resume_with_options(&state, Some(&options))
        .await
        .unwrap();
    resumed.start().await.unwrap();
    resumed.exec(None, "pwd", Some(5)).await.unwrap();

    let data = state_data(resumed.as_ref());
    assert_eq!(data.workspace_root, "/custom/root");
    assert_eq!(
        data.workspace_spec.unwrap().root.to_string_lossy(),
        "/custom/root"
    );
    let execs = exec_calls(&sdk);
    assert!(
        execs
            .iter()
            .any(|(_, command, cwd, _)| command == "pwd" && cwd == "/custom/root"),
        "{execs:?}"
    );
}

#[tokio::test]
async fn file_transfer_uses_the_handle_file_api_and_closes_with_the_sandbox() {
    let sdk = fake_sdk();
    let backend = Arc::new(
        OpenSandboxBackend::with_sdk(OpenSandboxClientOptions::new(), sdk.clone()).unwrap(),
    );
    let mut sandbox = RemoteSandbox::new(backend, resumed_data(None, true), None);
    // The adapter is refreshed once the handle is established, so it is absent before start.
    assert!(sandbox.file_transfer().is_none());
    sandbox.start().await.unwrap();
    let transfer: Arc<dyn SandboxFileTransfer> = sandbox
        .file_transfer()
        .expect("OpenSandbox publishes a native file transfer adapter");

    assert!(transfer.supports_file_transfer("/workspace/a.txt"));
    assert!(!transfer.supports_file_transfer("relative/a.txt"));

    // Upload: `mkdir -p` of the parent directory (from the workspace root) then the file write.
    let execs_before = exec_calls(&sdk).len();
    transfer
        .upload_file("/workspace/sub/a.txt", b"hi")
        .await
        .unwrap();
    let execs = exec_calls(&sdk);
    let upload_execs = &execs[execs_before..];
    assert_eq!(upload_execs.len(), 1, "{upload_execs:?}");
    assert_eq!(
        upload_execs[0],
        (
            "sbx-1".to_string(),
            "mkdir -p /workspace/sub".to_string(),
            "/workspace".to_string(),
            30
        )
    );
    let writes = write_calls(&sdk);
    assert_eq!(
        writes,
        vec![("sbx-1".to_string(), "/workspace/sub/a.txt".to_string(), 2)]
    );

    // Download reads the file back through the handle file API.
    let downloaded = transfer
        .download_file("/workspace/sub/a.txt")
        .await
        .unwrap();
    assert_eq!(downloaded, b"hi");
    assert!(read_calls(&sdk)
        .iter()
        .any(|(id, path)| id == "sbx-1" && path == "/workspace/sub/a.txt"));

    // A top-level path has no parent to create.
    let execs_before = exec_calls(&sdk).len();
    transfer.upload_file("/file.txt", b"x").await.unwrap();
    assert_eq!(exec_calls(&sdk).len(), execs_before);

    // Relative paths are rejected before any remote call.
    let err = transfer
        .upload_file("workspace/a.txt", b"x")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("must be absolute"), "{err}");
    let err = transfer.download_file("workspace/a.txt").await.unwrap_err();
    assert!(err.to_string().contains("must be absolute"), "{err}");

    // Shutting the sandbox down closes the adapter; it then refuses work with a typed code.
    sandbox.shutdown().await.unwrap();
    assert!(sandbox.file_transfer().is_none());
    let err = transfer
        .upload_file("/workspace/a.txt", b"x")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("SANDBOX_CONNECTION_CLOSED")
            && err
                .to_string()
                .contains("OpenSandbox file transfer is closed"),
        "{err}"
    );
    let err = transfer
        .download_file("/workspace/a.txt")
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("SANDBOX_CONNECTION_CLOSED"),
        "{err}"
    );
}

#[tokio::test]
async fn backend_trait_methods_behave_through_the_remote_backend_contract() {
    let sdk = fake_sdk();
    let backend =
        OpenSandboxBackend::with_sdk(OpenSandboxClientOptions::new(), sdk.clone()).unwrap();
    assert_eq!(backend.backend_name(), "opensandbox");
    assert_eq!(backend.endpoint_base(), "http://localhost:8080");
    assert_eq!(backend.workspace_root(), "/workspace");
    assert!(backend.supports_retention());
    assert!(backend.is_not_found(&SandboxExtensionError::Http {
        status: 404,
        body: String::new()
    }));
    assert!(!backend.is_not_found(&SandboxExtensionError::Transport("x".to_string())));

    let handle: RemoteSandboxHandle = backend.create_sandbox("sess").await.unwrap();
    assert_eq!(handle.id, "sbx-1");
    assert_eq!(
        handle.extra.get("opensandbox.image").map(String::as_str),
        Some("ubuntu:22.04")
    );

    let output = backend.exec_in(&handle, "ls", None, 42).await.unwrap();
    assert_eq!(output.exit_code, 0);
    let execs = exec_calls(&sdk);
    assert!(
        execs.iter().any(|(id, command, cwd, timeout)| id == "sbx-1"
            && command == "ls"
            && cwd == "/workspace"
            && *timeout == 42),
        "exec_in without a cwd runs in the configured workspace root: {execs:?}"
    );

    // The live handle is cached: exec does not connect again.
    assert_eq!(sdk.connect_count(), 0);
    backend.kill_sandbox(&handle.id).await.unwrap();
    assert_eq!(sdk.kill_count(), 1);
    assert!(sdk.was_closed("sbx-1"), "kill releases the cached handle");

    // connect_sandbox opens (and caches) a handle for an existing sandbox id.
    let connected = backend.connect_sandbox("sbx-existing").await.unwrap();
    assert_eq!(connected.id, "sbx-existing");
    assert_eq!(sdk.connect_count(), 1);
}
