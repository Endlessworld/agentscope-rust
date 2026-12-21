//! The capability → method contract of the v2 graph, driven from one table (ACP2-13).
//!
//! Advertising a capability in `initialize` promises a method a client can call: every flag the
//! agent advertises must have a request that comes back with a real outcome, never
//! "method not found". [`CONTRACTS`] is the single table where that promise is written down. The
//! test reads the flags out of the live `initialize` response, checks that the `_meta` mirror
//! lists exactly those flags, requires every advertised flag to have a row, and then runs the
//! row's probe.
//!
//! The complement matters too: a method the agent keeps routed but does not advertise must answer
//! the code the spec prescribes (`-32602` for a rejected optional field) instead of disappearing.
//! `systemPrompt` covers that for a capability (this agent is built from a `model_factory`, which
//! has no channel for the text), and the cancel methods cover it for tools and terminals: they are
//! routed by design and answer `-32602` when nothing is cancellable.
//!
//! Everything runs in-process over `Channel::duplex` with the shared scripted model: no network,
//! no key.
#![cfg(feature = "acp-v2")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v2::schema as v2;
use agent_client_protocol::v2::ConnectionTo;
use agent_client_protocol::{Agent, Channel, Client, ErrorCode};
use agentscope_extensions_acp::AcpCodingAgent;
use agentscope_harness::agent::HarnessAgent;

fn session_factory(
    root: PathBuf,
) -> impl Fn(PathBuf, &str) -> HarnessAgent + Send + Sync + 'static {
    move |_cwd, session_id| {
        HarnessAgent::builder()
            .name("acp-v2-contract-test")
            .model(Arc::new(common::StubModel::new("done")))
            .session_id(session_id)
            .cwd(root.clone())
            .workspace(root.join(".agentscope").join("workspace"))
            .disable_memory_hooks()
            .max_iters(2)
            .build()
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "agentscope_acp_v2_contract_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// The request a contract row sends to prove its method answers.
#[derive(Clone, Copy)]
enum Probe {
    /// Baseline in v2: no capability flag gates `session/list`.
    ListSessions,
    Delete,
    /// `session/new` carrying `additionalDirectories`.
    AdditionalDirectories,
    /// `session/new` carrying `systemPrompt`.
    SystemPrompt,
    Fork,
    Archive,
    Status,
    Title,
    Options,
    Providers,
    AuthStatus,
    Quota,
}

/// What to assert when the flag is *not* advertised.
#[derive(Clone, Copy)]
enum Unadvertised {
    /// The client must not send the request without the flag, so there is nothing to probe.
    Skip,
    /// The method stays routed and rejects the optional field with `-32602` rather than
    /// accepting it and dropping the value.
    RejectInvalidParams,
}

struct Contract {
    /// The flag, spelled as the agent mirrors it into `_meta`.
    flag: &'static str,
    /// The method (or method plus field) the flag promises.
    method: &'static str,
    probe: Probe,
    unadvertised: Unadvertised,
}

/// Every capability the v2 graph can advertise, with the request that must answer it.
const CONTRACTS: &[Contract] = &[
    Contract {
        flag: "delete",
        method: "session/delete",
        probe: Probe::Delete,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "additionalDirectories",
        method: "session/new(additionalDirectories)",
        probe: Probe::AdditionalDirectories,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "systemPrompt",
        method: "session/new(systemPrompt)",
        probe: Probe::SystemPrompt,
        unadvertised: Unadvertised::RejectInvalidParams,
    },
    Contract {
        flag: "fork",
        method: "session/fork",
        probe: Probe::Fork,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "archive",
        method: "session/archive",
        probe: Probe::Archive,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "status",
        method: "session/status",
        probe: Probe::Status,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "title",
        method: "session/set_title",
        probe: Probe::Title,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "options",
        method: "session/options",
        probe: Probe::Options,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "providers",
        method: "providers/list",
        probe: Probe::Providers,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "authStatus",
        method: "auth/status",
        probe: Probe::AuthStatus,
        unadvertised: Unadvertised::Skip,
    },
    Contract {
        flag: "quota",
        method: "quota/status",
        probe: Probe::Quota,
        unadvertised: Unadvertised::Skip,
    },
];

/// Sends the row's probe. `Ok` means the method answered the promise.
async fn run_probe(
    connection: &ConnectionTo<Agent>,
    probe: Probe,
    root: &Path,
) -> Result<(), agent_client_protocol::Error> {
    match probe {
        Probe::ListSessions => connection
            .send_request(v2::ListSessionsRequest::new())
            .block_task()
            .await
            .map(|_| ()),
        Probe::Options => connection
            .send_request(v2::SessionOptionsRequest::new(root.to_path_buf()))
            .block_task()
            .await
            .map(|_| ()),
        Probe::Providers => connection
            .send_request(v2::ListProvidersRequest::new())
            .block_task()
            .await
            .map(|_| ()),
        Probe::AuthStatus => connection
            .send_request(v2::AuthStatusRequest::new())
            .block_task()
            .await
            .map(|_| ()),
        Probe::Quota => connection
            .send_request(v2::QuotaStatusRequest::new())
            .block_task()
            .await
            .map(|_| ()),
        Probe::AdditionalDirectories => {
            let extra = root.join("additional-root");
            std::fs::create_dir_all(&extra).expect("create the additional root");
            connection
                .send_request(
                    v2::NewSessionRequest::new(root.to_path_buf())
                        .additional_directories(vec![extra]),
                )
                .block_task()
                .await
                .map(|_| ())
        }
        Probe::SystemPrompt => {
            let prompt = v2::SystemPrompt::new(vec![v2::ContentBlock::Text(v2::TextContent::new(
                "always answer in haiku",
            ))]);
            connection
                .send_request(v2::NewSessionRequest::new(root.to_path_buf()).system_prompt(prompt))
                .block_task()
                .await
                .map(|_| ())
        }
        Probe::Delete | Probe::Fork | Probe::Archive | Probe::Status | Probe::Title => {
            // These methods operate on a session, so the probe brings its own.
            let created = connection
                .send_request(v2::NewSessionRequest::new(root.to_path_buf()))
                .block_task()
                .await?;
            let session_id = created.session_id;
            match probe {
                Probe::Delete => connection
                    .send_request(v2::DeleteSessionRequest::new(session_id))
                    .block_task()
                    .await
                    .map(|_| ()),
                Probe::Fork => {
                    // A durable thread materialises on the session's first turn, so forking a
                    // session that never ran one answers NOT_FOUND: a domain error, not a
                    // missing method. Run a turn first so the probe tests the advertised
                    // promise (same setup as `v2_session_fork_copies_the_conversation...`).
                    connection
                        .send_request(v2::PromptRequest::new(
                            session_id.clone(),
                            vec![v2::ContentBlock::Text(v2::TextContent::new("hello"))],
                        ))
                        .block_task()
                        .await?;
                    connection
                        .send_request(v2::ForkSessionRequest::new(session_id, root.to_path_buf()))
                        .block_task()
                        .await
                        .map(|_| ())
                }
                Probe::Archive => connection
                    .send_request(v2::ArchiveSessionRequest::new(session_id))
                    .block_task()
                    .await
                    .map(|_| ()),
                Probe::Status => connection
                    .send_request(v2::SessionStatusRequest::new(session_id))
                    .block_task()
                    .await
                    .map(|_| ()),
                Probe::Title => connection
                    .send_request(v2::SetSessionTitleRequest::new(
                        session_id,
                        "contract probe",
                    ))
                    .block_task()
                    .await
                    .map(|_| ()),
                _ => unreachable!("the session-scoped probes were matched above"),
            }
        }
    }
}

/// The advertised session flags, in the spelling the agent mirrors into `_meta`.
///
/// `session.prompt` and `session.mcp` are advertisement-only: both are answered by baseline
/// methods (`session/prompt`, and the `mcpServers` field of `session/new`), and probing them here
/// would need a model turn or a live MCP server. They are covered by `acp_v2_session_test` and
/// `acp_v2_mcp_test`; this table only holds flags that gate a dedicated method.
fn advertised_session_flags(caps: &v2::SessionCapabilities) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if caps.delete.is_some() {
        flags.push("delete");
    }
    if caps.additional_directories.is_some() {
        flags.push("additionalDirectories");
    }
    if caps.system_prompt.is_some() {
        flags.push("systemPrompt");
    }
    if caps.fork.is_some() {
        flags.push("fork");
    }
    if caps.archive.is_some() {
        flags.push("archive");
    }
    if caps.status.is_some() {
        flags.push("status");
    }
    if caps.title.is_some() {
        flags.push("title");
    }
    if caps.options.is_some() {
        flags.push("options");
    }
    flags
}

/// The `io.animus/*` mirror value as a sorted list of flag names.
fn mirrored_flags(meta: Option<&v2::Meta>, key: &str) -> Vec<String> {
    let mut flags: Vec<String> = meta
        .and_then(|meta| meta.get(key))
        .and_then(|value| value.as_array())
        .unwrap_or_else(|| panic!("`_meta[\"{key}\"]` must be an array of flag names"))
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    flags.sort();
    flags
}

fn sorted(names: impl IntoIterator<Item = &'static str>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().map(str::to_string).collect();
    names.sort();
    names
}

#[tokio::test]
async fn every_advertised_capability_answers_its_method() {
    let root = temp_root("table");
    let (agent_channel, client_channel) = Channel::duplex();
    let agent = AcpCodingAgent::builder()
        .model_factory(session_factory(root.clone()))
        .build()
        .expect("build AcpCodingAgent");
    let agent_task = tokio::spawn(async move { agent.run_with_transport(agent_channel).await });
    let client_root = root.clone();

    Client
        .v2()
        .on_receive_notification(
            async move |_notification: v2::UpdateSessionNotification, _cx| Ok(()),
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            client_channel,
            |connection: ConnectionTo<Agent>| async move {
                let init = connection
                    .send_request(v2::InitializeRequest::new(
                        ProtocolVersion::V2,
                        v2::Implementation::new("v2-contract-client", "0.0.0"),
                    ))
                    .block_task()
                    .await?;
                let caps = &init.capabilities;
                let session_caps = caps
                    .session
                    .as_ref()
                    .expect("v2 agents advertise the session capability block");

                // --- what is advertised, and whether `_meta` mirrors exactly that ---
                let session_flags = advertised_session_flags(session_caps);
                assert_eq!(
                    mirrored_flags(session_caps.meta.as_ref(), "io.animus/sessionCaps"),
                    sorted(session_flags.iter().copied()),
                    "`io.animus/sessionCaps` must list exactly the advertised session flags"
                );
                let mut top_flags: Vec<&'static str> = Vec::new();
                if caps.providers.is_some() {
                    top_flags.push("providers");
                }
                if caps.auth.as_ref().is_some_and(|auth| auth.status.is_some()) {
                    top_flags.push("authStatus");
                }
                if caps.quota.is_some() {
                    top_flags.push("quota");
                }
                assert_eq!(
                    mirrored_flags(caps.meta.as_ref(), "io.animus/caps"),
                    sorted(top_flags.iter().copied()),
                    "`io.animus/caps` must list exactly the advertised top-level flags"
                );

                // --- every flag the `_meta` mirror publishes has a row: a new capability (or a
                // newly advertised optional one) cannot slip in unprobed ---
                for flag in session_flags.iter().chain(top_flags.iter()) {
                    assert!(
                        CONTRACTS.iter().any(|contract| contract.flag == *flag),
                        "the agent advertises `{flag}` but the contract table has no row for it"
                    );
                }

                // --- run every row whose flag this agent advertises ---
                let mut exercised = 0usize;
                let mut failures: Vec<String> = Vec::new();
                for contract in CONTRACTS {
                    let advertised = session_flags.contains(&contract.flag)
                        || top_flags.contains(&contract.flag);
                    if advertised {
                        exercised += 1;
                        if let Err(error) =
                            run_probe(&connection, contract.probe, &client_root).await
                        {
                            failures.push(format!(
                                "{} promises {} but the call failed: {error:?}",
                                contract.flag, contract.method
                            ));
                        }
                        continue;
                    }
                    match contract.unadvertised {
                        Unadvertised::Skip => {}
                        Unadvertised::RejectInvalidParams => {
                            exercised += 1;
                            match run_probe(&connection, contract.probe, &client_root).await {
                                Ok(()) => failures.push(format!(
                                    "{} is not advertised, so {} must not accept the field",
                                    contract.flag, contract.method
                                )),
                                Err(error) if error.code != ErrorCode::INVALID_PARAMS => {
                                    failures.push(format!(
                                        "{} is not advertised, so {} must answer -32602, got {error:?}",
                                        contract.flag, contract.method
                                    ))
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
                assert!(
                    exercised >= 8,
                    "only {exercised} contract rows were exercised; the table must keep covering \
                     the advertised surface"
                );
                assert!(
                    failures.is_empty(),
                    "the capability -> method contract is broken:\n{}",
                    failures.join("\n")
                );

                // `session/list` is baseline in v2 (no flag gates it), so it is not a row, but a
                // client without it cannot drive any list-based flow.
                run_probe(&connection, Probe::ListSessions, &client_root)
                    .await
                    .expect("session/list is baseline in v2 and must always answer");

                Ok(())
            },
        )
        .await
        .expect("v2 client run");

    agent_task.await.expect("agent task").expect("agent run");
    let _ = std::fs::remove_dir_all(&root);
}

/// The two cancel methods are routed unconditionally and gate themselves on whether the target is
/// cancellable, so "nothing registered" must produce the spec's `-32602` — never a missing method.
#[tokio::test]
async fn the_cancel_methods_answer_the_spec_error_instead_of_method_not_found() {
    let root = temp_root("cancel");
    let (agent_channel, client_channel) = Channel::duplex();
    let agent = AcpCodingAgent::builder()
        .model_factory(session_factory(root.clone()))
        .build()
        .expect("build AcpCodingAgent");
    let agent_task = tokio::spawn(async move { agent.run_with_transport(agent_channel).await });
    let client_root = root.clone();

    Client
        .v2()
        .on_receive_notification(
            async move |_notification: v2::UpdateSessionNotification, _cx| Ok(()),
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            client_channel,
            |connection: ConnectionTo<Agent>| async move {
                connection
                    .send_request(v2::InitializeRequest::new(
                        ProtocolVersion::V2,
                        v2::Implementation::new("v2-contract-cancel-client", "0.0.0"),
                    ))
                    .block_task()
                    .await?;
                let session_id = connection
                    .send_request(v2::NewSessionRequest::new(client_root.clone()))
                    .block_task()
                    .await?
                    .session_id;

                let outcomes: [(&str, Result<(), agent_client_protocol::Error>); 2] = [
                    (
                        "tool_call/cancel",
                        connection
                            .send_request(v2::CancelToolCallRequest::new(
                                session_id.clone(),
                                "no-such-tool-call",
                            ))
                            .block_task()
                            .await
                            .map(|_| ()),
                    ),
                    (
                        "terminal/cancel",
                        connection
                            .send_request(v2::CancelTerminalRequest::new(
                                session_id.clone(),
                                "no-such-terminal",
                            ))
                            .block_task()
                            .await
                            .map(|_| ()),
                    ),
                ];
                for (method, outcome) in outcomes {
                    let error = match outcome {
                        Ok(()) => panic!(
                            "{method} cancelled a tool call / terminal nothing had registered"
                        ),
                        Err(error) => error,
                    };
                    assert_eq!(
                        error.code,
                        ErrorCode::INVALID_PARAMS,
                        "{method} must answer the spec's -32602 when nothing is cancellable, \
                         not be missing from the v2 graph: {error:?}"
                    );
                }
                Ok(())
            },
        )
        .await
        .expect("v2 client run");

    agent_task.await.expect("agent task").expect("agent run");
    let _ = std::fs::remove_dir_all(&root);
}
