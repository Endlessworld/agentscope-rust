//! `TeamsMiddleware` — binds one agent to one team.
//!
//! Three jobs, all of them on the **tail** of the request:
//!
//! 1. **Stable guidance** (identity, objective, rules) plus the volatile state
//!    (roster, the lead's board digest, buffered wakeup notices) as one
//!    `<RUNTIME_STATE>` reminder, injected on the first reasoning step of a turn.
//! 2. **Unread mailbox** as one `team_message` reminder, delivered through the
//!    team client's cursor so a message reaches the model exactly once without
//!    being destroyed.
//! 3. **Turn lifecycle**: the lead refreshes the board digest when its turn
//!    starts; a worker settles (fails) the tasks it still owns when its turn
//!    ends, because a worker's turn *is* its whole execution — nobody will come
//!    back for an unfinished task.
//!
//! Everything is appended with [`append_state_reminder`]; `messages[0]` and the
//! rest of the sent prefix are never rewritten, so the provider prompt cache
//! stays intact. Java prepends the guidance into the system message and rebuilds
//! it on every step; that is the one Java behaviour this port does not copy.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result as CoreResult;
use agentscope_core::event::AgentEvent;
use agentscope_core::message::{ContentBlock, Msg, MsgRole};
use agentscope_core::middleware::{
    append_state_reminder, AgentInput, EventStream, ExtensionPoint, Middleware, Next,
    ReasoningInput,
};
use agentscope_core::state::AgentState;
use futures::StreamExt;

use crate::agent::bus::MessageBus;
use crate::agent::team::{
    register_wakeup_sink, RecoveryContext, TeamClient, TeamContext, TeamMemberInfo, TeamRole,
    TeamTask, WakeupSink,
};

/// Longest closing message recorded as a failure reason (Java parity).
const MAX_CLOSING_REASON: usize = 4000;
/// Longest per-task result echoed in the lead's board digest.
const MAX_DIGEST_RESULT: usize = 600;

/// A snapshot refreshed once per turn instead of once per reasoning step.
struct Snapshot {
    fresh: bool,
    members: Vec<TeamMemberInfo>,
    digest: String,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            fresh: false,
            members: Vec::new(),
            digest: String::new(),
        }
    }
}

/// Fail-the-leftovers hook shared by the middleware and the turn-end stream.
///
/// The stream handed back by `on_agent` must be `'static`, so it cannot borrow
/// the middleware; it holds this handle instead.
struct SettleTasks {
    client: Arc<dyn TeamClient>,
    team_id: String,
    member: String,
    role: TeamRole,
}

impl SettleTasks {
    fn run(&self, state: Option<Arc<Mutex<AgentState>>>) {
        if self.role == TeamRole::Lead || self.member.is_empty() {
            return;
        }
        let closing = last_assistant_text(state);
        let reason = if closing.is_empty() {
            "Ended its turn without reporting a result.".to_string()
        } else {
            closing
        };
        let tasks = match self.client.list_tasks(&self.team_id) {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::debug!(%error, "team turn-end settlement skipped: board unavailable");
                return;
            }
        };
        for task in tasks
            .iter()
            .filter(|t| t.assignee.as_deref() == Some(self.member.as_str()) && !t.is_terminal())
        {
            if let Err(error) =
                self.client
                    .fail_task(&self.team_id, &task.id, &self.member, &reason)
            {
                tracing::debug!(task = %task.id, %error, "team turn-end settlement failed");
            }
        }
    }
}

/// Middleware binding one agent to one team.
pub struct TeamsMiddleware {
    client: Arc<dyn TeamClient>,
    /// The full context as configured; the identity carrier for the guidance.
    context: TeamContext,
    /// Scoped board key (`namespace/team_id`).
    team_id: String,
    member: String,
    role: TeamRole,
    agent_id: Mutex<String>,
    bus: Mutex<Option<Arc<dyn MessageBus>>>,
    session: Mutex<Option<String>>,
    notices: Mutex<Vec<String>>,
    snapshot: Mutex<Snapshot>,
    /// The guidance is long and never changes for a configuration, so it is
    /// injected once per turn rather than on every reasoning step.
    guidance_sent: AtomicBool,
    settle: Arc<SettleTasks>,
}

impl TeamsMiddleware {
    pub fn new(
        client: Arc<dyn TeamClient>,
        team_id: impl Into<String>,
        member: impl Into<String>,
    ) -> Self {
        let team_id = team_id.into();
        let context = TeamContext::for_role(&team_id, TeamRole::Member);
        Self::from_context(client, &context, member)
    }

    /// Builds the middleware from a [`TeamContext`], defaulting the member to
    /// `fallback_member` when the context does not name one. Mirrors Java
    /// `new TeamsMiddleware(client, context)`.
    pub fn from_context(
        client: Arc<dyn TeamClient>,
        context: &TeamContext,
        fallback_member: impl Into<String>,
    ) -> Self {
        let team_id = context
            .scoped_team_id()
            .unwrap_or_else(|| context.team_id.clone().unwrap_or_default());
        let member = context
            .member
            .clone()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| fallback_member.into());
        let role = context.role.unwrap_or(TeamRole::Member);
        Self {
            client: Arc::clone(&client),
            context: context.clone(),
            team_id: team_id.clone(),
            member: member.clone(),
            role,
            agent_id: Mutex::new(String::new()),
            bus: Mutex::new(None),
            session: Mutex::new(None),
            notices: Mutex::new(Vec::new()),
            snapshot: Mutex::new(Snapshot::default()),
            guidance_sent: AtomicBool::new(false),
            settle: Arc::new(SettleTasks {
                client,
                team_id,
                member,
                role,
            }),
        }
    }

    /// Overrides this member's role (drives both the operation clipping and the
    /// turn lifecycle).
    pub fn with_role(mut self, role: TeamRole) -> Self {
        self.role = role;
        self.context.role = Some(role);
        if self.context.available_operations.is_empty() {
            self.context.available_operations = self.context.effective_operations();
        }
        self
    }

    pub fn team_context(&self) -> &TeamContext {
        &self.context
    }

    pub fn team_client(&self) -> &Arc<dyn TeamClient> {
        &self.client
    }

    pub fn member(&self) -> &str {
        &self.member
    }

    pub fn role(&self) -> TeamRole {
        self.role
    }

    /// Runs the agent id used for wakeup routing, and the bus to route through.
    pub fn wire_message_bus(&self, bus: Arc<dyn MessageBus>, agent_id: impl Into<String>) {
        let agent_id = agent_id.into();
        if !agent_id.trim().is_empty() {
            *self.agent_id.lock().unwrap() = agent_id;
        }
        *self.bus.lock().unwrap() = Some(bus);
    }

    /// Binds this middleware to a runtime session so wakeups can be routed to it.
    /// `on_agent`/`on_reasoning` also bind automatically from the context.
    pub fn bind_session(&self, session_id: &str) {
        if session_id.trim().is_empty() {
            return;
        }
        let mut guard = self.session.lock().unwrap();
        if guard.as_deref() != Some(session_id) {
            *guard = Some(session_id.to_string());
        }
    }

    /// Registers this middleware as a wakeup sink. The registry holds a weak
    /// reference, so dropping the middleware (or the agent holding it)
    /// unregisters it.
    pub fn register_wakeup(me: &Arc<Self>) {
        let sink: Arc<dyn WakeupSink> = Arc::clone(me) as Arc<dyn WakeupSink>;
        register_wakeup_sink(Arc::downgrade(&sink));
    }

    /// Whether the board still has non-terminal tasks.
    pub fn has_outstanding_team_work(&self) -> bool {
        self.client.has_outstanding_work(&self.team_id)
    }

    fn invalidate_snapshot(&self) {
        let mut snapshot = self.snapshot.lock().unwrap();
        snapshot.fresh = false;
    }

    /// Reads roster + board once per turn; falls back to the configured roster
    /// when the board is unreachable (instead of silently saying nothing).
    fn ensure_snapshot(&self) {
        {
            let snapshot = self.snapshot.lock().unwrap();
            if snapshot.fresh {
                return;
            }
        }
        let members = self.client.list_members(&self.team_id);
        let digest = if self.role == TeamRole::Lead {
            match self.client.list_tasks(&self.team_id) {
                Ok(tasks) => render_board_digest(&tasks, &self.member),
                Err(error) => {
                    tracing::warn!(%error, team = %self.team_id, "team board digest unavailable");
                    String::new()
                }
            }
        } else {
            String::new()
        };
        let members = match members {
            Ok(members) => members,
            Err(error) => {
                tracing::warn!(
                    %error,
                    team = %self.team_id,
                    "team roster unavailable; falling back to the configured members"
                );
                self.context
                    .members
                    .iter()
                    .map(|m| TeamMemberInfo {
                        name: m.name.clone(),
                        role: if m.name == self.member {
                            self.role
                        } else {
                            TeamRole::Member
                        },
                        active: !m.status.eq_ignore_ascii_case("inactive"),
                        agent_ref: m.agent_ref.clone(),
                    })
                    .collect()
            }
        };
        let mut snapshot = self.snapshot.lock().unwrap();
        snapshot.members = members;
        snapshot.digest = digest;
        snapshot.fresh = true;
    }

    fn take_notices(&self) -> Vec<String> {
        let mut notices = self.notices.lock().unwrap();
        std::mem::take(&mut *notices)
    }

    /// Stable guidance: identity, objective, rules, available operations, and
    /// the recovery material after a restart.
    fn render_guidance(&self) -> String {
        let team = self.context.team_id.as_deref().unwrap_or("");
        let mut out = String::from("## Agent Team\n\n");
        if self.role == TeamRole::Lead {
            out.push_str(&format!("You are the **lead** of team `{team}`.\n"));
        } else {
            out.push_str(&format!(
                "You are teammate `{}` in team `{team}`.\n",
                self.member
            ));
        }
        if let Some(objective) = self
            .context
            .objective
            .as_deref()
            .filter(|o| !o.trim().is_empty())
        {
            out.push_str(&format!("\n**Objective:** {}\n", objective.trim()));
        }
        out.push_str(
            "\nCoordinate **only** through the `team` tool — never invent fake calls, \
             XML tags, or prose-only requests; nothing else is executed.\n",
        );
        out.push_str(&format!(
            "Allowed operations for your role: {}.\n",
            self.context.effective_operations().join(", ")
        ));
        if self.role == TeamRole::Lead {
            out.push_str(
                "As lead: create and assign tasks, spawn or shut down members, review plans, \
                 and call `complete_team` when the objective is done. Teammate outcomes arrive \
                 as notifications, and the board digest below is refreshed at the start of each \
                 turn — do not busy-poll. Never end a turn still owning an unsettled task. You \
                 own the final answer: reason over the whole board, resolve disagreements, and \
                 only then complete.\n",
            );
        } else {
            out.push_str(
                "As worker: call `list_claimable_tasks` first, then `claim_task` before doing the \
                 work. Close the loop with `complete_task` (self-contained result) or `fail_task` \
                 (reason) — both notify the lead. This turn is your whole execution: there is no \
                 human here, so never ask a question or promise to continue later. Any task you \
                 still own when the turn ends is failed for you, with your closing message as the \
                 reason.\n",
            );
        }
        if let Some(recovery) = &self.context.recovery {
            out.push_str(&render_recovery(recovery));
        }
        out
    }

    fn render_roster(&self, members: &[TeamMemberInfo]) -> String {
        if members.is_empty() {
            return String::new();
        }
        let mut out = String::from("**Roster** (address members by these names):\n");
        for member in members {
            out.push_str(&format!(
                "- **{}** [{}]{}{}\n",
                member.name,
                member.role.as_str(),
                if member.active { "" } else { " (inactive)" },
                match &member.agent_ref {
                    Some(agent) => format!(" agent {agent}"),
                    None => String::new(),
                }
            ));
        }
        out
    }

    /// Builds the `<RUNTIME_STATE>` reminder body, or `None` when there is
    /// nothing to say.
    fn render_state(&self) -> Option<String> {
        let snapshot = self.snapshot.lock().unwrap();
        let roster = self.render_roster(&snapshot.members);
        let digest = snapshot.digest.clone();
        drop(snapshot);

        let notices = self.take_notices();
        let mut body = String::new();
        if !self.guidance_sent.swap(true, Ordering::SeqCst) {
            body.push_str(&self.render_guidance());
            body.push('\n');
        }
        if !roster.is_empty() {
            body.push_str(&roster);
            body.push('\n');
        }
        if !digest.is_empty() {
            body.push_str(&digest);
            body.push('\n');
        }
        for notice in notices {
            body.push_str("- ");
            body.push_str(&notice);
            body.push('\n');
        }
        if body.trim().is_empty() {
            return None;
        }
        Some(format!(
            "<RUNTIME_STATE>\n{}\n</RUNTIME_STATE>",
            body.trim_end()
        ))
    }

    /// Unread team messages as one reminder.
    fn render_mailbox(&self) -> Option<String> {
        let messages = self.client.drain_mailbox(&self.team_id, &self.member);
        if messages.is_empty() {
            return None;
        }
        let mut out = String::new();
        for message in messages {
            out.push_str(&format!(
                "<team-message from=\"{}\" id=\"{}\">{}</team-message>\n",
                message.from, message.id, message.content
            ));
        }
        Some(out.trim_end().to_string())
    }
}

impl WakeupSink for TeamsMiddleware {
    fn wake(&self, team_id: &str, member: &str, notice: Option<&str>) -> bool {
        if team_id != self.team_id || member != self.member {
            return false;
        }
        let text = match notice.map(str::trim).filter(|n| !n.is_empty()) {
            Some(notice) => notice.to_string(),
            None => "A team event arrived. Call list_messages and list_tasks to see the current \
                     board and mailbox."
                .to_string(),
        };
        let bus = self.bus.lock().unwrap().clone();
        let session = self.session.lock().unwrap().clone();
        let (Some(bus), Some(session)) = (bus, session) else {
            self.notices.lock().unwrap().push(text);
            return false;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            // No runtime to spawn the inbox push on: keep it for the next turn.
            self.notices.lock().unwrap().push(text);
            return false;
        }
        let agent_id = self.agent_id.lock().unwrap().clone();
        let payload = serde_json::json!({
            "type": "hint",
            "id": uuid::Uuid::new_v4().to_string().replace('-', ""),
            "hint": text,
            "source": "team_event",
            // The board and mailbox are read on the next reasoning step, so this
            // notification is a pointer: persisting it would replay a stale copy.
            "persist": false,
        });
        tokio::spawn(async move {
            if let Err(error) = bus.inbox_push(&session, payload).await {
                tracing::warn!(%error, "team wakeup hint was not pushed");
                return;
            }
            if let Err(error) = bus.enqueue_wakeup("", &session, &agent_id).await {
                tracing::warn!(%error, "team wakeup was not enqueued");
            }
        });
        true
    }
}

impl Middleware for TeamsMiddleware {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnAgent, ExtensionPoint::OnReasoning]
    }

    fn on_agent(
        &self,
        ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        if let Some(session) = ctx.session_id.as_deref() {
            self.bind_session(session);
        }
        if self.role == TeamRole::Lead {
            // The digest is "the board as of this turn's start".
            self.invalidate_snapshot();
            self.ensure_snapshot();
            self.guidance_sent.store(false, Ordering::SeqCst);
            return next(input);
        }
        self.guidance_sent.store(false, Ordering::SeqCst);
        let settle = Arc::clone(&self.settle);
        let state = ctx.state.clone();
        let tail = futures::stream::once(async move {
            settle.run(state);
            None::<CoreResult<AgentEvent>>
        })
        .filter_map(|item| async move { item });
        next(input).chain(tail).boxed()
    }

    fn on_reasoning(
        &self,
        ctx: &RuntimeContext,
        input: ReasoningInput,
        next: Next<ReasoningInput>,
    ) -> EventStream {
        if let Some(session) = ctx.session_id.as_deref() {
            self.bind_session(session);
        }
        self.ensure_snapshot();
        let mut messages = input.messages;
        if let Some(state) = self.render_state() {
            messages = append_state_reminder(messages, "team_state", state);
        }
        if let Some(mailbox) = self.render_mailbox() {
            messages = append_state_reminder(messages, "team_message", mailbox);
        }
        next(ReasoningInput {
            messages,
            tools: input.tools,
            options: input.options,
        })
    }
}

/// Renders the board for the lead: what every task is, who owns it, and what the
/// settled ones produced.
fn render_board_digest(tasks: &[TeamTask], me: &str) -> String {
    if tasks.is_empty() {
        return String::new();
    }
    let mut out = String::from("**Board** (start of this turn):\n");
    let mut mine_open: Vec<&str> = Vec::new();
    let mut all_settled = true;
    for task in tasks {
        all_settled &= task.is_terminal();
        let owner = task
            .assignee
            .as_deref()
            .filter(|o| !o.is_empty())
            .unwrap_or("unassigned");
        out.push_str(&format!(
            "- {} — {} [{}, {}]\n",
            task.id,
            task.subject,
            task.status.as_str(),
            owner
        ));
        if let Some(result) = task.result.as_deref().filter(|r| !r.is_empty()) {
            if task.is_terminal() {
                out.push_str(&format!("  {}\n", abbreviate(result, MAX_DIGEST_RESULT)));
            }
        }
        if !task.is_terminal() && owner == me {
            mine_open.push(&task.id);
        }
    }
    if !mine_open.is_empty() {
        out.push_str(&format!(
            "\n**You own {} unsettled task(s): {}.** Nobody else will do them. Finish them \
             and call `complete_task`, hand them to a teammate with `assign_task`, or call \
             `fail_task` — do not end the turn still owning them.\n",
            mine_open.len(),
            mine_open.join(", ")
        ));
    }
    if all_settled {
        out.push_str(
            "\n**Every task is settled.** Write the consolidated answer to the objective using \
             the results above, then call `complete_team`.\n",
        );
    }
    out
}

fn render_recovery(recovery: &RecoveryContext) -> String {
    let mut out = String::from("\n**Recovery context:** you were restarted");
    if recovery.restart_count > 0 {
        out.push_str(&format!(" (restart #{})", recovery.restart_count));
    }
    if let Some(previous) = recovery.previous_session_id.as_deref() {
        out.push_str(&format!("; previous session {previous}"));
    }
    out.push_str(".\n");
    if let Some(task) = &recovery.interrupted_task {
        out.push_str(&format!(
            "- Interrupted task: {} — {}\n",
            task.id, task.subject
        ));
    }
    if !recovery.completed_tasks.is_empty() {
        out.push_str("- Completed before the restart:\n");
        for task in &recovery.completed_tasks {
            out.push_str(&format!("  - {}: {}\n", task.id, task.subject));
        }
    }
    if !recovery.recent_messages.is_empty() {
        out.push_str("- Recent team messages:\n");
        for message in &recovery.recent_messages {
            out.push_str(&format!("  - {}: {}\n", message.from, message.content));
        }
    }
    out
}

fn abbreviate(text: &str, max: usize) -> String {
    let flat = text.replace('\n', " ");
    if flat.chars().count() > max {
        let truncated: String = flat.chars().take(max).collect();
        format!("{truncated}…")
    } else {
        flat
    }
}

/// Last assistant text in the accumulated history, used as the worker's closing
/// message when its leftover tasks are failed.
fn last_assistant_text(state: Option<Arc<Mutex<AgentState>>>) -> String {
    let Some(state) = state else {
        return String::new();
    };
    let Ok(state) = state.lock() else {
        return String::new();
    };
    for message in state.context().iter().rev() {
        if message.role() != MsgRole::Assistant {
            continue;
        }
        let text = message_text(message);
        if text.trim().is_empty() {
            continue;
        }
        return abbreviate(text.trim(), MAX_CLOSING_REASON);
    }
    String::new()
}

fn message_text(message: &Msg) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
