//! L2: one durable tool call is one ACP `session/prompt`.

mod common;

use std::sync::{Arc, Mutex};

use agentscope_durable::executor::Executor;
use agentscope_durable::preview::{Preview, PreviewSink};
use agentscope_durable::types::*;
use agentscope_durable_adapter_acp::scripted::{Call, PromptStep, ScriptedPeer};
use agentscope_durable_adapter_acp::PermissionPolicy;
use common::{executor, profile};
use serde_json::{json, Value};

fn thread() -> ThreadKey {
    ThreadKey::new(SessionKey::new("ns", "s1").expect("session"), "main").expect("thread")
}

fn request(arguments: Value) -> ExecutionRequest {
    let call = ToolCall::new("call-1", "local", "acp", arguments).expect("call");
    ExecutionRequest::new("exec-1", thread(), "turn-1", call).expect("request")
}

fn allow_options() -> Vec<Value> {
    vec![
        json!({ "optionId": "allow-1", "name": "Allow once", "kind": "allow_once" }),
        json!({ "optionId": "deny-1", "name": "Reject once", "kind": "reject_once" }),
    ]
}

#[tokio::test]
async fn one_tool_call_is_one_prompt_and_the_result_is_the_tool_result() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-9");
    peer.push_prompt(vec![PromptStep::text("analysis"), PromptStep::finish()]);
    let executor = executor(&peer);

    let result = executor
        .start(&request(json!({ "text": "analyze" })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
    assert_eq!(result.handle.as_deref(), Some("ses-9"));
    assert_eq!(result.result["sessionId"], "ses-9");
    assert_eq!(result.result["stopReason"], "end_turn");
    assert_eq!(
        result.result["message"],
        json!([{ "type": "text", "text": "analysis" }])
    );
    assert!(result.error.is_none());

    let calls = peer.calls();
    assert!(matches!(&calls[0], Call::Initialize(_)));
    assert!(matches!(&calls[1], Call::NewSession { .. }));
    match &calls[2] {
        Call::Prompt {
            session_id,
            blocks,
            meta,
        } => {
            assert_eq!(session_id, "ses-9");
            assert_eq!(blocks, &vec![json!({ "type": "text", "text": "analyze" })]);
            assert_eq!(meta["durable"]["executionId"], "exec-1");
            assert_eq!(meta["durable"]["turnId"], "turn-1");
            assert_eq!(meta["durable"]["callId"], "call-1");
        }
        other => panic!("expected a prompt, got {other:?}"),
    }
    assert!(matches!(calls.last(), Some(Call::Close)));
}

#[tokio::test]
async fn a_session_id_and_a_config_option_are_applied_before_the_prompt() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let executor = executor(&peer);

    let result = executor
        .start(&request(json!({
            "text": "hi",
            "sessionId": "ses-old",
            "configOption": { "id": "model", "value": "fast" }
        })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
    assert_eq!(result.handle.as_deref(), Some("ses-old"));

    let calls = peer.calls();
    assert!(matches!(&calls[1], Call::LoadSession { session_id, .. } if session_id == "ses-old"));
    assert!(matches!(
        &calls[2],
        Call::SetConfigOption { session_id, config_id, value }
            if session_id == "ses-old" && config_id == "model" && value == "fast"
    ));
    assert!(matches!(&calls[3], Call::Prompt { session_id, .. } if session_id == "ses-old"));
    assert!(calls
        .iter()
        .all(|call| !matches!(call, Call::NewSession { .. })));
}

#[tokio::test]
async fn a_refusal_is_a_failed_execution_with_the_reason() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish_with("refusal")]);
    let result = executor(&peer)
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Failed);
    assert_eq!(result.result, Value::Null);
    assert!(result.error.expect("error").contains("refusal"));
}

#[tokio::test]
async fn a_broken_prompt_stream_is_an_error_so_the_ledger_can_record_unknown() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::Fail("connection reset".to_string())]);
    let error = executor(&peer)
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect_err("must fail");
    assert!(error.message().contains("connection reset"), "{error}");
}

#[tokio::test]
async fn a_rejected_session_new_is_a_failed_execution() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.fail_new_session("auth required");
    let result = executor(&peer)
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("answered");
    assert_eq!(result.state, ExecutionState::Failed);
    assert!(result.handle.is_none());
    assert!(result.error.expect("error").contains("auth required"));
}

#[tokio::test]
async fn a_rejected_session_load_is_a_failed_execution() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.fail_load_session("unknown session");
    let result = executor(&peer)
        .start(&request(json!({ "text": "hi", "sessionId": "ses-old" })))
        .await
        .expect("answered");
    assert_eq!(result.state, ExecutionState::Failed);
    assert!(result.error.expect("error").contains("unknown session"));
    assert_eq!(peer.prompt_count(), 0);
}

#[tokio::test]
async fn a_call_with_invalid_arguments_never_connects() {
    let peer = Arc::new(ScriptedPeer::new());
    let executor = executor(&peer);

    assert!(executor.validate_start(&request(json!({}))).is_err());
    let error = executor
        .start(&request(
            json!({ "text": "hi", "configOption": { "id": "model" } }),
        ))
        .await
        .expect_err("invalid");
    assert!(error.message().contains("configOption"), "{error}");
    let error = executor
        .start(&request(json!({ "text": "hi", "sessionId": "" })))
        .await
        .expect_err("invalid");
    assert!(error.message().contains("sessionId"), "{error}");
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn a_call_for_another_tool_is_invalid() {
    let peer = Arc::new(ScriptedPeer::new());
    let call = ToolCall::new("call-1", "local", "bash", json!({ "text": "hi" })).expect("call");
    let request = ExecutionRequest::new("exec-1", thread(), "turn-1", call).expect("request");
    let error = executor(&peer)
        .validate_start(&request)
        .expect_err("invalid");
    assert!(error.message().contains("unknown ACP tool"), "{error}");
}

#[tokio::test]
async fn a_custom_tool_name_is_the_only_name_that_validates() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let executor = executor(&peer).with_tool_name("codex");
    assert!(executor
        .validate_start(&request(json!({ "text": "hi" })))
        .is_err());

    let call = ToolCall::new("call-1", "local", "codex", json!({ "text": "hi" })).expect("call");
    let request = ExecutionRequest::new("exec-1", thread(), "turn-1", call).expect("request");
    assert!(executor.validate_start(&request).is_ok());
    let result = executor.start(&request).await.expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
}

#[tokio::test]
async fn streaming_updates_reach_the_preview_sink() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::text("hello"),
        PromptStep::ClientEffect {
            kind: "fs_read".to_string(),
            data: json!({ "path": "a.txt" }),
        },
        PromptStep::finish(),
    ]);
    let seen: Arc<Mutex<Vec<Preview>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let sink: PreviewSink = Arc::new(move |frame| {
        captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(frame);
    });

    let result = executor(&peer)
        .start_with_preview(&request(json!({ "text": "hi" })), sink)
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
    let frames = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(
        frames,
        vec![
            Preview::Progress(json!({
                "acp": "update",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello" }
                }
            })),
            Preview::Progress(json!({
                "acp": "client_effect",
                "kind": "fs_read",
                "data": { "path": "a.txt" }
            }))
        ]
    );
}

#[tokio::test]
async fn a_permission_request_is_denied_because_l2_has_no_one_to_ask() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::text("denied"),
        PromptStep::finish(),
    ]);
    let result = executor(&peer)
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "selected", "optionId": "deny-1" } })
        )]
    );
}

#[tokio::test]
async fn auto_allow_is_honoured_when_explicitly_configured() {
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![
        PromptStep::permission("tc-1", allow_options()),
        PromptStep::finish(),
    ]);
    let executor = executor(&peer).with_permission(PermissionPolicy::AutoAllow);
    executor
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("start");
    assert_eq!(
        peer.responses(),
        vec![(
            "req-1".to_string(),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
        )]
    );
}

#[tokio::test]
async fn lookup_and_cancel_across_processes_are_unknown_and_nothing_promises_recovery() {
    let peer = Arc::new(ScriptedPeer::new());
    let executor = executor(&peer);
    let capabilities = executor.capabilities();
    assert!(!capabilities.lookup_by_execution_id);
    assert!(!capabilities.idempotent_start);
    assert!(!capabilities.cancellation);

    let request = request(json!({ "text": "hi" }));
    assert_eq!(
        executor.query(&request).await.expect("query").state,
        ExecutionState::Unknown
    );
    assert_eq!(
        executor.cancel(&request).await.expect("cancel").state,
        ExecutionState::Unknown
    );
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn a_default_executor_without_the_stdio_feature_reports_that_clearly() {
    // `AcpAgentExecutor::new` builds the stdio transport: a build without stdio must say so
    // instead of panicking, and with stdio a missing agent binary is reported as an error or a
    // failed execution, never as a panic.
    let default_profile =
        agentscope_durable_adapter_acp::AcpAgentProfile::new("agent-1", ["acp-agent"])
            .expect("profile");
    match agentscope_durable_adapter_acp::AcpAgentExecutor::new(default_profile) {
        Ok(executor) => match executor.start(&request(json!({ "text": "hi" }))).await {
            Ok(result) => {
                assert!(
                    matches!(
                        result.state,
                        ExecutionState::Failed | ExecutionState::Unknown
                    ),
                    "a missing executable cannot succeed: {:?}",
                    result.state
                );
                assert!(
                    result
                        .error
                        .as_deref()
                        .is_some_and(|error| !error.is_empty()),
                    "a failed execution names its reason"
                );
            }
            Err(error) => {
                assert!(
                    !error.message().is_empty(),
                    "a missing executable is an error, never a panic"
                );
            }
        },
        Err(error) => {
            assert!(
                error.message().contains("stdio"),
                "only a build without stdio may refuse: {error}"
            );
        }
    }
    assert_eq!(profile().id, "agent-1");
}

#[tokio::test]
async fn a_max_tokens_ending_succeeds_with_the_raw_reason() {
    // F2: a truncated answer is still a successful execution; the raw stop reason is preserved.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![
        PromptStep::text("cut"),
        PromptStep::finish_with("max_tokens"),
    ]);
    let result = executor(&peer)
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
    assert_eq!(result.result["stopReason"], "max_tokens");
    assert_eq!(
        result.result["message"],
        json!([{ "type": "text", "text": "cut" }])
    );
    assert!(result.result.get("usage").is_none());
}

#[tokio::test]
async fn usage_is_carried_in_the_result_only_when_the_agent_reports_it() {
    // AC-F8-2/F8-4: usage appears in the tool result exactly when the agent reported it.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![PromptStep::finish_with_usage(
        "end_turn",
        json!({ "inputTokens": 2, "outputTokens": 3 }),
    )]);
    peer.push_prompt(vec![PromptStep::finish()]);
    let executor = executor(&peer);

    let with_usage = executor
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("start");
    assert_eq!(
        with_usage.result["usage"],
        json!({ "inputTokens": 2, "outputTokens": 3 })
    );

    let second = ExecutionRequest::new(
        "exec-2",
        thread(),
        "turn-2",
        ToolCall::new("call-2", "local", "acp", json!({ "text": "again" })).expect("call"),
    )
    .expect("request");
    let without_usage = executor.start(&second).await.expect("start");
    assert_eq!(without_usage.state, ExecutionState::Succeeded);
    assert!(
        without_usage.result.get("usage").is_none(),
        "{}",
        without_usage.result
    );
}

#[tokio::test]
async fn a_prompt_string_is_accepted_as_one_text_block() {
    // AC-F2 on the tool layer: `{ "prompt": "..." }` becomes one text block.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    let result = executor(&peer)
        .start(&request(json!({ "prompt": "hello" })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Succeeded);
    let blocks = peer
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::Prompt { blocks, .. } => Some(blocks),
            _ => None,
        })
        .expect("prompt");
    assert_eq!(blocks, vec![json!({ "type": "text", "text": "hello" })]);
}

#[tokio::test]
async fn an_idempotent_call_is_marked_in_the_prompt_meta() {
    // F10: the prompt meta carries the call's idempotent flag next to the execution identity.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::finish()]);
    peer.push_prompt(vec![PromptStep::finish()]);
    let executor = executor(&peer);

    executor
        .start(&request(json!({ "text": "hi", "idempotent": true })))
        .await
        .expect("first");
    let second = ExecutionRequest::new(
        "exec-2",
        thread(),
        "turn-2",
        ToolCall::new("call-2", "local", "acp", json!({ "text": "hi" })).expect("call"),
    )
    .expect("request");
    executor.start(&second).await.expect("second");

    let flags: Vec<Value> = peer
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Prompt { meta, .. } => Some(meta["durable"]["idempotent"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(flags, vec![json!(true), json!(false)]);
}

#[tokio::test]
async fn a_cancelled_prompt_keeps_the_partial_message_in_the_result() {
    // F10: a prompt the agent cancels settles Cancelled with the partial message, not a failure.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_session_id("ses-1");
    peer.push_prompt(vec![
        PromptStep::text("partial"),
        PromptStep::finish_with("cancelled"),
    ]);
    let result = executor(&peer)
        .start(&request(json!({ "text": "hi" })))
        .await
        .expect("start");
    assert_eq!(result.state, ExecutionState::Cancelled);
    assert_eq!(
        result.result,
        json!({
            "sessionId": "ses-1",
            "stopReason": "cancelled",
            "message": [{ "type": "text", "text": "partial" }]
        })
    );
    assert!(result.error.is_none());
}

#[tokio::test]
async fn two_concurrent_starts_do_not_interfere() {
    // Each start owns its connection, its session and its prompt: two at once on one executor
    // keep their answers apart.
    let peer = Arc::new(ScriptedPeer::new());
    peer.push_prompt(vec![PromptStep::text("first answer"), PromptStep::finish()]);
    peer.push_prompt(vec![
        PromptStep::text("second answer"),
        PromptStep::finish(),
    ]);
    let executor = executor(&peer);

    let first = ExecutionRequest::new(
        "exec-1",
        thread(),
        "turn-1",
        ToolCall::new("call-1", "local", "acp", json!({ "text": "first" })).expect("call"),
    )
    .expect("request");
    let second = ExecutionRequest::new(
        "exec-2",
        thread(),
        "turn-2",
        ToolCall::new("call-2", "local", "acp", json!({ "text": "second" })).expect("call"),
    )
    .expect("request");
    let (first, second) = tokio::join!(executor.start(&first), executor.start(&second));
    let first = first.expect("first");
    let second = second.expect("second");
    assert_eq!(first.state, ExecutionState::Succeeded);
    assert_eq!(second.state, ExecutionState::Succeeded);
    assert_eq!(peer.prompt_count(), 2);

    let mut messages: Vec<String> = [&first, &second]
        .iter()
        .map(|result| {
            result.result["message"][0]["text"]
                .as_str()
                .expect("text")
                .to_string()
        })
        .collect();
    messages.sort();
    assert_eq!(
        messages,
        vec!["first answer".to_string(), "second answer".to_string()]
    );
}
