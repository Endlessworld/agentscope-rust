//! Tests for `TeamsMiddleware`: tail-only injection, per-turn snapshot, mailbox
//! delivery, wakeups and the worker turn-end settlement.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::event::AgentEvent;
use agentscope_core::message::{ContentBlock, Msg, MsgRole, TextBlock};
use agentscope_core::middleware::{AgentInput, Middleware, Next, ReasoningInput};
use agentscope_core::state::AgentState;

use agentscope_harness::agent::middleware::TeamsMiddleware;
use agentscope_harness::agent::team::{
    LocalTeamClient, TeamClient, TeamContext, TeamCreateSpec, TeamMemberSpec, TeamRole,
    TeamTaskStatus, WakeupSink,
};
use agentscope_harness::{Filesystem, LocalFilesystem, MessageBus, WorkspaceMessageBus};

type Slot = Arc<Mutex<Option<ReasoningInput>>>;

fn capture_pair() -> (Slot, Next<ReasoningInput>) {
    let slot: Slot = Arc::new(Mutex::new(None));
    let slot2 = slot.clone();
    let next: Next<ReasoningInput> = Box::new(move |input| {
        *slot2.lock().unwrap() = Some(input);
        let events: Vec<agentscope_core::error::Result<AgentEvent>> = Vec::new();
        futures::stream::iter(events).boxed()
    });
    (slot, next)
}

fn reasoning_input() -> ReasoningInput {
    ReasoningInput::new(
        vec![Msg::builder()
            .role(MsgRole::System)
            .content(vec![ContentBlock::Text(TextBlock::new("base prompt"))])
            .build()],
        Vec::new(),
        agentscope_core::model::GenerateOptions::default(),
    )
}

fn team_with(client: &Arc<LocalTeamClient>) {
    client
        .create_team(TeamCreateSpec {
            id: "t1".into(),
            name: "alpha".into(),
            members: vec![
                TeamMemberSpec::new("lead", TeamRole::Lead),
                TeamMemberSpec::new("dev", TeamRole::Member),
            ],
        })
        .unwrap();
}

fn client() -> Arc<LocalTeamClient> {
    let client = Arc::new(LocalTeamClient::new());
    team_with(&client);
    client
}

fn middleware(client: &Arc<LocalTeamClient>, member: &str, role: TeamRole) -> TeamsMiddleware {
    let concrete = Arc::clone(client);
    let client: Arc<dyn TeamClient> = concrete;
    TeamsMiddleware::from_context(client, &TeamContext::new("t1", member, role), member)
}

fn text_of(msg: &Msg) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn reminder_kind(msg: &Msg) -> Option<&str> {
    msg.metadata
        .get(Msg::METADATA_REMINDER_KIND)
        .and_then(|value| value.as_str())
}

async fn run_reasoning(
    middleware: &TeamsMiddleware,
    ctx: &RuntimeContext,
    slot: Slot,
    next: Next<ReasoningInput>,
) -> ReasoningInput {
    let stream = middleware.on_reasoning(ctx, reasoning_input(), next);
    let _ = stream.collect::<Vec<_>>().await;
    slot.lock().unwrap().take().unwrap()
}

async fn run_agent(middleware: &TeamsMiddleware, ctx: &RuntimeContext) {
    let next: Next<AgentInput> = Box::new(|input: AgentInput| {
        let events: Vec<agentscope_core::error::Result<AgentEvent>> = Vec::new();
        let _ = input;
        futures::stream::iter(events).boxed()
    });
    let stream = middleware.on_agent(ctx, AgentInput::new(vec![]), next);
    let _ = stream.collect::<Vec<_>>().await;
}

fn ctx_with_state(messages: Vec<Msg>) -> RuntimeContext {
    let mut state = AgentState::default();
    *state.context_mut() = messages;
    RuntimeContext {
        session_id: Some("sess-1".into()),
        state: Some(Arc::new(Mutex::new(state))),
        ..Default::default()
    }
}

#[tokio::test]
async fn appends_team_state_as_a_trailing_reminder() {
    let client = client();
    let mw = middleware(&client, "dev", TeamRole::Member);
    let (slot, next) = capture_pair();
    let ctx = ctx_with_state(vec![]);
    let out = run_reasoning(&mw, &ctx, slot, next).await;

    // HARD CONSTRAINT: the already-sent prefix stays byte-identical, so the team
    // section can never be merged into the system prompt.
    assert_eq!(text_of(&out.messages[0]), "base prompt");
    assert_eq!(
        out.messages.len(),
        2,
        "one tail reminder: {:?}",
        out.messages
    );

    let reminder = out.messages.last().unwrap();
    assert_eq!(reminder.role, MsgRole::User);
    assert_eq!(reminder.name(), Some("system"));
    assert_eq!(reminder_kind(reminder), Some("team_state"));
    let text = text_of(reminder);
    assert!(text.contains("<RUNTIME_STATE>"), "{text}");
    assert!(text.contains("teammate `dev` in team `t1`"), "{text}");
    assert!(text.contains("**lead** [LEAD]"), "{text}");
    assert!(text.contains("Allowed operations"), "{text}");
}

#[tokio::test]
async fn guidance_is_sent_once_per_turn_and_reset_by_on_agent() {
    let client = client();
    let mw = middleware(&client, "dev", TeamRole::Member);
    let ctx = ctx_with_state(vec![]);

    let (slot, next) = capture_pair();
    let first = run_reasoning(&mw, &ctx, slot, next).await;
    assert!(text_of(first.messages.last().unwrap()).contains("## Agent Team"));

    // Second reasoning step of the same turn: the stable guidance is not resent.
    let (slot, next) = capture_pair();
    let second = run_reasoning(&mw, &ctx, slot, next).await;
    assert!(!text_of(second.messages.last().unwrap()).contains("## Agent Team"));

    // A new turn flips it back on.
    run_agent(&mw, &ctx).await;
    let (slot, next) = capture_pair();
    let third = run_reasoning(&mw, &ctx, slot, next).await;
    assert!(text_of(third.messages.last().unwrap()).contains("## Agent Team"));
}

#[tokio::test]
async fn mailbox_is_delivered_once_and_still_listable() {
    let client = client();
    let mw = middleware(&client, "dev", TeamRole::Member);
    client
        .send_message("t1", "lead", "dev", "please check the board")
        .unwrap();

    let ctx = ctx_with_state(vec![]);
    let (slot, next) = capture_pair();
    let out = run_reasoning(&mw, &ctx, slot, next).await;

    let reminder = out.messages.last().unwrap();
    assert_eq!(reminder_kind(reminder), Some("team_message"));
    assert_eq!(reminder.role, MsgRole::User);
    let text = text_of(reminder);
    assert!(text.contains("<team-message from=\"lead\""), "{text}");
    assert!(text.contains("please check the board"), "{text}");
    // Synthetic: later rendering/compaction can tell it apart from real history.
    assert_eq!(
        reminder
            .metadata
            .get(Msg::METADATA_SYNTHETIC)
            .and_then(|value| value.as_bool()),
        Some(true)
    );

    // Delivered exactly once: the cursor advanced.
    let (slot, next) = capture_pair();
    let second = run_reasoning(&mw, &ctx, slot, next).await;
    assert!(!text_of(second.messages.last().unwrap()).contains("<team-message"));

    // And nothing was destroyed.
    let history = client.list_messages("t1", 10).unwrap();
    assert!(history
        .iter()
        .any(|m| m.content == "please check the board"));
}

#[tokio::test]
async fn the_board_snapshot_is_read_once_per_turn() {
    let client = client();
    let mw = middleware(&client, "lead", TeamRole::Lead);
    let ctx = ctx_with_state(vec![]);
    client.create_task("t1", "first", "", vec![], None).unwrap();

    // The turn starts: the digest is refreshed.
    run_agent(&mw, &ctx).await;
    let (slot, next) = capture_pair();
    let first = run_reasoning(&mw, &ctx, slot, next).await;
    let first_text = text_of(first.messages.last().unwrap());
    assert!(
        first_text.contains("**Board** (start of this turn)"),
        "{first_text}"
    );

    // A task created mid-turn does not leak into the same turn's digest.
    client
        .create_task("t1", "second", "", vec![], None)
        .unwrap();
    let (slot, next) = capture_pair();
    let second = run_reasoning(&mw, &ctx, slot, next).await;
    let second_text = text_of(second.messages.last().unwrap());
    assert_eq!(
        second_text.matches("- task-").count(),
        1,
        "the snapshot must not be re-read per step: {second_text}"
    );

    // The next turn sees both.
    run_agent(&mw, &ctx).await;
    let (slot, next) = capture_pair();
    let third = run_reasoning(&mw, &ctx, slot, next).await;
    let third_text = text_of(third.messages.last().unwrap());
    assert_eq!(third_text.matches("- task-").count(), 2, "{third_text}");
}

#[tokio::test]
async fn worker_turn_end_fails_the_tasks_it_still_owns() {
    let client = client();
    let mw = middleware(&client, "dev", TeamRole::Member);
    let task = client
        .create_task("t1", "migrate", "", vec![], Some("dev"))
        .unwrap();
    client.claim_task("t1", &task.id, "dev").unwrap();

    let ctx = ctx_with_state(vec![Msg::builder()
        .role(MsgRole::Assistant)
        .text_content("started the migration, hit a blocker")
        .build()]);
    run_agent(&mw, &ctx).await;

    let tasks = client.list_tasks("t1").unwrap();
    let stored = tasks.iter().find(|t| t.id == task.id).unwrap();
    assert_eq!(stored.status, TeamTaskStatus::Failed);
    assert_eq!(
        stored.result.as_deref(),
        Some("started the migration, hit a blocker"),
        "the closing message is recorded as the reason"
    );
}

#[tokio::test]
async fn a_lead_turn_end_leaves_its_tasks_alone() {
    let client = client();
    let mw = middleware(&client, "lead", TeamRole::Lead);
    let task = client
        .create_task("t1", "write the summary", "", vec![], Some("lead"))
        .unwrap();
    client.claim_task("t1", &task.id, "lead").unwrap();

    let ctx = ctx_with_state(vec![]);
    run_agent(&mw, &ctx).await;

    let tasks = client.list_tasks("t1").unwrap();
    assert_eq!(tasks[0].status, TeamTaskStatus::InProgress);
}

#[tokio::test]
async fn wakeups_land_in_the_inbox_and_ignore_other_members() {
    let client = client();
    let mw = middleware(&client, "dev", TeamRole::Member);

    let dir = std::env::temp_dir().join(format!("agentscope_team_wakeup_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus: Arc<dyn MessageBus> = Arc::new(WorkspaceMessageBus::new(fs, "/bus"));
    mw.wire_message_bus(Arc::clone(&bus), "agent-1");
    mw.bind_session("sess-1");

    // Another member's wakeup is not ours.
    assert!(!mw.wake("t1", "qa", Some("hi")));
    assert!(mw.wake("t1", "dev", Some("the lead needs the report")));

    let mut delivered = false;
    for _ in 0..50 {
        if bus.inbox_has_messages("sess-1").await.unwrap() {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(delivered, "the wakeup hint never reached the inbox");

    let entries = bus.inbox_drain("sess-1", 10).await.unwrap();
    assert_eq!(entries.len(), 1);
    let hint = entries[0].payload["hint"].as_str().unwrap_or_default();
    assert!(hint.contains("the lead needs the report"), "{hint}");
    assert_eq!(entries[0].payload["source"], "team_event");
}

#[tokio::test]
async fn without_a_bus_the_notice_is_injected_on_the_next_turn() {
    let client = client();
    let mw = middleware(&client, "dev", TeamRole::Member);

    // No bus/session: the wakeup is buffered rather than lost.
    assert!(!mw.wake("t1", "dev", Some("a teammate finished their task")));

    let ctx = ctx_with_state(vec![]);
    let (slot, next) = capture_pair();
    let out = run_reasoning(&mw, &ctx, slot, next).await;
    let text = text_of(out.messages.last().unwrap());
    assert!(text.contains("a teammate finished their task"), "{text}");

    // Consumed once.
    let (slot, next) = capture_pair();
    let out = run_reasoning(&mw, &ctx, slot, next).await;
    assert!(!text_of(out.messages.last().unwrap()).contains("a teammate finished"));
}

#[test]
fn has_outstanding_team_work_reports_open_tasks() {
    let client = client();
    let mw = middleware(&client, "lead", TeamRole::Lead);
    assert!(!mw.has_outstanding_team_work());
    client.create_task("t1", "x", "", vec![], None).unwrap();
    assert!(mw.has_outstanding_team_work());
}
