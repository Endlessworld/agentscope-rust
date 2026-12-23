//! Pure pieces: configuration, checkpoint codec, recovery matrix, event boundaries, protocol
//! helpers and input parsing. No runtime, no backend, no peer.

use agentscope_durable::ErrorCode;
use agentscope_durable_adapter_acp::checkpoint::{
    interaction_key, Checkpoint, InteractionKind, Phase,
};
use agentscope_durable_adapter_acp::config::{
    AcpAdapterConfig, AcpAgentProfile, FsPolicy, PermissionPolicy, PromptReplay, TerminalPolicy,
    DEFAULT_CANCEL_GRACE, DEFAULT_DEFINITION_VERSION, DEFAULT_HARNESS, DEFAULT_HEARTBEAT_INTERVAL,
    DEFAULT_INITIALIZE_TIMEOUT, DEFAULT_INTERACT_TIMEOUT, DEFAULT_LEASE_TTL, DEFAULT_TOOL_NAME,
    HARNESS_TYPE, MIN_HEARTBEAT_INTERVAL, STATE_VERSION,
};
use agentscope_durable_adapter_acp::events;
use agentscope_durable_adapter_acp::input::{
    accumulate_message, outcome_for_stop_reason, parse_prompt_input, prompt_output, Outcome,
};
use agentscope_durable_adapter_acp::recovery::{decide, RecoveryAction};
use agentscope_durable_adapter_acp::transport::{
    auto_interaction_response, cancel_response, response_from_signal,
};
use serde_json::{json, Value};
use std::time::Duration;

fn profile() -> AcpAgentProfile {
    AcpAgentProfile::new("agent-1", ["acp-agent", "--stdio"]).expect("profile")
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

#[test]
fn the_defaults_are_the_conservative_ones() {
    // AC-F1: pin the conservative defaults as literals so a silent change is caught here.
    let config = AcpAdapterConfig::new(profile()).expect("config");
    assert_eq!(config.definition_version, "acp/1");
    assert_eq!(config.permission, PermissionPolicy::Ask);
    assert_eq!(config.prompt_replay, PromptReplay::Never);
    assert!(!config.resume_from_checkpoint);
    assert_eq!(config.interact_timeout, Duration::from_secs(30 * 60));
    assert_eq!(config.cancel_grace, Duration::from_secs(10));
    assert_eq!(config.heartbeat_interval, Duration::from_secs(10));
    assert_eq!(config.lease_ttl, Duration::from_secs(30));
    assert_eq!(config.initialize_timeout, Duration::from_secs(30));
    assert_eq!(
        config.effective_heartbeat_interval(),
        Duration::from_secs(10)
    );
    assert_eq!(config.fs, FsPolicy::DenyAll);
    assert_eq!(config.terminal, TerminalPolicy::Unsupported);
    assert!(config.mode.is_none());
    assert_eq!(config.client_name, env!("CARGO_PKG_NAME"));
    assert_eq!(config.client_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(config.profile.harness_name(), "acp:agent-1");

    // The exported names are the contract a host binds a session to.
    assert_eq!(HARNESS_TYPE, "acp");
    assert_eq!(STATE_VERSION, "acp-adapter/1");
    assert_eq!(DEFAULT_HARNESS, "acp");
    assert_eq!(DEFAULT_TOOL_NAME, "acp");
    assert_eq!(DEFAULT_DEFINITION_VERSION, "acp/1");
    assert_eq!(MIN_HEARTBEAT_INTERVAL, Duration::from_secs(1));
    assert_eq!(DEFAULT_INTERACT_TIMEOUT, Duration::from_secs(30 * 60));
    assert_eq!(DEFAULT_CANCEL_GRACE, Duration::from_secs(10));
    assert_eq!(DEFAULT_HEARTBEAT_INTERVAL, Duration::from_secs(10));
    assert_eq!(DEFAULT_LEASE_TTL, Duration::from_secs(30));
    assert_eq!(DEFAULT_INITIALIZE_TIMEOUT, Duration::from_secs(30));

    // The builders only move the field they name.
    let tuned = AcpAdapterConfig::new(profile())
        .expect("config")
        .with_initialize_timeout(Duration::from_secs(7))
        .with_lease_ttl(Duration::from_secs(9))
        .with_definition_version("acp/2");
    assert_eq!(tuned.initialize_timeout, Duration::from_secs(7));
    assert_eq!(tuned.lease_ttl, Duration::from_secs(9));
    assert_eq!(tuned.definition_version, "acp/2");
    assert_eq!(tuned.heartbeat_interval, Duration::from_secs(10));
}

#[test]
fn the_heartbeat_is_never_faster_than_the_minimum() {
    assert_eq!(MIN_HEARTBEAT_INTERVAL, Duration::from_secs(1));
    let too_fast = AcpAdapterConfig::new(profile())
        .expect("config")
        .with_heartbeat_interval(Duration::from_millis(5));
    assert_eq!(too_fast.heartbeat_interval, Duration::from_millis(5));
    assert_eq!(
        too_fast.effective_heartbeat_interval(),
        Duration::from_secs(1)
    );
    let slow = AcpAdapterConfig::new(profile())
        .expect("config")
        .with_heartbeat_interval(Duration::from_secs(3));
    assert_eq!(slow.effective_heartbeat_interval(), Duration::from_secs(3));
}

#[test]
fn a_profile_needs_an_id_and_a_command() {
    assert!(AcpAgentProfile::new("  ", ["acp-agent"]).is_err());
    assert!(AcpAgentProfile::new("agent-1", Vec::<String>::new()).is_err());
    assert!(AcpAgentProfile::new("agent-1", [""]).is_err());
    let config = AcpAdapterConfig::new(profile()).expect("config");
    assert_eq!(config.profile.command, vec!["acp-agent", "--stdio"]);
}

#[test]
fn a_terminal_host_keeps_the_default_output_cap() {
    match TerminalPolicy::host() {
        TerminalPolicy::Host { max_output_bytes } => {
            assert_eq!(max_output_bytes, TerminalPolicy::DEFAULT_MAX_OUTPUT_BYTES);
        }
        other => panic!("expected a host policy, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// checkpoint
// ---------------------------------------------------------------------------

#[test]
fn a_missing_or_empty_checkpoint_is_a_fresh_one() {
    for empty in [Value::Null, json!({})] {
        let checkpoint = Checkpoint::from_value(&empty, "agent-1").expect("fresh");
        assert_eq!(checkpoint, Checkpoint::fresh("agent-1"));
        assert_eq!(checkpoint.phase, Phase::New);
        assert_eq!(checkpoint.agent(), Some("agent-1"));
        assert!(checkpoint.session_id.is_none());
    }
}

#[test]
fn a_checkpoint_round_trips_through_json() {
    let mut checkpoint = Checkpoint::fresh("agent-1");
    checkpoint.session_id = Some("ses-1".to_string());
    checkpoint.phase = Phase::Prompting;
    checkpoint.prompt_key = Some("turn-1:3".to_string());
    checkpoint.seq = 7;
    let value = checkpoint.to_value();
    assert_eq!(value["v"], 1);
    assert_eq!(value["sessionId"], "ses-1");
    assert_eq!(value["phase"], "prompting");
    assert_eq!(value["promptKey"], "turn-1:3");
    assert_eq!(value["seq"], 7);
    assert_eq!(
        Checkpoint::from_value(&value, "agent-2").expect("decode"),
        checkpoint
    );
}

#[test]
fn a_checkpoint_from_another_version_is_incompatible() {
    let error = Checkpoint::from_value(&json!({ "v": 99 }), "agent-1").expect_err("version");
    assert_eq!(error.code(), ErrorCode::Incompatible);
    assert!(
        error.message().contains("ACP checkpoint version 99"),
        "{error}"
    );
}

#[test]
fn settling_ready_forgets_the_prompt_and_the_pending_question_but_keeps_the_session() {
    let mut checkpoint = Checkpoint::fresh("agent-1");
    checkpoint.session_id = Some("ses-1".to_string());
    checkpoint.phase = Phase::Interacting;
    checkpoint.prompt_key = Some("turn-1:0".to_string());
    checkpoint.pending = Some(
        agentscope_durable_adapter_acp::checkpoint::PendingInteraction {
            request_id: "req-1".to_string(),
            key: "k".to_string(),
            kind: InteractionKind::Permission,
            tool_call_id: Some("tc-1".to_string()),
            options: Some(json!([])),
            deadline: 10,
        },
    );
    checkpoint.settle_ready();
    assert_eq!(checkpoint.phase, Phase::Ready);
    assert_eq!(checkpoint.session_id.as_deref(), Some("ses-1"));
    assert!(checkpoint.prompt_key.is_none());
    assert!(checkpoint.pending.is_none());
}

#[test]
fn sequence_numbers_only_go_up() {
    let mut checkpoint = Checkpoint::fresh("agent-1");
    assert_eq!(checkpoint.next_seq(), 1);
    assert_eq!(checkpoint.next_seq(), 2);
    assert_eq!(checkpoint.seq, 2);
}

#[test]
fn an_interaction_key_names_the_turn_the_kind_and_the_request() {
    assert_eq!(
        interaction_key("turn-1", InteractionKind::Permission, "tc-1"),
        "acp:interaction:turn-1:permission:tc-1"
    );
    assert_eq!(
        interaction_key("turn-1", InteractionKind::Elicitation, " "),
        "acp:interaction:turn-1:elicitation:request"
    );
    assert_eq!(InteractionKind::Permission.as_str(), "permission");
    assert_eq!(InteractionKind::Elicitation.as_str(), "elicitation");
}

// ---------------------------------------------------------------------------
// recovery matrix
// ---------------------------------------------------------------------------

fn checkpoint_in(phase: Phase, session: Option<&str>) -> Checkpoint {
    let mut checkpoint = Checkpoint::fresh("agent-1");
    checkpoint.session_id = session.map(str::to_string);
    checkpoint.phase = phase;
    checkpoint
}

#[test]
fn a_new_or_ready_checkpoint_starts_or_reattaches() {
    assert_eq!(
        decide(&checkpoint_in(Phase::New, None), PromptReplay::Never, false),
        RecoveryAction::NewSession
    );
    assert_eq!(
        decide(
            &checkpoint_in(Phase::New, Some("ses-1")),
            PromptReplay::Never,
            false
        ),
        RecoveryAction::NewSession,
        "a checkpoint without a session cannot load one"
    );
    assert_eq!(
        decide(
            &checkpoint_in(Phase::Ready, Some("ses-1")),
            PromptReplay::Never,
            false
        ),
        RecoveryAction::LoadSession {
            session_id: "ses-1".to_string()
        }
    );
    assert_eq!(
        decide(
            &checkpoint_in(Phase::Ready, None),
            PromptReplay::Never,
            false
        ),
        RecoveryAction::NewSession
    );
}

#[test]
fn a_prompt_in_flight_is_refused_unless_safe_replay_was_asked_for_and_declared() {
    let mut checkpoint = checkpoint_in(Phase::Prompting, Some("ses-1"));
    checkpoint.prompt_key = Some("turn-1:4".to_string());

    match decide(&checkpoint, PromptReplay::Never, true) {
        RecoveryAction::Refuse { error } => {
            assert!(
                error.contains("ACP prompt outcome unknown after host crash"),
                "{error}"
            );
            assert!(error.contains("promptKey=turn-1:4"), "{error}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(matches!(
        decide(&checkpoint, PromptReplay::Safe, false),
        RecoveryAction::Refuse { .. }
    ));
    assert_eq!(
        decide(&checkpoint, PromptReplay::Safe, true),
        RecoveryAction::LoadSession {
            session_id: "ses-1".to_string()
        }
    );
    let mut without_session = checkpoint.clone();
    without_session.session_id = None;
    assert_eq!(
        decide(&without_session, PromptReplay::Safe, true),
        RecoveryAction::NewSession
    );
}

#[test]
fn an_open_interaction_is_always_refused_with_its_key() {
    let mut checkpoint = checkpoint_in(Phase::Interacting, Some("ses-1"));
    checkpoint.pending = Some(
        agentscope_durable_adapter_acp::checkpoint::PendingInteraction {
            request_id: "req-1".to_string(),
            key: "acp:interaction:turn-1:permission:tc-1".to_string(),
            kind: InteractionKind::Permission,
            tool_call_id: Some("tc-1".to_string()),
            options: None,
            deadline: 10,
        },
    );
    for replay in [PromptReplay::Never, PromptReplay::Safe] {
        match decide(&checkpoint, replay, true) {
            RecoveryAction::Refuse { error } => {
                assert!(
                    error.contains("cannot be answered after the connection was lost"),
                    "{error}"
                );
                assert!(
                    error.contains("acp:interaction:turn-1:permission:tc-1"),
                    "{error}"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// events
// ---------------------------------------------------------------------------

#[test]
fn only_boundary_updates_become_events() {
    assert_eq!(
        events::boundary_type(&json!({ "sessionUpdate": "tool_call" })),
        Some(events::TOOL_CALL)
    );
    assert_eq!(
        events::boundary_type(
            &json!({ "sessionUpdate": "tool_call_update", "status": "in_progress" })
        ),
        None
    );
    for status in ["completed", "failed"] {
        assert_eq!(
            events::boundary_type(
                &json!({ "sessionUpdate": "tool_call_update", "status": status })
            ),
            Some(events::TOOL_CALL_UPDATE)
        );
    }
    for kind in ["plan", "plan_update", "plan_removed"] {
        assert_eq!(
            events::boundary_type(&json!({ "sessionUpdate": kind })),
            Some(events::PLAN)
        );
    }
    for kind in [
        "current_mode_update",
        "available_commands_update",
        "config_option_update",
        "session_info_update",
    ] {
        assert_eq!(
            events::boundary_type(&json!({ "sessionUpdate": kind })),
            Some(events::MODE)
        );
    }
    assert_eq!(
        events::boundary_type(&json!({ "sessionUpdate": "usage_update" })),
        Some(events::USAGE)
    );
    for kind in [
        "agent_message_chunk",
        "user_message_chunk",
        "thought_message_chunk",
        "something_new",
    ] {
        assert_eq!(
            events::boundary_type(&json!({ "sessionUpdate": kind })),
            None
        );
    }
    assert_eq!(events::boundary_type(&json!({})), None);
}

#[test]
fn every_event_type_this_crate_writes_is_namespaced_and_never_reserved() {
    let reserved = ["session.", "thread.", "run.", "step."];
    let all = [
        events::PROMPT_DISPATCH,
        events::PROMPT_COMPLETED,
        events::TOOL_CALL,
        events::TOOL_CALL_UPDATE,
        events::PLAN,
        events::MODE,
        events::SESSION_REPLACED,
        events::PERMISSION_RESOLVED,
        events::INTERACTION_REQUESTED,
        events::INTERACTION_LOST,
        events::INTERACTION_INVALID,
        events::USAGE,
        events::MESSAGE,
        events::RECOVERY_REFUSED,
    ];
    for event_type in all {
        assert!(event_type.starts_with(events::EVENT_PREFIX), "{event_type}");
        assert!(
            !reserved.iter().any(|prefix| event_type.starts_with(prefix)),
            "{event_type}"
        );
    }
}

#[test]
fn an_event_id_is_deterministic_and_bumps_the_checkpoint_sequence() {
    let mut checkpoint = Checkpoint::fresh("agent-1");
    let first = events::input(
        &mut checkpoint,
        "turn-1",
        "dispatch",
        events::PROMPT_DISPATCH,
        json!({}),
    );
    let second = events::input(&mut checkpoint, "turn-1", "usage", events::USAGE, json!({}));
    assert_eq!(first.event_id, "acp:turn-1:1:dispatch");
    assert_eq!(second.event_id, "acp:turn-1:2:usage");
    assert_eq!(first.event_type, "acp/prompt.dispatch");
    assert_eq!(checkpoint.seq, 2);
}

// ---------------------------------------------------------------------------
// input and output
// ---------------------------------------------------------------------------

#[test]
fn input_takes_text_or_prompt_blocks_and_says_whether_it_is_idempotent() {
    let parsed = parse_prompt_input(&json!({ "text": "hi" })).expect("text");
    assert_eq!(parsed.blocks, vec![json!({ "type": "text", "text": "hi" })]);
    assert!(!parsed.idempotent);

    let parsed = parse_prompt_input(&json!({ "text": "hi", "idempotent": true })).expect("text");
    assert!(parsed.idempotent);

    let blocks = vec![json!({ "type": "image", "data": "AA", "mimeType": "image/png" })];
    let parsed = parse_prompt_input(&json!({ "prompt": blocks })).expect("blocks");
    assert_eq!(parsed.blocks, blocks);
}

#[test]
fn a_prompt_string_is_one_text_block() {
    // AC-F2: `prompt` as a string is shorthand for one text block; the array form stays verbatim.
    let parsed = parse_prompt_input(&json!({ "prompt": "hi" })).expect("prompt string");
    assert_eq!(parsed.blocks, vec![json!({ "type": "text", "text": "hi" })]);
    assert!(!parsed.idempotent);

    let parsed = parse_prompt_input(&json!({ "prompt": "hi", "idempotent": true }))
        .expect("prompt string with flag");
    assert!(parsed.idempotent);
    assert_eq!(parsed.blocks, vec![json!({ "type": "text", "text": "hi" })]);

    for (bad, expected) in [
        (json!({ "prompt": "  " }), "`prompt` must not be empty"),
        (json!({ "text": "   " }), "`text` must not be empty"),
        (
            json!({ "text": "hi", "idempotent": "yes" }),
            "`idempotent` must be a boolean",
        ),
        (
            json!({ "prompt": "hi", "idempotent": 1 }),
            "`idempotent` must be a boolean",
        ),
        (
            json!({ "prompt": 3 }),
            "`prompt` must be a string or an array of content blocks",
        ),
        (
            json!({ "prompt": ["hi"] }),
            "ACP content block must be an object with a non-empty `type`",
        ),
    ] {
        let error = parse_prompt_input(&bad).expect_err("invalid");
        assert_eq!(error.code(), ErrorCode::Invalid, "{bad}");
        assert!(
            error.message().contains(expected),
            "{bad}: expected `{expected}` in {error}"
        );
    }
}

#[test]
fn malformed_input_is_invalid() {
    for bad in [
        json!(null),
        json!([]),
        json!({}),
        json!({ "text": 3 }),
        json!({ "text": "" }),
        json!({ "prompt": [] }),
        json!({ "prompt": [{ "text": "no type" }] }),
        json!({ "prompt": [{ "type": " " }] }),
    ] {
        let error = parse_prompt_input(&bad).expect_err("invalid");
        assert_eq!(error.code(), ErrorCode::Invalid, "{bad}");
    }
}

#[test]
fn stop_reasons_map_refusal_failed_cancelled_cancelled_and_everything_else_succeeded() {
    assert_eq!(outcome_for_stop_reason("cancelled"), Outcome::Cancelled);
    assert_eq!(outcome_for_stop_reason("refusal"), Outcome::Failed);
    assert_eq!(outcome_for_stop_reason("end_turn"), Outcome::Succeeded);
    assert_eq!(outcome_for_stop_reason("max_tokens"), Outcome::Succeeded);
    assert_eq!(outcome_for_stop_reason("something_new"), Outcome::Succeeded);
}

#[test]
fn consecutive_text_chunks_merge_and_other_blocks_stay_whole() {
    let mut message = Vec::new();
    accumulate_message(
        &mut message,
        &json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hel" } }),
    );
    accumulate_message(
        &mut message,
        &json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "lo" } }),
    );
    accumulate_message(
        &mut message,
        &json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "image", "data": "AA" } }),
    );
    accumulate_message(
        &mut message,
        &json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "after" } }),
    );
    accumulate_message(&mut message, &json!({ "sessionUpdate": "tool_call" }));
    assert_eq!(
        Value::Array(message),
        json!([
            { "type": "text", "text": "Hello" },
            { "type": "image", "data": "AA" },
            { "type": "text", "text": "after" }
        ])
    );
}

#[test]
fn the_output_carries_the_session_the_stop_reason_the_message_and_usage_when_present() {
    let message = vec![json!({ "type": "text", "text": "hi" })];
    let usage = json!({ "inputTokens": 1 });
    let output = prompt_output("ses-1", "end_turn", &message, Some(&usage));
    assert_eq!(
        output,
        json!({
            "sessionId": "ses-1",
            "stopReason": "end_turn",
            "message": message,
            "usage": usage
        })
    );
    let output = prompt_output("ses-1", "end_turn", &[], None);
    assert!(output.get("usage").is_none());
}

// ---------------------------------------------------------------------------
// protocol helpers
// ---------------------------------------------------------------------------

#[test]
fn automatic_policies_pick_the_matching_option_or_cancel() {
    let options = vec![
        json!({ "optionId": "a", "kind": "allow_once" }),
        json!({ "optionId": "b", "kind": "allow_always" }),
        json!({ "optionId": "c", "kind": "reject_once" }),
    ];
    assert_eq!(
        auto_interaction_response(PermissionPolicy::Ask, InteractionKind::Permission, &options),
        None
    );
    assert_eq!(
        auto_interaction_response(
            PermissionPolicy::AutoAllow,
            InteractionKind::Permission,
            &options
        ),
        Some(json!({ "outcome": { "outcome": "selected", "optionId": "a" } }))
    );
    assert_eq!(
        auto_interaction_response(
            PermissionPolicy::AutoDeny,
            InteractionKind::Permission,
            &options
        ),
        Some(json!({ "outcome": { "outcome": "selected", "optionId": "c" } }))
    );
    let only_always = vec![json!({ "option_id": "b", "kind": "allow_always" })];
    assert_eq!(
        auto_interaction_response(
            PermissionPolicy::AutoAllow,
            InteractionKind::Permission,
            &only_always
        ),
        Some(json!({ "outcome": { "outcome": "selected", "optionId": "b" } }))
    );
    let unrelated = vec![json!({ "optionId": "x", "kind": "something_else" })];
    assert_eq!(
        auto_interaction_response(
            PermissionPolicy::AutoAllow,
            InteractionKind::Permission,
            &unrelated
        ),
        Some(json!({ "outcome": { "outcome": "cancelled" } }))
    );
    assert_eq!(
        auto_interaction_response(
            PermissionPolicy::AutoAllow,
            InteractionKind::Elicitation,
            &[]
        ),
        Some(json!({ "action": "decline" }))
    );
    assert_eq!(
        auto_interaction_response(
            PermissionPolicy::AutoDeny,
            InteractionKind::Elicitation,
            &[]
        ),
        Some(json!({ "action": "cancel" }))
    );
    assert_eq!(
        auto_interaction_response(PermissionPolicy::Ask, InteractionKind::Elicitation, &[]),
        None
    );
}

#[test]
fn the_cancel_response_denies_permission_and_cancels_elicitation() {
    assert_eq!(
        cancel_response(InteractionKind::Permission),
        json!({ "outcome": { "outcome": "cancelled" } })
    );
    assert_eq!(
        cancel_response(InteractionKind::Elicitation),
        json!({ "action": "cancel" })
    );
}

#[test]
fn a_signal_value_turns_into_the_permission_response_the_agent_expects() {
    assert_eq!(
        response_from_signal(
            InteractionKind::Permission,
            &json!({ "outcome": "selected", "optionId": "allow-1" })
        )
        .expect("selected"),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
    );
    assert_eq!(
        response_from_signal(
            InteractionKind::Permission,
            &json!({ "outcome": "selected", "option_id": "allow-1" })
        )
        .expect("selected"),
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-1" } })
    );
    assert_eq!(
        response_from_signal(
            InteractionKind::Permission,
            &json!({ "outcome": "cancelled" })
        )
        .expect("cancelled"),
        json!({ "outcome": { "outcome": "cancelled" } })
    );
    for bad in [
        json!("selected"),
        json!({}),
        json!({ "outcome": "maybe" }),
        json!({ "outcome": "selected" }),
        json!({ "outcome": "selected", "optionId": "  " }),
    ] {
        let error = response_from_signal(InteractionKind::Permission, &bad).expect_err("invalid");
        assert_eq!(error.code(), ErrorCode::Invalid, "{bad}");
    }
}

#[test]
fn a_signal_value_turns_into_the_elicitation_response_the_agent_expects() {
    assert_eq!(
        response_from_signal(
            InteractionKind::Elicitation,
            &json!({ "action": "accept", "content": { "answer": "42" } })
        )
        .expect("accept"),
        json!({ "action": "accept", "content": { "answer": "42" } })
    );
    assert_eq!(
        response_from_signal(InteractionKind::Elicitation, &json!({ "action": "accept" }))
            .expect("accept"),
        json!({ "action": "accept", "content": {} })
    );
    assert_eq!(
        response_from_signal(
            InteractionKind::Elicitation,
            &json!({ "action": "decline" })
        )
        .expect("decline"),
        json!({ "action": "decline" })
    );
    assert_eq!(
        response_from_signal(InteractionKind::Elicitation, &json!({ "action": "cancel" }))
            .expect("cancel"),
        json!({ "action": "cancel" })
    );
    for bad in [
        json!("accept"),
        json!({}),
        json!({ "action": "maybe" }),
        json!({ "action": "accept", "content": "not an object" }),
    ] {
        let error = response_from_signal(InteractionKind::Elicitation, &bad).expect_err("invalid");
        assert_eq!(error.code(), ErrorCode::Invalid, "{bad}");
    }
}
