//! Tests for the `agent/team` module: LocalTeamClient task board, mailbox
//! cursors, wakeups, CAS conflicts, plans and role clipping.
use std::sync::Arc;
use std::time::Duration;

use agentscope_harness::agent::team::{
    notify_wakeup, register_wakeup_sink, LocalTeamClient, PlanState, TeamClient, TeamCreateSpec,
    TeamError, TeamMemberSpec, TeamRole, TeamTaskStatus, WakeupSink,
};

fn team() -> (LocalTeamClient, &'static str) {
    let client = LocalTeamClient::new();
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
        .expect("team created");
    (client, "t1")
}

fn gated_team() -> (LocalTeamClient, &'static str) {
    let client = LocalTeamClient::new().with_plan_approval_gate(true);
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
        .expect("team created");
    (client, "t1")
}

#[test]
fn create_task_and_claim_flow() {
    let (c, t) = team();
    let task = c
        .create_task(t, "implement x", "details", vec![], None)
        .unwrap();
    assert_eq!(task.status, TeamTaskStatus::Todo);
    assert!(task.assignee.is_none());
    assert_eq!(task.version, 1);

    let claimed = c.claim_task(t, &task.id, "dev").unwrap();
    assert_eq!(claimed.status, TeamTaskStatus::InProgress);
    assert_eq!(claimed.assignee.as_deref(), Some("dev"));
    assert_eq!(claimed.version, 2);

    // Claiming your own in-progress task is idempotent, not a conflict.
    let again = c.claim_task(t, &task.id, "dev").unwrap();
    assert_eq!(again.version, 2);

    let done = c.complete_task(t, &task.id, "dev", "shipped").unwrap();
    assert_eq!(done.status, TeamTaskStatus::Done);
    assert_eq!(done.result.as_deref(), Some("shipped"));

    // Settled tasks cannot be claimed again, and the owner is kept.
    assert!(matches!(
        c.claim_task(t, &task.id, "qa").unwrap_err(),
        TeamError::TaskTerminal(_)
    ));
}

#[test]
fn claim_respects_blocked_by_dependencies() {
    let (c, t) = team();
    let dep = c.create_task(t, "first", "", vec![], None).unwrap();
    let child = c
        .create_task(t, "second", "", vec![dep.id.clone()], None)
        .unwrap();

    let err = c.claim_task(t, &child.id, "dev").unwrap_err();
    match err {
        TeamError::Blocked(id, deps) => {
            assert_eq!(id, child.id);
            assert_eq!(deps, vec![dep.id.clone()]);
        }
        other => panic!("expected Blocked, got {other:?}"),
    }

    // The blocked task is not claimable either.
    let claimable = c.list_claimable_tasks(t, "dev").unwrap();
    assert!(!claimable.iter().any(|x| x.id == child.id));

    // Complete the dependency → claim succeeds.
    let _ = c.claim_task(t, &dep.id, "dev").unwrap();
    c.complete_task(t, &dep.id, "dev", "ok").unwrap();
    let claimed = c.claim_task(t, &child.id, "qa").unwrap();
    assert_eq!(claimed.status, TeamTaskStatus::InProgress);
    assert_eq!(claimed.assignee.as_deref(), Some("qa"));
}

#[test]
fn claim_refuses_a_task_owned_by_somebody_else() {
    let (c, t) = team();
    let task = c.create_task(t, "x", "", vec![], Some("dev")).unwrap();
    let err = c.claim_task(t, &task.id, "qa").unwrap_err();
    assert!(matches!(err, TeamError::TaskOwnedBy(_)), "{err:?}");
}

#[test]
fn list_claimable_tasks_includes_open_and_own_but_not_terminal() {
    let (c, t) = team();
    let open = c.create_task(t, "open", "", vec![], None).unwrap();
    let mine = c.create_task(t, "mine", "", vec![], Some("dev")).unwrap();
    let theirs = c.create_task(t, "theirs", "", vec![], Some("qa")).unwrap();
    let done = c.create_task(t, "done", "", vec![], None).unwrap();
    c.claim_task(t, &done.id, "dev").unwrap();
    c.complete_task(t, &done.id, "dev", "ok").unwrap();

    let ids: Vec<String> = c
        .list_claimable_tasks(t, "dev")
        .unwrap()
        .into_iter()
        .map(|task| task.id)
        .collect();
    assert!(ids.contains(&open.id));
    assert!(ids.contains(&mine.id));
    assert!(!ids.contains(&theirs.id));
    assert!(!ids.contains(&done.id));
}

#[test]
fn unclaim_returns_a_task_to_the_open_board() {
    let (c, t) = team();
    let task = c.create_task(t, "x", "", vec![], None).unwrap();
    c.claim_task(t, &task.id, "dev").unwrap();
    let released = c.unclaim_task(t, &task.id, None).unwrap();
    assert_eq!(released.status, TeamTaskStatus::Todo);
    assert!(released.assignee.is_none());

    // Releasing a task that is not in progress is refused.
    assert!(matches!(
        c.unclaim_task(t, &task.id, None).unwrap_err(),
        TeamError::TaskNotInProgress(_)
    ));
}

#[test]
fn assign_task_cas_conflict_and_unknown_member() {
    let (c, t) = team();
    let task = c.create_task(t, "x", "", vec![], None).unwrap();

    let err = c.assign_task(t, &task.id, "ghost", None).unwrap_err();
    assert!(matches!(err, TeamError::MemberNotFound(_)));

    let err = c.assign_task(t, &task.id, "dev", Some(99)).unwrap_err();
    assert!(matches!(err, TeamError::Conflict { .. }), "{err:?}");

    let assigned = c
        .assign_task(t, &task.id, "dev", Some(task.version))
        .unwrap();
    assert_eq!(assigned.assignee.as_deref(), Some("dev"));
}

#[test]
fn mailbox_delivers_each_message_once_without_destroying_it() {
    let (c, t) = team();
    c.send_message(t, "lead", "dev", "please review").unwrap();

    // Broadcast skips sender; lead is the sender here.
    let sent = c.broadcast_message(t, "lead", "standup in 5").unwrap();
    assert_eq!(sent.len(), 2, "dev + qa, not lead");

    let dev_mail = c.drain_mailbox(t, "dev");
    assert_eq!(dev_mail.len(), 2, "direct + broadcast: {dev_mail:?}");

    // The cursor advanced: a second drain sees nothing new.
    assert!(c.drain_mailbox(t, "dev").is_empty());

    // But nothing was destroyed — list_messages still reads the history.
    let history = c.list_messages(t, 10).unwrap();
    assert!(history.iter().any(|m| m.content == "please review"));
    assert!(history.iter().any(|m| m.content == "standup in 5"));

    // qa got only the broadcast.
    assert_eq!(c.drain_mailbox(t, "qa").len(), 1);

    // A new message is delivered even though the cursor is past the old ones.
    c.send_message(t, "lead", "dev", "second").unwrap();
    let next_batch = c.drain_mailbox(t, "dev");
    assert_eq!(next_batch.len(), 1);
    assert_eq!(next_batch[0].content, "second");
}

#[test]
fn message_order_is_numeric_not_lexicographic() {
    let (c, t) = team();
    for index in 0..12 {
        c.send_message(t, "lead", "dev", &format!("m{index}"))
            .unwrap();
    }
    let history = c.list_messages(t, 12).unwrap();
    // Seq is monotonic; a string sort on the id would put `msg-10` before `msg-9`.
    let seqs: Vec<u64> = history.iter().map(|m| m.seq).collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    assert_eq!(seqs, sorted);
    assert_eq!(history.last().unwrap().content, "m11");
}

#[test]
fn a_message_to_yourself_is_refused() {
    let (c, t) = team();
    let err = c.send_message(t, "dev", "dev", "hi").unwrap_err();
    assert!(matches!(err, TeamError::SelfMessage), "{err:?}");
}

#[tokio::test]
async fn wakeup_delivery_on_message() {
    let (c, t) = team();
    let wakeups = c.subscribe_wakeups(t, "dev");

    c.send_message(t, "lead", "dev", "ping").unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(1), wakeups.recv())
        .await
        .expect("wakeup within timeout")
        .expect("message");
    assert_eq!(msg.content, "ping");
}

#[test]
fn member_lifecycle_and_role_contexts() {
    let (c, t) = team();

    let lead_ctx = agentscope_harness::agent::team::TeamContext::for_role(t, TeamRole::Lead);
    assert!(lead_ctx.allows("spawn_member") && lead_ctx.allows("claim_task"));
    assert!(lead_ctx.allows("complete_team") && lead_ctx.allows("approve_plan"));

    let member_ctx = agentscope_harness::agent::team::TeamContext::for_role(t, TeamRole::Member);
    assert!(!member_ctx.allows("spawn_member"));
    assert!(!member_ctx.allows("complete_team"));
    assert!(member_ctx.allows("claim_task"));

    // An empty configured set must never mean "allow everything".
    let mut blank = agentscope_harness::agent::team::TeamContext::default();
    blank.team_id = Some(t.to_string());
    blank.role = Some(TeamRole::Member);
    assert!(
        !blank.allows("spawn_member"),
        "empty ops must not grant lead powers"
    );
    assert!(blank.allows("claim_task"));

    c.spawn_member(t, TeamMemberSpec::new("helper", TeamRole::Member))
        .unwrap();
    let info = c.team_info(t).unwrap();
    assert!(info.members.iter().any(|m| m.name == "helper"));

    // Spawning the same name twice is refused instead of silently replacing.
    assert!(matches!(
        c.spawn_member(t, TeamMemberSpec::new("helper", TeamRole::Member))
            .unwrap_err(),
        TeamError::TeamExists(_)
    ));

    c.shutdown_member(t, "helper").unwrap();
    let info = c.team_info(t).unwrap();
    let helper = info.members.iter().find(|m| m.name == "helper").unwrap();
    assert!(!helper.active);

    let err = c.shutdown_member(t, "ghost").unwrap_err();
    assert!(matches!(err, TeamError::MemberNotFound(_)));
}

#[test]
fn plan_review_flow() {
    let (c, t) = team();
    let task = c
        .create_task(t, "migrate", "", vec![], Some("dev"))
        .unwrap();

    // Approving before anything was submitted is refused.
    assert!(matches!(
        c.approve_plan(t, &task.id, "lead").unwrap_err(),
        TeamError::PlanNotSubmitted(_)
    ));

    let submitted = c.submit_plan(t, &task.id, "dev", "step 1, step 2").unwrap();
    let plan = submitted.plan.as_ref().expect("plan stored");
    assert_eq!(plan.state, PlanState::Submitted);

    let approved = c.approve_plan(t, &task.id, "lead").unwrap();
    assert_eq!(approved.plan.unwrap().state, PlanState::Approved);

    // A decided plan cannot be decided twice.
    assert!(matches!(
        c.reject_plan(t, &task.id, "lead", "nope").unwrap_err(),
        TeamError::InvalidArgument(_)
    ));
}

#[test]
fn only_a_lead_can_decide_a_plan() {
    let (c, t) = team();
    let task = c
        .create_task(t, "migrate", "", vec![], Some("dev"))
        .unwrap();
    c.submit_plan(t, &task.id, "dev", "plan").unwrap();

    let err = c.approve_plan(t, &task.id, "dev").unwrap_err();
    assert!(matches!(err, TeamError::Forbidden { .. }), "{err:?}");

    let approved = c.approve_plan(t, &task.id, "lead").unwrap();
    assert_eq!(approved.plan.unwrap().state, PlanState::Approved);
}

#[test]
fn plan_approval_gate_is_opt_in() {
    // Default: no plan is required (Java-compatible advisory workflow).
    let (c, t) = team();
    let task = c.create_task(t, "x", "", vec![], Some("dev")).unwrap();
    c.claim_task(t, &task.id, "dev").unwrap();
    assert_eq!(
        c.complete_task(t, &task.id, "dev", "done").unwrap().status,
        TeamTaskStatus::Done
    );

    // Opt-in: completion requires an Approved plan.
    let (g, gt) = gated_team();
    let task = g.create_task(gt, "y", "", vec![], Some("dev")).unwrap();
    g.claim_task(gt, &task.id, "dev").unwrap();
    let err = g.complete_task(gt, &task.id, "dev", "done").unwrap_err();
    assert!(matches!(err, TeamError::PlanNotApproved(_)), "{err:?}");

    g.submit_plan(gt, &task.id, "dev", "plan").unwrap();
    g.approve_plan(gt, &task.id, "lead").unwrap();
    assert_eq!(
        g.complete_task(gt, &task.id, "dev", "done").unwrap().status,
        TeamTaskStatus::Done
    );
}

#[test]
fn plan_rejection_records_the_reason() {
    let (c, t) = team();
    let task = c
        .create_task(t, "migrate", "", vec![], Some("dev"))
        .unwrap();
    c.submit_plan(t, &task.id, "dev", "risky plan").unwrap();
    let rejected = c.reject_plan(t, &task.id, "lead", "too risky").unwrap();
    let plan = rejected.plan.unwrap();
    assert_eq!(plan.state, PlanState::Rejected);
    assert_eq!(plan.rejection_reason.as_deref(), Some("too risky"));
    assert_eq!(plan.decided_by.as_deref(), Some("lead"));
}

#[test]
fn submit_plan_requires_ownership_and_a_body() {
    let (c, t) = team();
    let task = c
        .create_task(t, "migrate", "", vec![], Some("dev"))
        .unwrap();
    assert!(matches!(
        c.submit_plan(t, &task.id, "qa", "plan").unwrap_err(),
        TeamError::TaskOwnedBy(_)
    ));
    assert!(matches!(
        c.submit_plan(t, &task.id, "dev", "  ").unwrap_err(),
        TeamError::InvalidArgument(_)
    ));
}

#[test]
fn complete_team_marks_the_team_completed() {
    let (c, t) = team();
    assert!(!c.team_info(t).unwrap().completed);
    assert!(
        c.has_outstanding_work(t) == false,
        "empty board has no work"
    );
    let task = c.create_task(t, "x", "", vec![], None).unwrap();
    assert!(c.has_outstanding_work(t));

    let info = c.complete_team(t).unwrap();
    assert!(info.completed);
    assert!(c.team_info(t).unwrap().completed);

    // Reporting is the tool's job: the client leaves unfinished tasks alone.
    assert_eq!(c.list_tasks(t).unwrap().len(), 1);
    assert_eq!(c.list_tasks(t).unwrap()[0].id, task.id);
}

#[test]
fn unknown_team_surfaces_not_found() {
    let (c, _t) = team();
    let err = c.create_task("nope", "x", "", vec![], None).unwrap_err();
    assert!(matches!(err, TeamError::TeamNotFound(_)));
}

#[test]
fn creating_a_team_twice_with_the_same_id_is_refused() {
    let (c, _t) = team();
    let task = c.create_task("t1", "keep me", "", vec![], None).unwrap();

    let err = c
        .create_team(TeamCreateSpec {
            id: "t1".into(),
            name: "beta".into(),
            members: vec![TeamMemberSpec::new("other", TeamRole::Lead)],
        })
        .unwrap_err();
    assert!(matches!(err, TeamError::TeamExists(_)));

    let info = c.team_info("t1").unwrap();
    assert_eq!(info.name, "alpha");
    assert!(info.members.iter().any(|m| m.name == "dev"));
    assert!(c.list_tasks("t1").unwrap().iter().any(|t| t.id == task.id));
}

#[tokio::test]
async fn every_subscriber_of_a_member_receives_wakeups() {
    let (c, t) = team();
    let first = c.subscribe_wakeups(t, "dev");
    let second = c.subscribe_wakeups(t, "dev");

    c.send_message(t, "lead", "dev", "ping").unwrap();
    for wakeups in [&first, &second] {
        let msg = tokio::time::timeout(Duration::from_secs(1), wakeups.recv())
            .await
            .expect("wakeup within timeout")
            .expect("the second subscriber must not be starved by the first");
        assert_eq!(msg.content, "ping");
    }
}

#[test]
fn every_registered_sink_is_kept_and_deduped() {
    let first = Arc::new(RecordingSink {
        seen: std::sync::Mutex::new(Vec::new()),
        member: "multi-a".into(),
    });
    let second = Arc::new(RecordingSink {
        seen: std::sync::Mutex::new(Vec::new()),
        member: "multi-b".into(),
    });
    let first_sink: Arc<dyn WakeupSink> = first.clone();
    let second_sink: Arc<dyn WakeupSink> = second.clone();
    register_wakeup_sink(Arc::downgrade(&first_sink));
    register_wakeup_sink(Arc::downgrade(&second_sink));
    // Re-registering the same sink must replace it, not duplicate its notifications
    // and not evict the other one.
    register_wakeup_sink(Arc::downgrade(&first_sink));

    assert!(notify_wakeup("t-multi", "multi-a", Some("for a")));
    assert!(notify_wakeup("t-multi", "multi-b", Some("for b")));
    assert_eq!(first.seen.lock().unwrap().len(), 1);
    assert_eq!(second.seen.lock().unwrap().len(), 1);
}

/// Sink that records the wakeups it accepted, so a test can assert the
/// `TeamClient` notified the right teammate with the right text.
struct RecordingSink {
    seen: std::sync::Mutex<Vec<(String, String, String)>>,
    member: String,
}

impl WakeupSink for RecordingSink {
    fn wake(&self, team_id: &str, member: &str, notice: Option<&str>) -> bool {
        if member != self.member {
            return false;
        }
        self.seen.lock().unwrap().push((
            team_id.to_string(),
            member.to_string(),
            notice.unwrap_or("").to_string(),
        ));
        true
    }
}

#[test]
fn settling_a_task_notifies_the_lead_through_the_wakeup_sink() {
    let (c, t) = team();
    let lead_sink = Arc::new(RecordingSink {
        seen: std::sync::Mutex::new(Vec::new()),
        member: "lead".into(),
    });
    let sink: Arc<dyn WakeupSink> = lead_sink.clone();
    register_wakeup_sink(Arc::downgrade(&sink));

    let task = c.create_task(t, "write docs", "", vec![], None).unwrap();
    c.claim_task(t, &task.id, "dev").unwrap();
    c.complete_task(t, &task.id, "dev", "docs are up").unwrap();

    let seen = lead_sink.seen.lock().unwrap();
    assert!(
        seen.iter().any(|(team, member, notice)| {
            team == t && member == "lead" && notice.contains("docs are up")
        }),
        "lead was not notified: {seen:?}"
    );

    // A member with no sink is simply not woken: the call reports failure.
    drop(seen);
    assert!(!notify_wakeup(t, "nobody", None));
}
