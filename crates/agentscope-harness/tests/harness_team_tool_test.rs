//! Tests for `TeamTool`: operation dispatch, identity/role gating from the
//! injected `TeamContext`, naming normalization and error classification.
use std::sync::Arc;

use agentscope_core::message::{JsonMap, ToolResultState};
use agentscope_core::tool::{Tool, ToolExecutionContext};

use agentscope_harness::agent::team::{
    LocalTeamClient, TeamClient, TeamContext, TeamCreateSpec, TeamMemberSpec, TeamRole,
};
use agentscope_harness::tool::TeamTool;

fn client() -> Arc<LocalTeamClient> {
    let client = Arc::new(LocalTeamClient::new());
    client
        .create_team(TeamCreateSpec {
            id: "t1".into(),
            name: "alpha".into(),
            members: vec![
                TeamMemberSpec::new("lead", TeamRole::Lead),
                TeamMemberSpec::new("dev", TeamRole::Member),
                TeamMemberSpec::new("qa", TeamRole::Member),
            ],
        })
        .unwrap();
    client
}

fn tool_for(client: &Arc<LocalTeamClient>, member: &str, role: TeamRole) -> TeamTool {
    let concrete = Arc::clone(client);
    let client: Arc<dyn TeamClient> = concrete;
    TeamTool::new(client, TeamContext::new("t1", member, role))
}

async fn call(tool: &TeamTool, args: JsonMap) -> (String, bool) {
    let block = tool
        .call(args, ToolExecutionContext::default())
        .await
        .expect("tool call infallible");
    let failed = block.state == ToolResultState::Error;
    (block.text_content(), failed)
}

fn args(operation: &str) -> JsonMap {
    let mut map = JsonMap::new();
    map.insert("operation".to_string(), serde_json::json!(operation));
    map
}

/// Extracts the first task id from a board listing.
fn first_task_id(listing: &str) -> String {
    listing
        .lines()
        .find(|line| line.starts_with("- "))
        .expect("a task row")
        .split_whitespace()
        .nth(1)
        .expect("task id")
        .to_string()
}

#[tokio::test]
async fn create_claim_complete_flow() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);

    let mut create = args("create_task");
    create.insert("subject".into(), serde_json::json!("build it"));
    let (out, failed) = call(&dev, create).await;
    assert!(!failed, "{out}");
    assert!(out.contains("TODO"), "{out}");

    let (listing, _) = call(&dev, args("list_tasks")).await;
    let task_id = first_task_id(&listing);

    let mut claim = args("claim_task");
    claim.insert("task_id".into(), serde_json::json!(task_id.clone()));
    let (out, failed) = call(&dev, claim).await;
    assert!(!failed, "{out}");
    assert!(out.contains("dev claimed"), "{out}");

    let mut complete = args("complete_task");
    complete.insert("task_id".into(), serde_json::json!(task_id.clone()));
    complete.insert("result".into(), serde_json::json!("shipped"));
    let (out, failed) = call(&dev, complete).await;
    assert!(!failed, "{out}");
    assert!(out.contains("DONE"), "{out}");

    let (listing, _) = call(&dev, args("list_tasks")).await;
    assert!(listing.contains("[DONE]"), "{listing}");
    assert!(
        listing.contains("shipped"),
        "the result is echoed: {listing}"
    );
}

#[tokio::test]
async fn identity_comes_from_the_context_not_the_arguments() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);

    // A model that claims to be the lead gets a member-scoped tool: the role
    // argument is ignored (it is not even in the schema).
    let mut spawn = args("spawn_member");
    spawn.insert("name".into(), serde_json::json!("helper"));
    spawn.insert("role".into(), serde_json::json!("LEAD"));
    spawn.insert("agent".into(), serde_json::json!("lead"));
    let (out, failed) = call(&dev, spawn).await;
    assert!(failed, "{out}");
    assert!(out.contains("may not perform"), "{out}");

    // The same call from a lead-scoped tool works.
    let lead = tool_for(&client, "lead", TeamRole::Lead);
    let mut spawn = args("spawn_member");
    spawn.insert("name".into(), serde_json::json!("helper"));
    let (out, failed) = call(&lead, spawn).await;
    assert!(!failed, "{out}");
    assert!(out.contains("spawned"), "{out}");
}

#[tokio::test]
async fn shutdown_member_is_gated_like_spawn() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    let lead = tool_for(&client, "lead", TeamRole::Lead);

    let mut shutdown = args("shutdown_member");
    shutdown.insert("name".into(), serde_json::json!("qa"));
    let (out, failed) = call(&dev, shutdown.clone()).await;
    assert!(failed, "a member must not shut down a teammate: {out}");
    assert!(out.contains("may not perform"), "{out}");

    let (out, failed) = call(&lead, shutdown).await;
    assert!(!failed, "{out}");
    assert!(out.contains("shut down"), "{out}");
}

#[tokio::test]
async fn operations_accept_camel_case_and_dashes() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    client
        .create_task("t1", "x", "", vec![], Some("dev"))
        .unwrap();

    for name in ["listTasks", "list-tasks", "LIST_TASKS"] {
        let (out, failed) = call(&dev, args(name)).await;
        assert!(!failed, "{name}: {out}");
        assert!(out.contains("Team task board"), "{name}: {out}");
    }

    let (out, failed) = call(&dev, args("teleport")).await;
    assert!(failed, "{out}");
    assert!(out.contains("not a supported team operation"), "{out}");
}

#[tokio::test]
async fn claimable_unclaim_and_member_listing() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    let task = client.create_task("t1", "x", "", vec![], None).unwrap();

    let (out, failed) = call(&dev, args("list_claimable_tasks")).await;
    assert!(!failed, "{out}");
    assert!(out.contains(&task.id), "{out}");

    let mut claim = args("claim_task");
    claim.insert("task_id".into(), serde_json::json!(task.id.clone()));
    call(&dev, claim).await;

    let mut unclaim = args("unclaim_task");
    unclaim.insert("task_id".into(), serde_json::json!(task.id.clone()));
    let (out, failed) = call(&dev, unclaim).await;
    assert!(!failed, "{out}");
    assert!(out.contains("TODO"), "{out}");

    let (out, failed) = call(&dev, args("list_members")).await;
    assert!(!failed, "{out}");
    assert!(out.contains("lead [LEAD]"), "{out}");
    assert!(out.contains("dev [MEMBER]"), "{out}");
}

#[tokio::test]
async fn list_messages_reads_the_history_after_delivery() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    let lead = tool_for(&client, "lead", TeamRole::Lead);

    let mut send = args("send_message");
    send.insert("to".into(), serde_json::json!("dev"));
    send.insert("content".into(), serde_json::json!("please review"));
    let (out, failed) = call(&lead, send).await;
    assert!(!failed, "{out}");

    let mut list = args("list_messages");
    list.insert("limit".into(), serde_json::json!(10));
    let (out, failed) = call(&dev, list).await;
    assert!(!failed, "{out}");
    assert!(out.contains("please review"), "{out}");
    assert!(out.contains("lead → dev"), "{out}");
}

#[tokio::test]
async fn a_member_cannot_message_itself() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    let mut send = args("send_message");
    send.insert("to".into(), serde_json::json!("dev"));
    send.insert("content".into(), serde_json::json!("hi"));
    let (out, failed) = call(&dev, send).await;
    assert!(failed, "{out}");
    assert!(out.contains("cannot send a message to yourself"), "{out}");
}

#[tokio::test]
async fn plan_review_is_lead_only_on_the_approval_side() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    let lead = tool_for(&client, "lead", TeamRole::Lead);
    let task = client
        .create_task("t1", "migrate", "", vec![], Some("dev"))
        .unwrap();

    let mut submit = args("submit_plan");
    submit.insert("task_id".into(), serde_json::json!(task.id.clone()));
    submit.insert("plan".into(), serde_json::json!("step 1, step 2"));
    let (out, failed) = call(&dev, submit).await;
    assert!(!failed, "{out}");
    assert!(out.contains("waiting for the lead"), "{out}");

    let mut approve = args("approve_plan");
    approve.insert("task_id".into(), serde_json::json!(task.id.clone()));
    let (out, failed) = call(&dev, approve.clone()).await;
    assert!(failed, "a worker must not approve its own plan: {out}");

    let (out, failed) = call(&lead, approve).await;
    assert!(!failed, "{out}");
    assert!(out.contains("approved"), "{out}");
}

#[tokio::test]
async fn complete_team_is_lead_only_and_reports_leftovers() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);
    let lead = tool_for(&client, "lead", TeamRole::Lead);
    let task = client.create_task("t1", "x", "", vec![], None).unwrap();

    let (out, failed) = call(&dev, args("complete_team")).await;
    assert!(failed, "{out}");
    assert!(out.contains("may not perform"), "{out}");

    let (out, failed) = call(&lead, args("complete_team")).await;
    assert!(!failed, "{out}");
    assert!(out.contains("marked completed"), "{out}");
    assert!(
        out.contains(&task.id),
        "leftover tasks are reported back: {out}"
    );
}

#[tokio::test]
async fn failures_carry_a_structured_error_kind() {
    let client = client();
    let dev = tool_for(&client, "dev", TeamRole::Member);

    // Missing task → not_found
    let mut claim = args("claim_task");
    claim.insert("task_id".into(), serde_json::json!("task-404"));
    let block = dev
        .call(claim, ToolExecutionContext::default())
        .await
        .unwrap();
    assert_eq!(block.state, ToolResultState::Error);
    assert_eq!(
        block
            .metadata
            .get("agentscope_error_kind")
            .and_then(|v| v.as_str()),
        Some("not_found")
    );

    // Missing argument → invalid_argument
    let block = dev
        .call(args("complete_task"), ToolExecutionContext::default())
        .await
        .unwrap();
    assert_eq!(block.state, ToolResultState::Error);
    assert_eq!(
        block
            .metadata
            .get("agentscope_error_kind")
            .and_then(|v| v.as_str()),
        Some("invalid_argument")
    );
}

#[tokio::test]
async fn a_context_without_a_team_id_fails_loudly() {
    let client = client();
    let mut context = TeamContext::new("t1", "dev", TeamRole::Member);
    context.team_id = None;
    let tool = TeamTool::new(client, context);
    let (out, failed) = call(&tool, args("list_tasks")).await;
    assert!(failed, "{out}");
    assert!(out.contains("no team id"), "{out}");
}
