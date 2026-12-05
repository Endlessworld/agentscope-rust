//! `TeamTool` — unified team coordination tool over a [`TeamClient`], mirroring
//! `io.agentscope.harness.agent.tool.TeamTool`.
//!
//! One tool, many operations (`operation` discriminator), 18 in total:
//! list_tasks, list_claimable_tasks, create_task, assign_task, claim_task,
//! unclaim_task, complete_task, fail_task, send_message, broadcast_message,
//! list_messages, list_members, spawn_member, shutdown_member, submit_plan,
//! approve_plan, reject_plan, complete_team.
//!
//! **Identity and role come from the injected [`TeamContext`], never from the
//! arguments.** A model that writes `"role": "LEAD"` cannot escalate: the
//! parameter is not in the schema and is ignored if it appears. This is the one
//! place the Rust tool deliberately diverges from the Java tool's `availableActions`
//! handling, where an empty set means "allow everything".
use std::sync::Arc;

use agentscope_core::error::Result;
use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext};
use async_trait::async_trait;

use crate::agent::team::{
    TeamClient, TeamContext, TeamError, TeamMemberSpec, TeamResult, TeamRole, TeamTask,
    TeamTaskStatus,
};

/// Unified team coordination tool.
pub struct TeamTool {
    client: Arc<dyn TeamClient>,
    context: TeamContext,
}

impl TeamTool {
    pub fn new(client: Arc<dyn TeamClient>, context: TeamContext) -> Self {
        Self { client, context }
    }

    /// Registers the tool into a toolkit.
    pub fn register(
        toolkit: &agentscope_core::tool::Toolkit,
        client: Arc<dyn TeamClient>,
        context: TeamContext,
    ) {
        toolkit.register_tool(Arc::new(Self::new(client, context)));
    }

    fn require<'a>(args: &'a JsonMap, key: &str) -> TeamResult<&'a str> {
        args.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| TeamError::InvalidArgument(format!("`{key}` is required")))
    }

    fn optional<'a>(args: &'a JsonMap, key: &str) -> Option<&'a str> {
        args.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    /// Canonical operation names, snake_case. The discriminator accepts any
    /// casing or separator (`listTasks`, `list-tasks`, `LIST_TASKS`).
    const OPERATIONS: [&'static str; 18] = [
        "list_tasks",
        "list_claimable_tasks",
        "create_task",
        "assign_task",
        "claim_task",
        "unclaim_task",
        "complete_task",
        "fail_task",
        "send_message",
        "broadcast_message",
        "list_messages",
        "list_members",
        "spawn_member",
        "shutdown_member",
        "submit_plan",
        "approve_plan",
        "reject_plan",
        "complete_team",
    ];

    /// Maps `listTasks` / `list-tasks` / `LIST_TASKS` to `list_tasks`.
    fn normalize(raw: &str) -> Option<&'static str> {
        let mut squeezed = String::with_capacity(raw.len());
        for ch in raw.chars() {
            if ch == '_' || ch == '-' || ch.is_whitespace() {
                continue;
            }
            squeezed.push(ch.to_ascii_lowercase());
        }
        Self::OPERATIONS
            .iter()
            .find(|op| op.replace('_', "") == squeezed)
            .copied()
    }

    fn member(&self) -> TeamResult<&str> {
        self.context
            .member
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .ok_or_else(|| {
                TeamError::InvalidArgument(
                    "team context has no member name; configure it in `teams_mode`".to_string(),
                )
            })
    }

    fn role(&self) -> TeamRole {
        self.context.role.unwrap_or(TeamRole::Member)
    }

    /// Team key: the argument wins (a lead may address another team it owns),
    /// otherwise the configured context.
    fn team_id<'a>(&'a self, args: &'a JsonMap) -> TeamResult<String> {
        if let Some(team) = Self::optional(args, "team_id") {
            return Ok(team.to_string());
        }
        self.context.scoped_team_id().ok_or_else(|| {
            TeamError::InvalidArgument(
                "team context has no team id; pass `team_id` or configure one".to_string(),
            )
        })
    }

    fn gate(&self, op: &str) -> TeamResult<()> {
        if self.context.allows(op) {
            Ok(())
        } else {
            Err(TeamError::Forbidden {
                role: self.role().as_str().to_string(),
                operation: op.to_string(),
            })
        }
    }

    fn status_list(tasks: &[TeamTask]) -> String {
        if tasks.is_empty() {
            return "No tasks on the board.".to_string();
        }
        let mut lines = vec!["Team task board:".to_string()];
        for t in tasks {
            let owner = t.assignee.as_deref().unwrap_or("-");
            let mut line = format!(
                "- {} [{}] {} (assignee: {owner}, v{})",
                t.id,
                t.status.as_str(),
                t.subject,
                t.version
            );
            if !t.blocked_by.is_empty() {
                line.push_str(&format!(" blocked_by={:?}", t.blocked_by));
            }
            if let Some(plan) = &t.plan {
                line.push_str(&format!(" plan={}", plan.state.as_str()));
            }
            if let Some(result) = &t.result {
                line.push_str(&format!("\n  → {}", abbreviate(result, 600)));
            }
            lines.push(line);
        }
        lines.join("\n")
    }

    fn call_inner(&self, args: &JsonMap) -> TeamResult<String> {
        let raw = args
            .get("operation")
            .or_else(|| args.get("action"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| TeamError::InvalidArgument("`operation` is required".to_string()))?;
        let op = Self::normalize(raw).ok_or_else(|| {
            TeamError::InvalidArgument(format!(
                "`{raw}` is not a supported team operation; expected one of {}",
                Self::OPERATIONS.join(", ")
            ))
        })?;
        // Role clipping happens before any board access, so a denied operation
        // cannot even observe the team's state.
        self.gate(op)?;

        let team = self.team_id(args)?;
        let me = self.member()?;

        match op {
            "list_tasks" => Ok(Self::status_list(&self.client.list_tasks(&team)?)),
            "list_claimable_tasks" => Ok(Self::status_list(
                &self.client.list_claimable_tasks(&team, me)?,
            )),
            "create_task" => {
                let subject = Self::require(args, "subject")?;
                let description = Self::optional(args, "description").unwrap_or("");
                let blocked_by = args
                    .get("blocked_by")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let assignee = Self::optional(args, "assignee");
                let t =
                    self.client
                        .create_task(&team, subject, description, blocked_by, assignee)?;
                Ok(format!(
                    "Created task `{}` [{}] {}{}",
                    t.id,
                    t.status.as_str(),
                    t.subject,
                    match &t.assignee {
                        Some(who) => format!(" assigned to {who}"),
                        None => String::new(),
                    }
                ))
            }
            "assign_task" => {
                let task_id = Self::require(args, "task_id")?;
                let assignee = Self::require(args, "assignee")?;
                let version = args.get("version").and_then(|v| v.as_u64());
                let t = self.client.assign_task(&team, task_id, assignee, version)?;
                Ok(format!(
                    "Assigned `{}` to {} (v{})",
                    t.id, assignee, t.version
                ))
            }
            "claim_task" => {
                let task_id = Self::require(args, "task_id")?;
                let t = self.client.claim_task(&team, task_id, me)?;
                Ok(format!(
                    "{} claimed `{}` → [{}] (v{})",
                    me,
                    t.id,
                    t.status.as_str(),
                    t.version
                ))
            }
            "unclaim_task" => {
                let task_id = Self::require(args, "task_id")?;
                let version = args.get("version").and_then(|v| v.as_u64());
                let t = self.client.unclaim_task(&team, task_id, version)?;
                Ok(format!("Released `{}` → [{}]", t.id, t.status.as_str()))
            }
            "complete_task" => {
                let task_id = Self::require(args, "task_id")?;
                let result = Self::require(args, "result")?;
                let t = self.client.complete_task(&team, task_id, me, result)?;
                Ok(format!("Task `{}` → [{}]", t.id, t.status.as_str()))
            }
            "fail_task" => {
                let task_id = Self::require(args, "task_id")?;
                let reason = Self::optional(args, "reason")
                    .or_else(|| Self::optional(args, "result"))
                    .ok_or_else(|| {
                        TeamError::InvalidArgument("`reason` is required".to_string())
                    })?;
                let t = self.client.fail_task(&team, task_id, me, reason)?;
                Ok(format!("Task `{}` → [{}]", t.id, t.status.as_str()))
            }
            "send_message" => {
                let to = Self::require(args, "to")?;
                let content = Self::require(args, "content")?;
                let m = self.client.send_message(&team, me, to, content)?;
                Ok(format!("Message `{}` delivered to {}", m.id, to))
            }
            "broadcast_message" => {
                let content = Self::require(args, "content")?;
                let sent = self.client.broadcast_message(&team, me, content)?;
                Ok(format!("Broadcast delivered to {} members", sent.len()))
            }
            "list_messages" => {
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                let messages = self.client.list_messages(&team, limit)?;
                if messages.is_empty() {
                    return Ok("No team messages yet.".to_string());
                }
                let lines: Vec<String> = messages
                    .iter()
                    .map(|m| {
                        let to = m.to.as_deref().unwrap_or("everyone");
                        format!("- [{}] {} → {to}: {}", m.seq, m.from, m.content)
                    })
                    .collect();
                Ok(lines.join("\n"))
            }
            "list_members" => {
                let members = self.client.list_members(&team)?;
                if members.is_empty() {
                    return Ok("No members on the team.".to_string());
                }
                let lines: Vec<String> = members
                    .iter()
                    .map(|m| {
                        format!(
                            "- {} [{}]{}{}",
                            m.name,
                            m.role.as_str(),
                            if m.active { "" } else { " (inactive)" },
                            match &m.agent_ref {
                                Some(agent) => format!(" agent={agent}"),
                                None => String::new(),
                            }
                        )
                    })
                    .collect();
                Ok(lines.join("\n"))
            }
            "spawn_member" => {
                let name = Self::require(args, "name")?;
                let mut spec = TeamMemberSpec::new(name, TeamRole::Member);
                if let Some(agent_ref) = Self::optional(args, "agent_ref") {
                    spec = spec.with_agent_ref(agent_ref);
                }
                let m = self.client.spawn_member(&team, spec)?;
                Ok(format!("Member `{}` spawned", m.name))
            }
            "shutdown_member" => {
                let name = Self::require(args, "name")?;
                self.client.shutdown_member(&team, name)?;
                Ok(format!("Member `{name}` shut down"))
            }
            "submit_plan" => {
                let task_id = Self::require(args, "task_id")?;
                let plan = Self::optional(args, "plan")
                    .or_else(|| Self::optional(args, "description"))
                    .or_else(|| Self::optional(args, "content"))
                    .ok_or_else(|| TeamError::InvalidArgument("`plan` is required".to_string()))?;
                let t = self.client.submit_plan(&team, task_id, me, plan)?;
                Ok(format!(
                    "Plan submitted for `{}` ({}), waiting for the lead",
                    t.id,
                    t.plan
                        .as_ref()
                        .map(|p| p.state.as_str())
                        .unwrap_or("SUBMITTED")
                ))
            }
            "approve_plan" => {
                let task_id = Self::require(args, "task_id")?;
                let t = self.client.approve_plan(&team, task_id, me)?;
                Ok(format!("Plan for `{}` approved", t.id))
            }
            "reject_plan" => {
                let task_id = Self::require(args, "task_id")?;
                let reason = Self::optional(args, "reason")
                    .or_else(|| Self::optional(args, "content"))
                    .unwrap_or("no reason given");
                let t = self.client.reject_plan(&team, task_id, me, reason)?;
                Ok(format!("Plan for `{}` rejected: {reason}", t.id))
            }
            "complete_team" => {
                // Parity with Java: the board is marked completed even when tasks are still
                // unsettled; the outstanding ids are reported so the lead can correct it.
                let info = self.client.complete_team(&team)?;
                let outstanding: Vec<String> = self
                    .client
                    .list_tasks(&team)?
                    .into_iter()
                    .filter(|t| !t.status.is_terminal())
                    .map(|t| t.id)
                    .collect();
                if outstanding.is_empty() {
                    Ok(format!("Team `{}` marked completed", info.name))
                } else {
                    // Java marks the team completed and says nothing. Reporting the
                    // leftover tasks lets the lead correct itself in the same turn.
                    Ok(format!(
                        "Team `{}` marked completed, but {} task(s) are still unsettled: {}",
                        info.name,
                        outstanding.len(),
                        outstanding.join(", ")
                    ))
                }
            }
            _ => unreachable!("OPERATIONS and the match arms must stay in sync"),
        }
    }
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

#[async_trait]
impl Tool for TeamTool {
    fn name(&self) -> &str {
        "team"
    }

    fn description(&self) -> &str {
        "Coordinate with your agent team: manage the shared task board, review plans, and \
         exchange messages. Operations: list_tasks, list_claimable_tasks, create_task, \
         assign_task (lead), claim_task, unclaim_task, complete_task, fail_task, send_message, \
         broadcast_message, list_messages, list_members, spawn_member (lead), \
         shutdown_member (lead), submit_plan, approve_plan (lead), reject_plan (lead), \
         complete_team (lead)."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "description": "Team operation name (snake_case or camelCase)"
                },
                "team_id": {
                    "type": "string",
                    "description": "Team id; defaults to the team configured for this agent"
                },
                "task_id": {"type": "string"},
                "subject": {"type": "string"},
                "description": {"type": "string"},
                "blocked_by": {"type": "array", "items": {"type": "string"}},
                "assignee": {"type": "string", "description": "Member name to own the task"},
                "version": {
                    "type": "integer",
                    "description": "Expected task version for the CAS check; omit to use the current version"
                },
                "result": {"type": "string", "description": "Result summary for complete_task"},
                "reason": {"type": "string", "description": "Failure or rejection reason"},
                "to": {"type": "string", "description": "Recipient member name"},
                "content": {"type": "string"},
                "limit": {"type": "integer", "description": "Max messages to list (default 20)"},
                "name": {"type": "string", "description": "Member name for spawn/shutdown"},
                "agent_ref": {"type": "string", "description": "Agent definition for spawn_member"},
                "plan": {"type": "string", "description": "Plan text for submit_plan"}
            },
            "required": ["operation"]
        })
    }

    async fn call(&self, args: JsonMap, _ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        match self.call_inner(&args) {
            Ok(text) => Ok(ToolResultBlock::text(text)),
            Err(error) => Ok(ToolResultBlock::error(error.to_string())
                .with_error_kind(error.kind(), Some("team"))),
        }
    }
}

/// Keeps `TeamTaskStatus` in scope for the board rendering above.
const _: fn() = || {
    let _ = TeamTaskStatus::Todo;
};
