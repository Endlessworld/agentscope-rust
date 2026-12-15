//! Built-in `todo_write` tool, mirroring `io.agentscope.core.tool.builtin.TodoTools`.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::message::{ContentBlock, JsonMap, TextBlock, ToolResultBlock, ToolResultState};
use crate::state::context::{Task, TaskContextState, TaskState};

use super::tool::{Tool, ToolExecutionContext};

/// A single todo item as supplied by the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub priority: Option<String>,
    /// Longer explanation of the task. Falls back to `content` when the model omits it (#1696).
    #[serde(default)]
    pub description: Option<String>,
    /// Any other field the model sent: merged into the [`Task`] metadata instead of being
    /// dropped silently (#1696).
    #[serde(flatten)]
    pub extra: JsonMap,
}

const DESCRIPTION: &str = "Create and maintain a structured task list for the current session. \
Tracks progress, organizes multi-step work, and surfaces status to the user. Pass the COMPLETE \
updated list every call - this tool replaces the whole list (it does not merge).";

/// Metadata key naming the state bag a tool receipt belongs to.
pub const METADATA_STATE_KEY: &str = "context.state_key";

/// Metadata key carrying the task-context revision the receipt was produced at.
pub const METADATA_STATE_REVISION: &str = "context.state_revision";

/// Metadata key distinguishing the complete current state from a short receipt.
pub const METADATA_REPRESENTATION: &str = "context.representation";

/// Metadata key carrying the SHA-256 digest of the todo arguments a receipt was issued for.
pub const METADATA_ARGS_DIGEST: &str = "context.args_digest";

/// [`METADATA_STATE_KEY`] value of the session task context.
pub const STATE_KEY_TASKS_CONTEXT: &str = "tasksContext";

/// [`METADATA_REPRESENTATION`] value for the complete, current state (legacy receipts).
pub const REPRESENTATION_FULL: &str = "full";

/// [`METADATA_REPRESENTATION`] value for the short, immutable receipt `todo_write` returns.
pub const REPRESENTATION_RECEIPT: &str = "receipt";

/// A tool that maintains the agent's structured todo list using full-list-replace semantics.
pub struct TodoWriteTool {
    tasks: Arc<Mutex<TaskContextState>>,
}

impl TodoWriteTool {
    /// Creates a new tool bound to the shared task bag.
    pub fn new(tasks: Arc<Mutex<TaskContextState>>) -> Self {
        Self { tasks }
    }
}

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todo_write"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "Brief, specific, actionable description of the task."},
                            "description": {"type": "string", "description": "Optional longer explanation of the task; defaults to the content."},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                            "priority": {"type": "string", "enum": ["high", "medium", "low"]}
                        },
                        "required": ["content"]
                    },
                    "description": "The COMPLETE updated todo list. Replaces the existing list entirely."
                }
            },
            "required": ["todos"]
        })
    }
    async fn call(&self, args: JsonMap, _ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let items: Vec<TodoItem> = args
            .get("todos")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        // Validate the single-in_progress invariant before mutating anything. The same
        // normalization supplies the digest recorded on the receipt.
        let normalized = match normalize_items(&items) {
            Ok(normalized) => normalized,
            Err(error) => return Ok(ToolResultBlock::text(error)),
        };
        let digest = digest_normalized(&normalized);

        let mut ctx = self.tasks.lock().unwrap();
        let snapshot = ctx.snapshot();
        let mut by_content: HashMap<String, Task> = HashMap::new();
        for existing in snapshot.tasks() {
            by_content
                .entry(existing.subject.clone())
                .or_insert_with(|| existing.clone());
        }

        let mut rebuilt = Vec::with_capacity(items.len());
        for item in &items {
            let parsed = parse_state(&item.status).unwrap_or(TaskState::Pending);
            let prior = by_content.get(&item.content).cloned();
            let mut metadata = JsonMap::new();
            if let Some(p) = &prior {
                metadata = p.metadata.clone();
            }
            // Fields the model sent beyond `content` / `description` / `status` / `priority`
            // are kept in the metadata rather than dropped (#1696).
            for (key, value) in &item.extra {
                metadata.insert(key.clone(), value.clone());
            }
            if let Some(priority) = normalize_priority(item.priority.as_deref()) {
                metadata.insert("priority".to_string(), serde_json::json!(priority));
            }
            let description = item
                .description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .unwrap_or(item.content.as_str());
            let mut b = Task::builder()
                .subject(&item.content)
                .description(description)
                .state(parsed)
                .metadata(metadata);
            if let Some(p) = prior {
                b = b.id(p.id).created_at(p.created_at);
            }
            rebuilt.push(b.build());
        }
        // Replace through the revision-checked API: a concurrent writer that already moved the
        // task context past the snapshot must not be clobbered, and the receipt below has to
        // cite the revision it actually produced.
        if let Err(error) = ctx.replace_tasks(rebuilt.clone(), snapshot.revision()) {
            return Ok(ToolResultBlock::error(error.to_string()));
        }
        // The receipt cites the revision this write produced (committed snapshot + 1). The
        // lock is still held here, so no interleaved writer can leak into the receipt.
        let revision = snapshot.revision() + 1;
        debug_assert_eq!(ctx.revision(), revision);
        drop(ctx);

        let metadata = receipt_metadata(revision, REPRESENTATION_RECEIPT, &digest);
        Ok(ToolResultBlock::builder()
            .output(ContentBlock::Text(TextBlock::new(receipt(
                revision, &rebuilt,
            ))))
            .metadata(metadata)
            .state(ToolResultState::Success)
            .build())
    }
}

fn parse_state(wire: &str) -> Option<TaskState> {
    match wire.trim() {
        "" | "pending" => Some(TaskState::Pending),
        "in_progress" => Some(TaskState::InProgress),
        "completed" => Some(TaskState::Completed),
        _ => None,
    }
}

fn normalize_priority(priority: Option<&str>) -> Option<String> {
    match priority.map(|p| p.trim().to_ascii_lowercase()).as_deref() {
        Some("high") | Some("medium") | Some("low") => {
            Some(priority.unwrap().trim().to_ascii_lowercase())
        }
        _ => None,
    }
}

/// A todo item normalized to the fields that take part in a receipt digest.
struct NormalizedTodo {
    content: String,
    state: TaskState,
    priority: Option<String>,
}

/// Validates the single-in_progress invariant and normalizes candidate items once for both
/// persistence and digests.
fn normalize_items(items: &[TodoItem]) -> std::result::Result<Vec<NormalizedTodo>, String> {
    let mut in_progress = 0usize;
    let mut normalized = Vec::with_capacity(items.len());
    for item in items {
        let parsed = parse_state(&item.status);
        if parsed.is_none() {
            return Err(format!(
                "Error: invalid status '{}' for todo '{}'. Allowed: pending, in_progress, completed.",
                item.status, item.content
            ));
        }
        let state = parsed.unwrap_or(TaskState::Pending);
        if state == TaskState::InProgress {
            in_progress += 1;
        }
        if item.content.trim().is_empty() {
            return Err("Error: every todo must have non-blank content.".to_string());
        }
        normalized.push(NormalizedTodo {
            content: item.content.clone(),
            state,
            priority: normalize_priority(item.priority.as_deref()),
        });
    }
    if in_progress > 1 {
        return Err(format!(
            "Error: at most one task may be in_progress at a time, but {} were provided.",
            in_progress
        ));
    }
    Ok(normalized)
}

/// Normalizes replayed JSON `todos` arguments; `None` for any shape [`normalize_items`]
/// would reject.
fn normalize_json_items(items: &[serde_json::Value]) -> Option<Vec<NormalizedTodo>> {
    let mut in_progress = 0usize;
    let mut normalized = Vec::with_capacity(items.len());
    for item in items {
        let object = item.as_object()?;
        let content = match object.get("content") {
            Some(serde_json::Value::String(content)) => content.clone(),
            _ => return None,
        };
        if content.trim().is_empty() {
            return None;
        }
        let status = match object.get("status") {
            None | Some(serde_json::Value::Null) => "",
            Some(serde_json::Value::String(status)) => status.as_str(),
            _ => return None,
        };
        let state = parse_state(status)?;
        if state == TaskState::InProgress {
            in_progress += 1;
        }
        let priority = match object.get("priority") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(priority)) => normalize_priority(Some(priority)),
            _ => return None,
        };
        normalized.push(NormalizedTodo {
            content,
            state,
            priority,
        });
    }
    if in_progress > 1 {
        return None;
    }
    Some(normalized)
}

/// Digest of the todo arguments a write accepted, or `None` for any other shape.
///
/// Mirrors Java `TodoTools.argsDigest`: only the supplied `content`, `status` and `priority`
/// take part (normalized the same way the write normalized them), so nothing carried over
/// from an earlier revision can make a replayed call look different from the one its receipt
/// was issued for.
pub fn args_digest(todos: &serde_json::Value) -> Option<String> {
    let items = todos.as_array()?;
    let normalized = normalize_json_items(items)?;
    Some(digest_normalized(&normalized))
}

/// Whether `todos` describes exactly `tasks`, in order (`content`, `status`, `priority`).
///
/// Mirrors Java `TodoTools.matchesTasks`: a replayed call matches only when it supplied the
/// same normalized items the stored tasks hold, including an empty list for cleared tasks.
pub fn matches_tasks(todos: &serde_json::Value, tasks: &[Task]) -> bool {
    let Some(items) = todos.as_array() else {
        return false;
    };
    let Some(normalized) = normalize_json_items(items) else {
        return false;
    };
    normalized.len() == tasks.len()
        && normalized.iter().zip(tasks).all(|(supplied, task)| {
            supplied.state == task.state
                && supplied.content == task.subject
                && supplied.priority
                    == task
                        .metadata
                        .get("priority")
                        .and_then(|value| value.as_str())
                        .and_then(|priority| normalize_priority(Some(priority)))
        })
}

fn digest_normalized(items: &[NormalizedTodo]) -> String {
    let mut canonical = String::new();
    for item in items {
        append_field(&mut canonical, Some(state_name(item.state)));
        append_field(&mut canonical, Some(&item.content));
        append_field(&mut canonical, item.priority.as_deref());
    }
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    use std::fmt::Write as _;
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Java `Task.State.name()`: the enum constant, not the wire value.
fn state_name(state: TaskState) -> &'static str {
    match state {
        TaskState::Pending => "PENDING",
        TaskState::InProgress => "IN_PROGRESS",
        TaskState::Completed => "COMPLETED",
    }
}

/// Appends `value` length-prefixed, or `-` for `None`, so no value can forge a field.
fn append_field(canonical: &mut String, value: Option<&str>) {
    match value {
        None => canonical.push('-'),
        Some(value) => {
            // Java `String.length()` counts UTF-16 code units.
            canonical.push_str(&value.encode_utf16().count().to_string());
            canonical.push(':');
            canonical.push_str(value);
        }
    }
}

/// Formats the immutable tool receipt for a given task revision and list.
pub fn receipt(revision: u64, tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return format!("Todo list cleared (revision {}).", revision);
    }
    let open = tasks
        .iter()
        .filter(|task| task.state != TaskState::Completed)
        .count();
    format!("Todo list updated (revision {}; {} open).", revision, open)
}

fn receipt_metadata(revision: u64, representation: &str, digest: &str) -> JsonMap {
    let mut metadata = JsonMap::new();
    metadata.insert(
        METADATA_STATE_KEY.to_string(),
        serde_json::json!(STATE_KEY_TASKS_CONTEXT),
    );
    metadata.insert(
        METADATA_STATE_REVISION.to_string(),
        serde_json::json!(revision),
    );
    metadata.insert(
        METADATA_REPRESENTATION.to_string(),
        serde_json::json!(representation),
    );
    metadata.insert(METADATA_ARGS_DIGEST.to_string(), serde_json::json!(digest));
    metadata
}

fn marker(state: TaskState) -> &'static str {
    match state {
        TaskState::Completed => "- [x]",
        TaskState::InProgress => "- [~]",
        TaskState::Pending => "- [ ]",
    }
}

/// Renders the task list for a tool/middleware response.
pub fn render(tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return "Todo list cleared (0 items).".to_string();
    }
    let open = tasks
        .iter()
        .filter(|t| t.state != TaskState::Completed)
        .count();
    let mut s = format!("{} open todo(s):\n", open);
    for t in tasks {
        let priority = t.metadata.get("priority").cloned();
        let suffix = match priority {
            Some(serde_json::Value::String(p)) => format!(" (priority: {})", p),
            _ => String::new(),
        };
        s.push_str(&format!("{}{}{}\n", marker(t.state), t.subject, suffix));
    }
    s.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(todos: serde_json::Value) -> JsonMap {
        let mut args = JsonMap::new();
        args.insert("todos".to_string(), todos);
        args
    }

    fn metadata_str<'a>(result: &'a ToolResultBlock, key: &str) -> Option<&'a str> {
        result.metadata.get(key).and_then(|value| value.as_str())
    }

    #[tokio::test]
    async fn write_returns_a_short_immutable_receipt_citing_the_new_revision() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = TodoWriteTool::new(Arc::clone(&tasks));
        let todos = serde_json::json!([
            {"content": "step one", "status": "in_progress"},
            {"content": "step two", "status": "pending", "priority": "high"}
        ]);
        let result = tool
            .call(args(todos.clone()), ToolExecutionContext::default())
            .await
            .unwrap();

        assert_eq!(result.state, ToolResultState::Success);
        assert_eq!(
            metadata_str(&result, METADATA_STATE_KEY),
            Some(STATE_KEY_TASKS_CONTEXT)
        );
        assert_eq!(
            result
                .metadata
                .get(METADATA_STATE_REVISION)
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            metadata_str(&result, METADATA_REPRESENTATION),
            Some(REPRESENTATION_RECEIPT)
        );
        assert_eq!(
            metadata_str(&result, METADATA_ARGS_DIGEST),
            args_digest(&todos).as_deref()
        );
        assert_eq!(result.output.len(), 1);
        assert_eq!(result.id, None);
        assert_eq!(result.name, None);
        assert_eq!(
            result.text_content(),
            "Todo list updated (revision 1; 2 open)."
        );
        assert_eq!(tasks.lock().unwrap().revision(), 1);
        assert!(matches_tasks(&todos, tasks.lock().unwrap().tasks()));
    }

    #[tokio::test]
    async fn a_second_write_advances_the_revision_and_keeps_task_ids() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = TodoWriteTool::new(Arc::clone(&tasks));

        let first = tool
            .call(
                args(serde_json::json!([{"content": "step one", "status": "pending"}])),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            first
                .metadata
                .get(METADATA_STATE_REVISION)
                .and_then(|v| v.as_u64()),
            Some(1)
        );

        let second = tool
            .call(
                args(serde_json::json!([{"content": "step one", "status": "completed"}])),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            second
                .metadata
                .get(METADATA_STATE_REVISION)
                .and_then(|v| v.as_u64()),
            Some(2)
        );

        let state = tasks.lock().unwrap();
        assert_eq!(state.revision(), 2);
        assert_eq!(state.tasks().len(), 1);
        assert_eq!(state.tasks()[0].state, TaskState::Completed);
    }

    #[tokio::test]
    async fn description_and_extra_fields_are_kept_on_the_task() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = TodoWriteTool::new(Arc::clone(&tasks));
        let result = tool
            .call(
                args(serde_json::json!([{
                    "content": "step one",
                    "description": "  the longer explanation  ",
                    "status": "pending",
                    "notes": "context the model added"
                }])),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.state, ToolResultState::Success);

        let state = tasks.lock().unwrap();
        let task = &state.tasks()[0];
        assert_eq!(task.subject, "step one");
        assert_eq!(
            task.description, "the longer explanation",
            "the description wins over the content"
        );
        assert_eq!(
            task.metadata.get("notes"),
            Some(&serde_json::json!("context the model added")),
            "unknown fields are kept in the metadata"
        );
    }

    #[tokio::test]
    async fn a_missing_description_falls_back_to_the_content() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = TodoWriteTool::new(Arc::clone(&tasks));
        tool.call(
            args(serde_json::json!([{"content": "step one", "status": "pending"}])),
            ToolExecutionContext::default(),
        )
        .await
        .unwrap();

        let state = tasks.lock().unwrap();
        assert_eq!(state.tasks()[0].description, "step one");
    }

    #[tokio::test]
    async fn validation_errors_keep_their_text_and_do_not_touch_the_state() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = TodoWriteTool::new(Arc::clone(&tasks));
        let result = tool
            .call(
                args(serde_json::json!([
                    {"content": "a", "status": "in_progress"},
                    {"content": "b", "status": "in_progress"}
                ])),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.text_content(),
            "Error: at most one task may be in_progress at a time, but 2 were provided."
        );
        assert!(result.metadata.is_empty());
        assert_eq!(tasks.lock().unwrap().revision(), 0);
        assert!(tasks.lock().unwrap().tasks().is_empty());
    }

    #[tokio::test]
    async fn clearing_the_list_returns_a_cleared_receipt() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = TodoWriteTool::new(Arc::clone(&tasks));
        let result = tool
            .call(
                args(serde_json::json!([{"content": "step one", "status": "pending"}])),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.text_content(),
            "Todo list updated (revision 1; 1 open)."
        );

        let cleared = tool
            .call(args(serde_json::json!([])), ToolExecutionContext::default())
            .await
            .unwrap();
        assert_eq!(cleared.state, ToolResultState::Success);
        assert_eq!(
            cleared
                .metadata
                .get(METADATA_STATE_REVISION)
                .and_then(|v| v.as_u64()),
            Some(2)
        );
        assert_eq!(cleared.text_content(), "Todo list cleared (revision 2).");
        assert_eq!(
            metadata_str(&cleared, METADATA_ARGS_DIGEST),
            args_digest(&serde_json::json!([])).as_deref()
        );
        assert!(tasks.lock().unwrap().tasks().is_empty());
    }

    #[test]
    fn args_digest_hashes_only_normalized_todos_fields() {
        let base = serde_json::json!([
            {"content": "step one", "status": "in_progress", "priority": "high"},
            {"content": "step two", "status": "pending"}
        ]);
        let digest = args_digest(&base).expect("valid todos hash");

        // Same supplied fields in a different key order, with extra/description fields and
        // different priority casing: the digest is unchanged.
        let same = serde_json::json!([
            {"priority": " HIGH ", "status": "in_progress", "content": "step one", "description": "ignored"},
            {"status": "pending", "content": "step two", "notes": "extra"}
        ]);
        assert_eq!(args_digest(&same).as_deref(), Some(digest.as_str()));
        // Missing status means pending, as the write treats it.
        let implicit_pending = serde_json::json!([
            {"content": "step one", "status": "in_progress", "priority": "high"},
            {"content": "step two"}
        ]);
        assert_eq!(args_digest(&implicit_pending), Some(digest.clone()));

        // Order, content, status and priority all change the digest.
        let reordered = serde_json::json!([
            {"content": "step two", "status": "pending"},
            {"content": "step one", "status": "in_progress", "priority": "high"}
        ]);
        let other_priority = serde_json::json!([
            {"content": "step one", "status": "in_progress", "priority": "low"},
            {"content": "step two", "status": "pending"}
        ]);
        let other_status = serde_json::json!([
            {"content": "step one", "status": "pending", "priority": "high"},
            {"content": "step two", "status": "pending"}
        ]);
        for changed in [&reordered, &other_priority, &other_status] {
            assert_ne!(args_digest(changed).as_deref(), Some(digest.as_str()));
        }

        // Shapes the write would reject yield no digest.
        assert_eq!(args_digest(&serde_json::json!("not an array")), None);
        assert_eq!(
            args_digest(&serde_json::json!([{"status": "pending"}])),
            None,
            "missing content"
        );
        assert_eq!(
            args_digest(&serde_json::json!([{"content": "   ", "status": "pending"}])),
            None
        );
        assert_eq!(
            args_digest(&serde_json::json!([{"content": "a", "status": "bogus"}])),
            None
        );
        assert_eq!(
            args_digest(&serde_json::json!([
                {"content": "a", "status": "in_progress"},
                {"content": "b", "status": "in_progress"}
            ])),
            None
        );
        assert_eq!(
            args_digest(&serde_json::json!([{"content": 7, "status": "pending"}])),
            None
        );
        // An empty list still has a digest (a cleared receipt is paired with an empty call).
        assert!(args_digest(&serde_json::json!([])).is_some());
    }

    #[test]
    fn matches_tasks_compares_content_status_and_priority_in_order() {
        let todo = serde_json::json!([
            {"content": "step one", "status": "in_progress", "priority": "high"},
            {"content": "step two", "status": "completed"}
        ]);
        let items: Vec<TodoItem> = serde_json::from_value(todo.clone()).unwrap();
        let tasks: Vec<Task> = items
            .iter()
            .map(|item| {
                let mut metadata = JsonMap::new();
                if let Some(priority) = normalize_priority(item.priority.as_deref()) {
                    metadata.insert("priority".to_string(), serde_json::json!(priority));
                }
                Task::builder()
                    .subject(&item.content)
                    .description(&item.content)
                    .state(parse_state(&item.status).unwrap())
                    .metadata(metadata)
                    .build()
            })
            .collect();
        assert!(matches_tasks(&todo, &tasks));
        assert!(!matches_tasks(
            &serde_json::json!([
                {"content": "step one", "status": "in_progress", "priority": "low"},
                {"content": "step two", "status": "completed"}
            ]),
            &tasks
        ));
        assert!(!matches_tasks(
            &serde_json::json!([{"content": "step two", "status": "completed"}]),
            &tasks
        ));
        assert!(!matches_tasks(&serde_json::json!([]), &tasks));
        assert!(matches_tasks(&serde_json::json!([]), &[]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writes_do_not_pollute_receipt_revisions() {
        let tasks = Arc::new(Mutex::new(TaskContextState::new()));
        let tool = Arc::new(TodoWriteTool::new(Arc::clone(&tasks)));
        let mut handles = Vec::new();
        for index in 0..8 {
            let tool = Arc::clone(&tool);
            handles.push(tokio::spawn(async move {
                let result = tool
                    .call(
                        args(serde_json::json!([
                            {"content": format!("step {index}"), "status": "pending"}
                        ])),
                        ToolExecutionContext::default(),
                    )
                    .await
                    .unwrap();
                assert_eq!(result.state, ToolResultState::Success);
                result
                    .metadata
                    .get(METADATA_STATE_REVISION)
                    .and_then(|value| value.as_u64())
                    .unwrap()
            }));
        }
        let mut revisions = Vec::new();
        for handle in handles {
            revisions.push(handle.await.unwrap());
        }
        revisions.sort_unstable();
        assert_eq!(revisions, (1..=8).collect::<Vec<u64>>());
        assert_eq!(tasks.lock().unwrap().revision(), 8);
    }
}
