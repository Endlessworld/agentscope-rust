//! Conversion of core [`AgentEvent`] into ACP `SessionUpdate` notifications.
//!
//! Mirrors `emitOutput` / `recursiveAgentFlux` streaming logic from the Kotlin
//! `AgiHarnessAgent`: maps text/thinking deltas and tool-call progress into ACP
//! session updates.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandsUpdate, Content, ContentBlock, ContentChunk, Diff,
    Error as AcpError, ErrorCode, ErrorStopReason, IdleStopReason, MessageId, Notice,
    NoticeSeverity, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, SessionId,
    SessionNotification, SessionUpdate, TextContent, ToolCall, ToolCallContent, ToolCallLocation,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agentscope_core::event::{AgentEvent, AgentEventType};
use agentscope_core::tool::metadata_registry::ToolMetadataRegistry;

use super::support::ClientSupport;

/// Infers an ACP [`ToolKind`] from a tool name so clients can pick the right
/// icon / UI treatment for a tool call.
pub(crate) fn tool_kind_for(name: &str) -> ToolKind {
    let n = name.to_ascii_lowercase();
    if n.contains("fetch") || n.contains("web") || n.contains("http") {
        ToolKind::Fetch
    } else if n.contains("read")
        || n.contains("list")
        || n.contains("ls")
        || n.contains("cat")
        || n.contains("glob")
        || n.contains("grep")
        || n.contains("search")
    {
        ToolKind::Read
    } else if n.contains("write")
        || n.contains("edit")
        || n.contains("patch")
        || n.contains("insert")
        || n.contains("replace")
    {
        ToolKind::Edit
    } else if n.contains("delete") || n.contains("rm") || n.contains("remove") {
        ToolKind::Delete
    } else if n.contains("move") || n.contains("mv") || n.contains("rename") {
        ToolKind::Move
    } else if n.contains("execute")
        || n.contains("run")
        || n.contains("shell")
        || n.contains("bash")
        || n.contains("command")
    {
        ToolKind::Execute
    } else if n.contains("think") || n.contains("reason") || n.contains("plan") {
        ToolKind::Think
    } else if n.contains("mode") {
        ToolKind::SwitchMode
    } else {
        // Unknown tools fall back to the generic kind (clients pick a generic icon);
        // they must not be misclassified as file edits.
        ToolKind::Other
    }
}

/// Builds a human-readable tool-call title from the tool name, mirroring how
/// reference agents label tool calls (e.g. `read_file` → "Reading file").
pub(crate) fn human_title(name: &str) -> String {
    let words: Vec<String> = name
        .split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        name.to_string()
    } else {
        words.join(" ")
    }
}

/// Longest model-provided tool title forwarded to clients.
///
/// Tools may take an optional `title` argument (a short human-readable label the
/// model writes for the UI, e.g. "Run workspace tests"); longer values are
/// truncated so a chatty model cannot blow up the client's card header.
const MAX_TOOL_TITLE_CHARS: usize = 40;

/// Short title the model generated for this call (`{"title": "..."}`), if any.
fn model_title(raw_input: Option<&serde_json::Value>) -> Option<String> {
    let title = raw_input?.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    if title.chars().count() <= MAX_TOOL_TITLE_CHARS {
        return Some(title.to_string());
    }
    let mut out: String = title.chars().take(MAX_TOOL_TITLE_CHARS - 1).collect();
    out.push('…');
    Some(out)
}

/// Title for a tool call: the model's short title when the arguments carry one,
/// else the humanized tool name (e.g. `read_file` → "Read File").
pub(crate) fn tool_title(name: &str, raw_input: Option<&serde_json::Value>) -> String {
    model_title(raw_input).unwrap_or_else(|| human_title(name))
}

/// `tool_title` for arguments accumulated as a (possibly partial) JSON string.
fn title_from_json_str(name: &str, raw_input: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw_input) {
        Ok(v) => tool_title(name, Some(&v)),
        Err(_) => human_title(name),
    }
}

/// Builds the ID-addressed `SessionUpdate::CompactionUpdate` for a completed
/// context compaction (capability-gated on `session.compaction`).
///
/// The summary is sent as a single text `CompactionSummaryChunk` alongside an
/// `in_progress` → `completed` upsert pair, so clients that render the retained
/// summary see it flow in exactly once.
pub fn compaction_notifications(
    session_id: impl Into<SessionId>,
    compaction_id: &str,
    summary: &str,
) -> Vec<SessionNotification> {
    use agent_client_protocol::v1::schema::{
        CompactionStatus, CompactionSummaryChunk, CompactionUpdate,
    };
    let sid = session_id.into();
    let mut updates = vec![SessionNotification::new(
        sid.clone(),
        SessionUpdate::CompactionUpdate(CompactionUpdate::new(
            compaction_id.to_string(),
            CompactionStatus::InProgress,
        )),
    )];
    if !summary.trim().is_empty() {
        updates.push(SessionNotification::new(
            sid.clone(),
            SessionUpdate::CompactionSummaryChunk(CompactionSummaryChunk::new(
                compaction_id.to_string(),
                ContentBlock::Text(TextContent::new(summary.to_string())),
            )),
        ));
    }
    updates.push(SessionNotification::new(
        sid,
        SessionUpdate::CompactionUpdate(CompactionUpdate::new(
            compaction_id.to_string(),
            CompactionStatus::Completed,
        )),
    ));
    updates
}

/// Recognizes the in-band compaction marker emitted by
/// `ConversationCompactionMiddleware` and returns `(agent_id, summary)`.
pub(crate) fn compaction_marker(ev: &AgentEvent) -> Option<(String, String)> {
    if ev.event_type() != AgentEventType::Custom {
        return None;
    }
    let fields = &ev.data().fields;
    if fields.get("kind").and_then(|v| v.as_str()) != Some("compaction") {
        return None;
    }
    let agent_id = fields
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let summary = fields
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Some((agent_id, summary))
}

/// Slash commands the agent advertises to the client (`available_commands_update`).
///
/// Today there is exactly one: `/compact`. It is a host-level shortcut
/// (`session.rs::run_prompt_shortcut`) that queues the in-dialogue compaction reminder, so
/// clients have to be told it exists — otherwise their `/` menu stays empty.
pub fn available_commands(session_id: impl Into<SessionId>) -> SessionNotification {
    SessionNotification::new(
        session_id,
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![
            AvailableCommand::new(
                super::session::COMPACT_COMMAND_NAME,
                "Ask the model to compact the conversation into a hand-over record",
            ),
        ])),
    )
}

/// Emits a plain-text agent message chunk update.
///
/// The chunk is tagged with `message_id` so clients can group the streamed
/// deltas of one assistant message; without it many clients refuse to render
/// thoughts / tool calls that belong to the same message.
pub fn message_chunk(
    session_id: impl Into<SessionId>,
    text: String,
    message_id: Option<MessageId>,
) -> SessionNotification {
    let mut chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
    if let Some(id) = message_id {
        chunk = chunk.message_id(id);
    }
    SessionNotification::new(session_id, SessionUpdate::AgentMessageChunk(chunk))
}

/// Emits a thinking/reasoning chunk update.
pub fn thought_chunk(
    session_id: impl Into<SessionId>,
    text: String,
    message_id: Option<MessageId>,
) -> SessionNotification {
    let mut chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
    if let Some(id) = message_id {
        chunk = chunk.message_id(id);
    }
    SessionNotification::new(session_id, SessionUpdate::AgentThoughtChunk(chunk))
}

/// Builds a capability-gated `SessionUpdate::Notice` (advisory, non-history
/// information such as a failed MCP server or a model-switch failure).
///
/// The protocol only allows notices when the client advertised
/// `session.notices`; when it did not, the caller must fall back to a normal
/// agent message so the information still reaches the user.
pub fn notice(
    session_id: impl Into<SessionId>,
    severity: NoticeSeverity,
    title: impl Into<String>,
    description: Option<String>,
) -> SessionNotification {
    let mut n = Notice::new(severity, title.into());
    if let Some(d) = description {
        n = n.description(d);
    }
    SessionNotification::new(session_id, SessionUpdate::Notice(n))
}

/// Argument keys whose value is a file path. Used to derive `locations` so
/// clients can offer "follow-along" navigation to the files the agent touches.
const PATH_ARG_KEYS: &[&str] = &[
    "path",
    "file",
    "file_path",
    "filePath",
    "filepath",
    "filename",
    "dir",
    "directory",
    "target",
    "source",
];

/// Derives ACP `locations` from the tool-call arguments.
///
/// Two batch shapes matter because the built-in filesystem tools use them:
/// - `read_file`: `{"filePath": ["/a.md", "/b.md"], "offset": 40}` - `filePath`
///   is a list, and `offset` (0-indexed) maps to a 1-based line
/// - `write_file` / legacy `edit_file`: `{"operations": [{"path": "/a.md", ...}]}`
/// - `edit_file` (file-grouped): `{"files": {"/a.md": [...], "/b.md": [...]}}` -
///   the map keys are the paths
///
/// Anything else is still covered by the top-level [`PATH_ARG_KEYS`].
pub(crate) fn locations_from(raw_input: &str) -> Vec<ToolCallLocation> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw_input) else {
        return Vec::new();
    };
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let line = object
        .get("line")
        .or_else(|| object.get("line_number"))
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        // `read_file` pages by 0-indexed `offset`: the first line it returned.
        .or_else(|| {
            object
                .get("offset")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .map(|n| n.saturating_add(1))
        });
    let mut locations = Vec::new();
    for key in PATH_ARG_KEYS {
        if let Some(value) = object.get(*key) {
            push_paths(&mut locations, value, line);
        }
    }
    if let Some(operations) = object.get("operations").and_then(|v| v.as_array()) {
        for operation in operations {
            if let Some(path) = operation.get("path") {
                push_paths(&mut locations, path, None);
            }
        }
    }
    if let Some(files) = object.get("files").and_then(|v| v.as_object()) {
        for path in files.keys() {
            push_paths(
                &mut locations,
                &serde_json::Value::String(path.clone()),
                None,
            );
        }
    }
    // A batch may touch the same file twice (two edits); one chip is enough.
    let mut seen = HashSet::new();
    locations.retain(|l| seen.insert(l.path.clone()));
    locations
}

/// Accepts a single path or a batch (`filePath: ["/a", "/b"]`).
fn push_paths(out: &mut Vec<ToolCallLocation>, value: &serde_json::Value, line: Option<u32>) {
    match value {
        serde_json::Value::String(path) => {
            if !path.trim().is_empty() {
                out.push(ToolCallLocation::new(PathBuf::from(path)).line(line));
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                push_paths(out, item, line);
            }
        }
        _ => {}
    }
}

/// Wraps a tool's text output as ACP `content` so clients can render it in the
/// tool-call body, not only as a raw JSON blob.
fn content_from(text: &str) -> Vec<ToolCallContent> {
    if text.is_empty() {
        return Vec::new();
    }
    vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
        TextContent::new(text),
    )))]
}

/// Metadata key under which filesystem tools report ACP diffs.
const METADATA_ACP_DIFFS: &str = "acp_diffs";

/// One `acp_diffs` entry: `(path, previous content or `None` for a new file, new content)`.
type DiffEntry<'a> = (&'a str, Option<&'a str>, &'a str);

fn diff_entries<'a>(metadata: Option<&'a serde_json::Value>) -> Vec<DiffEntry<'a>> {
    let Some(entries) = metadata
        .and_then(|m| m.get(METADATA_ACP_DIFFS))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let path = entry.get("path")?.as_str()?;
            let new_text = entry.get("new_text")?.as_str()?;
            let old_text = entry.get("old_text").and_then(|v| v.as_str());
            Some((path, old_text, new_text))
        })
        .collect()
}

/// Builds ACP `ToolCallContent::Diff` entries so clients render inline file
/// diffs instead of only the plain-text summary.
fn diffs_from(metadata: Option<&serde_json::Value>) -> Vec<ToolCallContent> {
    diff_entries(metadata)
        .into_iter()
        .map(|(path, old, new)| {
            let mut diff = Diff::new(PathBuf::from(path), new);
            if let Some(old) = old {
                diff = diff.old_text(old);
            }
            ToolCallContent::Diff(diff)
        })
        .collect()
}

/// Builds the `rawOutput.metadata.files` view: one unified patch per changed file.
///
/// Clients that keep their own patch view read this instead of reconstructing the
/// change from the structured `Diff` content. The flag says whether any patch was cut
/// short by [`crate::file_patch`]'s size limit.
fn files_from(metadata: Option<&serde_json::Value>) -> (Vec<serde_json::Value>, bool) {
    let mut truncated = false;
    let mut files: Vec<serde_json::Value> = diff_entries(metadata)
        .into_iter()
        .filter_map(|(path, old, new)| {
            let patch = crate::file_patch::unified(path, old, new);
            if patch.text.is_empty() {
                return None;
            }
            truncated |= patch.truncated;
            Some(serde_json::json!({
                "file": path,
                "patch": patch.text,
                "status": if old.is_some() { "modified" } else { "added" },
                "additions": patch.additions,
                "deletions": patch.deletions,
            }))
        })
        .collect();
    // An entry past the producer's size budget carries only the shape of the change: report the
    // file so the client can say "too large to render" instead of silently dropping it.
    for entry in metadata
        .and_then(|m| m.get(METADATA_ACP_DIFFS))
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if entry.get("truncated").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let Some(path) = entry.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        truncated = true;
        let old_bytes = entry.get("old_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        files.push(serde_json::json!({
            "file": path,
            "status": if old_bytes == 0 { "added" } else { "modified" },
            "truncated": true,
            "old_bytes": old_bytes,
            "new_bytes": entry.get("new_bytes").and_then(|v| v.as_u64()).unwrap_or(0),
        }));
    }
    (files, truncated)
}

/// The `raw_output` value carrying the patch view, falling back to the text output.
fn raw_output_with_files(
    raw_output: &str,
    metadata: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let (files, truncated) = files_from(metadata);
    if files.is_empty() {
        return json_value_from(raw_output.to_string());
    }
    Some(serde_json::json!({
        "metadata": {
            "files": files,
            "truncated": truncated,
        }
    }))
}

/// Builds an ACP `Plan` session update from a `todo_write` call's arguments.
///
/// Returns `None` when the arguments are not a valid `todo_write` payload, so a
/// malformed call never erases the client's current plan.
fn plan_from_todos(raw_input: Option<&serde_json::Value>) -> Option<Plan> {
    let todos = raw_input?.get("todos")?.as_array()?;
    let entries = todos
        .iter()
        .filter_map(|t| {
            let content = t.get("content")?.as_str()?;
            let status = match t
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("pending")
            {
                "completed" => PlanEntryStatus::Completed,
                "in_progress" => PlanEntryStatus::InProgress,
                _ => PlanEntryStatus::Pending,
            };
            let priority = match t.get("priority").and_then(|v| v.as_str()) {
                Some("high") => PlanEntryPriority::High,
                Some("low") => PlanEntryPriority::Low,
                _ => PlanEntryPriority::Medium,
            };
            Some(PlanEntry::new(content, priority, status))
        })
        .collect::<Vec<_>>();
    Some(Plan::new(entries))
}

/// Builds the `SessionUpdate::Plan` notification for a completed `todo_write`
/// call, when the tool arguments carry a todo list.
fn plan_notification(
    session_id: impl Into<SessionId>,
    name: &str,
    raw_input: Option<&serde_json::Value>,
) -> Option<SessionNotification> {
    if name != "todo_write" {
        return None;
    }
    let plan = plan_from_todos(raw_input)?;
    Some(SessionNotification::new(
        session_id,
        SessionUpdate::Plan(plan),
    ))
}

/// Stable plan id used for the `todo_write`-derived plan. The legacy
/// `SessionUpdate::Plan` there is only ever one plan per session, so a constant
/// id is sufficient to address it through the ID-addressed plan operations.
pub(crate) const TODO_PLAN_ID: &str = "todos";

/// Builds the ID-addressed `SessionUpdate::PlanUpdate` for a completed
/// `todo_write` call (used when the client advertises `plan` capabilities, i.e.
/// it can consume `plan_update` / `plan_removed`).
fn plan_update_notification(
    session_id: impl Into<SessionId>,
    name: &str,
    raw_input: Option<&serde_json::Value>,
) -> Option<SessionNotification> {
    if name != "todo_write" {
        return None;
    }
    let plan = plan_from_todos(raw_input)?;
    use agent_client_protocol::v1::schema::{PlanRemoved, PlanUpdate, PlanUpdateContent};
    // An empty entry list means the todo list was cleared: the ID-addressed
    // protocol removes the plan instead of rendering an empty one.
    if plan.entries.is_empty() {
        return Some(SessionNotification::new(
            session_id,
            SessionUpdate::PlanRemoved(PlanRemoved::new(TODO_PLAN_ID)),
        ));
    }
    Some(SessionNotification::new(
        session_id,
        SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::items(
            TODO_PLAN_ID,
            plan.entries,
        ))),
    ))
}

/// Parses an accumulated string as JSON if possible, else wraps it as a string
/// value. Returns `None` for empty payloads so clients never render `""`.
fn json_value_from(s: String) -> Option<serde_json::Value> {
    if s.is_empty() {
        return None;
    }
    Some(serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s)))
}

/// `Some` only for non-empty collections: ACP updates *overwrite* collections,
/// so sending an empty one would erase values already reported to the client.
pub(crate) fn non_empty<T>(v: Vec<T>) -> Option<Vec<T>> {
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Builds a `ToolCall` (creation) update.
///
/// Carries every field a client needs to render the call up front: the programmatic
/// `name`, the inferred `kind`, the arguments known so far as `raw_input` and the
/// `locations` derived from them.
pub fn tool_call_start(
    session_id: impl Into<SessionId>,
    id: String,
    name: String,
    kind: ToolKind,
    raw_input: Option<serde_json::Value>,
) -> SessionNotification {
    let title = tool_title(&name, raw_input.as_ref());
    let mut tc = ToolCall::new(id, title)
        .name(name)
        .kind(kind)
        .status(ToolCallStatus::Pending);
    if let Some(v) = raw_input {
        let locations = locations_from(&v.to_string());
        if !locations.is_empty() {
            tc = tc.locations(locations);
        }
        tc = tc.raw_input(v);
    }
    SessionNotification::new(session_id, SessionUpdate::ToolCall(tc))
}

/// Builds a `ToolCallUpdate` (progress/completion) update.
pub fn tool_call_update(
    session_id: impl Into<SessionId>,
    id: String,
    fields: ToolCallUpdateFields,
) -> SessionNotification {
    SessionNotification::new(
        session_id,
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id, fields)),
    )
}

/// Builds the `ToolCallUpdate` payload embedded in an ACP
/// `session/request_permission` request, describing the tool call whose
/// execution needs human approval.
pub(crate) fn tool_call_update_for_permission(
    id: String,
    name: &str,
    raw_input: Option<serde_json::Value>,
) -> ToolCallUpdate {
    let mut fields = ToolCallUpdateFields::new()
        .title(tool_title(name, raw_input.as_ref()))
        .kind(tool_kind_for(name))
        .status(ToolCallStatus::Pending)
        .raw_input(raw_input.clone());
    if let Some(v) = &raw_input {
        let locations = locations_from(&v.to_string());
        if !locations.is_empty() {
            fields = fields.locations(locations);
        }
    }
    ToolCallUpdate::new(id, fields)
}

/// Update fields for a tool call whose arguments are (at least partially) known:
/// streams `raw_input` plus the `locations` derived from it.
fn input_fields(name: &str, raw_input: &str) -> ToolCallUpdateFields {
    ToolCallUpdateFields::new()
        .title(title_from_json_str(name, raw_input))
        .kind(tool_kind_for(name))
        .raw_input(json_value_from(raw_input.to_string()))
        .locations(non_empty(locations_from(raw_input)))
}

/// Update fields for the terminal state of a tool call: final `status` plus the
/// arguments and the output (both as `raw_output` and as structured `content`).
///
/// When `metadata` carries ACP diffs (`acp_diffs`), matching `Diff` content is
/// appended so clients render the file change inline.
fn result_fields(
    name: &str,
    status: ToolCallStatus,
    raw_input: &str,
    raw_output: &str,
    metadata: Option<&serde_json::Value>,
) -> ToolCallUpdateFields {
    let mut content = content_from(raw_output);
    content.extend(diffs_from(metadata));
    ToolCallUpdateFields::new()
        .title(title_from_json_str(name, raw_input))
        .kind(tool_kind_for(name))
        .status(status)
        .raw_input(json_value_from(raw_input.to_string()))
        .locations(non_empty(locations_from(raw_input)))
        .raw_output(raw_output_with_files(raw_output, metadata))
        .content(non_empty(content))
}

/// Event timestamps are RFC 3339 strings; a tool's execution time is measured between two.
fn event_time_millis(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Accumulated state of a single tool call.
#[derive(Default)]
struct ToolCallAcc {
    name: String,
    input: String,
    output: String,
    /// `false` until the ACP `ToolCall` creation notification has been sent.
    created: bool,
    /// When the tool began executing (`TOOL_RESULT_START.created_at`), so the terminal update
    /// can report how long the call ran instead of leaving the client to guess.
    exec_started_ms: Option<i64>,
}

/// Stateful mapper that accumulates streamed tool-call inputs (`ToolCallDelta`)
/// and outputs (`ToolResultTextDelta`) per tool call and pushes them as ACP
/// `ToolCall` / `ToolCallUpdate` notifications.
pub struct ToolEventMapper {
    calls: HashMap<String, ToolCallAcc>,
    message_id: Option<MessageId>,
    /// Whether the client advertised plan operations. When true the
    /// `todo_write`-derived plan is sent as `plan_update` (ID-addressed);
    /// otherwise the legacy `SessionUpdate::Plan` is used.
    plan_operations: bool,
    /// Out-of-band store the agent moves a tool result's render-only payload into.
    ///
    /// A file diff carries the whole old/new content, which is far too large to ride inside the
    /// event (and every copy the transport keeps). The agent parks it here under the tool-call id
    /// and this mapper takes it while rendering the `ToolResultEnd` update.
    metadata_registry: Option<Arc<ToolMetadataRegistry>>,
}

impl Default for ToolEventMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolEventMapper {
    pub fn new() -> Self {
        Self {
            calls: HashMap::new(),
            message_id: None,
            plan_operations: false,
            metadata_registry: None,
        }
    }

    /// Takes render-only tool metadata from `registry` instead of the event.
    pub fn with_metadata_registry(mut self, registry: Arc<ToolMetadataRegistry>) -> Self {
        self.metadata_registry = Some(registry);
        self
    }

    /// Selects the ID-addressed plan operations (`plan_update`) instead of the
    /// legacy `SessionUpdate::Plan` for `todo_write`-derived plans.
    pub fn with_plan_operations(mut self, enabled: bool) -> Self {
        self.plan_operations = enabled;
        self
    }

    /// Sets the `message_id` shared by the tool calls of the current turn, so
    /// clients can associate them with the assistant message that requested them.
    pub fn with_message_id(mut self, message_id: Option<MessageId>) -> Self {
        self.message_id = message_id;
        self
    }

    /// Map one core event; returns the notifications to send, or an empty vector
    /// for pure bookkeeping events.
    ///
    /// The lifecycle sent to the client is:
    /// - `ToolCall` creation (`Pending`) as soon as the arguments are known
    /// - `ToolCallUpdate`s streaming `raw_input` / `locations` while the model
    ///   emits arguments
    /// - `ToolCallUpdate` (`InProgress`) when the tool actually starts running
    /// - `ToolCallUpdate` (`Completed` / `Failed`) with `raw_output` + `content`
    ///   (plus `Diff` content for filesystem writes, and a `Plan` update for
    ///   `todo_write`).
    pub fn map(
        &mut self,
        session_id: impl Into<SessionId> + Clone,
        ev: &AgentEvent,
    ) -> Vec<SessionNotification> {
        let sid = session_id.into();
        let data = ev.data();
        let id = data
            .fields
            .get("tool_call_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match ev.event_type() {
            // Creation is deferred until the arguments are known (normally the
            // first `ToolCallDelta`), so clients can render the parameters as
            // soon as the tool call appears instead of waiting for an update.
            AgentEventType::ToolCallStart => {
                let name = data
                    .fields
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                self.calls.entry(id).or_insert_with(|| ToolCallAcc {
                    name,
                    ..Default::default()
                });
                Vec::new()
            }
            AgentEventType::ToolCallDelta => {
                let delta = data
                    .fields
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let Some(acc) = self.calls.get_mut(&id) else {
                    return Vec::new();
                };
                if delta.is_empty() {
                    return Vec::new();
                }
                acc.input.push_str(delta);
                if !acc.created {
                    acc.created = true;
                    let name = acc.name.clone();
                    let raw_input = json_value_from(acc.input.clone());
                    return vec![tool_call_start(
                        sid,
                        id,
                        name.clone(),
                        tool_kind_for(&name),
                        raw_input,
                    )];
                }
                let (name, input) = (acc.name.clone(), acc.input.clone());
                vec![tool_call_update(sid, id, input_fields(&name, &input))]
            }
            AgentEventType::ToolCallEnd => {
                let Some(acc) = self.calls.get_mut(&id) else {
                    return Vec::new();
                };
                if !acc.created {
                    // A parameterless tool call: no delta ever arrives, so the
                    // creation notification must be sent here.
                    acc.created = true;
                    let name = acc.name.clone();
                    let kind = tool_kind_for(&name);
                    return vec![tool_call_start(sid, id, name, kind, None)];
                }
                let (name, input) = (acc.name.clone(), acc.input.clone());
                vec![tool_call_update(sid, id, input_fields(&name, &input))]
            }
            AgentEventType::ToolResultStart => {
                // The tool is actually executing now.
                let Some(acc) = self.calls.get_mut(&id) else {
                    return Vec::new();
                };
                acc.exec_started_ms = event_time_millis(&data.created_at);
                if !acc.created {
                    acc.created = true;
                    let name = acc.name.clone();
                    let kind = tool_kind_for(&name);
                    return vec![tool_call_start(sid, id, name, kind, None)];
                }
                vec![tool_call_update(
                    sid,
                    id,
                    ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
                )]
            }
            AgentEventType::ToolResultTextDelta => {
                if let Some(d) = data.fields.get("delta").and_then(|v| v.as_str()) {
                    if let Some(acc) = self.calls.get_mut(&id) {
                        acc.output.push_str(d);
                    }
                }
                Vec::new()
            }
            AgentEventType::ToolResultEnd => {
                let state = data
                    .fields
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("SUCCESS");
                let status = match state {
                    "ERROR" | "DENIED" => ToolCallStatus::Failed,
                    _ => ToolCallStatus::Completed,
                };
                // New events carry the tool metadata in `EventData::metadata`; older journal
                // entries still keep it under `fields["metadata"]` (that key collides with the
                // field of the same name and is swallowed by a JSON round trip).
                let fallback;
                let metadata = match data.fields.get("metadata") {
                    Some(value) => Some(value),
                    None if !data.metadata.is_empty() => {
                        fallback = serde_json::Value::Object(data.metadata.clone());
                        Some(&fallback)
                    }
                    // The agent parks the render-only payload out of band; take it by tool-call
                    // id so a multi-megabyte diff never travels inside the event.
                    None => match self
                        .metadata_registry
                        .as_ref()
                        .and_then(|registry| registry.take(&id))
                    {
                        Some(metadata) => {
                            fallback = serde_json::Value::Object(metadata);
                            Some(&fallback)
                        }
                        None => None,
                    },
                };
                let Some(acc) = self.calls.get_mut(&id) else {
                    return Vec::new();
                };
                let (name, input, output) =
                    (acc.name.clone(), acc.input.clone(), acc.output.clone());
                let exec_ms = acc
                    .exec_started_ms
                    .zip(event_time_millis(&data.created_at))
                    .map(|(started, ended)| (ended - started).max(0) as u64);
                let raw_input = json_value_from(input.clone());
                self.calls.remove(&id);
                let mut update = tool_call_update(
                    sid.clone(),
                    id,
                    result_fields(&name, status, &input, &output, metadata),
                );
                // v1 has no cancelled status: the flag rides in `_meta` and the v2 converter
                // turns it into `status: cancelled` (a kill is not a failure).
                let cancelled = data
                    .fields
                    .get("cancelled")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                    || metadata
                        .and_then(|metadata| metadata.get("cancelled"))
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                let mut meta = agent_client_protocol::v1::schema::Meta::new();
                if cancelled {
                    meta.insert("cancelled".to_string(), serde_json::Value::Bool(true));
                }
                // Execution time and the tool-error classification are not part of the
                // protocol; they ride in `_meta.animus` so a client can show what a tool
                // call cost on the clock and tell a bad argument from a transient failure
                // without parsing the human-readable message.
                let mut animus = serde_json::Map::new();
                if let Some(exec_ms) = exec_ms {
                    animus.insert("toolCallMs".to_string(), serde_json::json!(exec_ms));
                }
                if let Some(metadata) = metadata {
                    use agentscope_core::message::ToolErrorMetadata;
                    if let Some(kind) = metadata
                        .get(ToolErrorMetadata::ERROR_KIND)
                        .and_then(|v| v.as_str())
                    {
                        animus.insert("errorKind".to_string(), serde_json::json!(kind));
                    }
                    if let Some(scope) = metadata
                        .get(ToolErrorMetadata::ERROR_SCOPE)
                        .and_then(|v| v.as_str())
                    {
                        animus.insert("errorScope".to_string(), serde_json::json!(scope));
                    }
                    if let Some(retriable) = metadata
                        .get(ToolErrorMetadata::RETRIABLE)
                        .and_then(|v| v.as_bool())
                    {
                        animus.insert("retriable".to_string(), serde_json::json!(retriable));
                    }
                }
                if !animus.is_empty() {
                    meta.insert("animus".to_string(), serde_json::Value::Object(animus));
                }
                if !meta.is_empty() {
                    if let SessionUpdate::ToolCallUpdate(inner) = &mut update.update {
                        inner.meta = Some(meta);
                    }
                }
                let mut notifications = vec![update];
                // `todo_write` also drives the client's structured todo list: emit
                // a `Plan` update built from the tool's own arguments so clients
                // render a real todo widget rather than only the text summary.
                // Clients that advertised plan operations get the ID-addressed
                // `plan_update` form instead.
                let plan = if self.plan_operations {
                    plan_update_notification(sid, &name, raw_input.as_ref())
                } else {
                    plan_notification(sid, &name, raw_input.as_ref())
                };
                if let Some(plan) = plan {
                    notifications.push(plan);
                }
                notifications
            }
            _ => Vec::new(),
        }
    }
}

/// The [`GenerateReason`](agentscope_core::message::GenerateReason) carried by an
/// `AgentResult` event, when the reply message is decodable.
pub fn result_generate_reason(ev: &AgentEvent) -> Option<agentscope_core::message::GenerateReason> {
    let reply = ev.data().fields.get("reply")?;
    let msg: agentscope_core::message::Msg = serde_json::from_value(reply.clone()).ok()?;
    Some(msg.generate_reason())
}

/// Maps the final agent result into an ACP message chunk so that answers which
/// are *not* streamed as incremental `TextBlockDelta`s are still surfaced to the
/// client (otherwise the turn ends with `end_turn` and no visible output).
///
/// Returns `None` when the reply carries no text.
pub fn map_result_event(
    session_id: impl Into<SessionId>,
    ev: &AgentEvent,
    message_id: Option<MessageId>,
) -> Option<SessionNotification> {
    let sid = session_id.into();
    let text = result_text(ev)?;
    if text.trim().is_empty() {
        return None;
    }
    Some(message_chunk(sid, text, message_id))
}

/// The reply text an `AgentResult` event carries, when the reply is decodable.
pub fn result_text(ev: &AgentEvent) -> Option<String> {
    let reply = ev.data().fields.get("reply")?;
    let msg: agentscope_core::message::Msg = serde_json::from_value(reply.clone()).ok()?;
    Some(msg.text_content())
}

/// The incremental text a text/thinking delta event carries.
pub fn delta_text(ev: &AgentEvent) -> &str {
    ev.data()
        .fields
        .get("delta")
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// Maps a core text/thinking delta event into an ACP message/thought chunk.
pub fn map_delta_event(
    session_id: impl Into<SessionId>,
    ev: &AgentEvent,
    message_id: Option<MessageId>,
) -> Option<SessionNotification> {
    let sid = session_id.into();
    let delta = delta_text(ev);
    if delta.is_empty() {
        return None;
    }
    match ev.event_type() {
        AgentEventType::TextBlockDelta => Some(message_chunk(sid, delta.to_string(), message_id)),
        AgentEventType::ThinkingBlockDelta => {
            Some(thought_chunk(sid, delta.to_string(), message_id))
        }
        _ => None,
    }
}

/// Per-child bookkeeping for the subagent forwarding task.
///
/// Every child has its own tool-call mapper (two children running tool calls in parallel must
/// not share call ids) and its own announced/running bookkeeping, so the frames a client
/// receives per child are exactly the ones the `subagent_update` contract requires.
/// Extension metadata (`_meta`) reported on a child's `subagent_update` frames.
///
/// Every field is optional: a client that ignores `_meta` renders the card exactly as before,
/// so reporting it never changes what a frame means.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentMeta {
    /// RFC-3339 timestamp of the announcement.
    pub started_at: Option<String>,
    /// RFC-3339 timestamp of the terminal report.
    pub completed_at: Option<String>,
    /// Model id the child runs on, when the harness reports one.
    pub model: Option<String>,
    /// Role the parent assigned to the child (its registered agent id).
    pub role: Option<String>,
    /// Whether the card reports a run that stopped without an outcome and can be resumed.
    ///
    /// ACP has no `interrupted` idle reason, so the frame answers `cancelled`; this flag is the
    /// part that tells a resumable stop from a real cancellation.
    pub interrupted: Option<bool>,
    /// The prompt the child was spawned with (`_meta.prompt`), shown in the detail panel.
    pub prompt: Option<String>,
}

impl SubagentMeta {
    /// The `_meta` map for a frame, or `None` when nothing is known about this child.
    fn to_meta(&self) -> Option<agent_client_protocol::v1::schema::Meta> {
        if self.started_at.is_none()
            && self.completed_at.is_none()
            && self.model.is_none()
            && self.role.is_none()
            && self.interrupted.is_none()
            && self.prompt.is_none()
        {
            return None;
        }
        let mut meta = agent_client_protocol::v1::schema::Meta::new();
        if let Some(value) = &self.started_at {
            meta.insert("startedAt".to_string(), serde_json::json!(value));
        }
        if let Some(value) = &self.completed_at {
            meta.insert("completedAt".to_string(), serde_json::json!(value));
        }
        if let Some(value) = &self.model {
            meta.insert("model".to_string(), serde_json::json!(value));
        }
        if let Some(value) = &self.role {
            meta.insert("role".to_string(), serde_json::json!(value));
        }
        if let Some(value) = self.interrupted {
            meta.insert("interrupted".to_string(), serde_json::json!(value));
        }
        if let Some(value) = &self.prompt {
            meta.insert("prompt".to_string(), serde_json::json!(value));
        }
        Some(meta)
    }
}

/// RFC-3339 timestamp of "now", the format `_meta` timestamps use.
fn now_timestamp() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[derive(Default)]
pub struct SubagentTracker {
    mappers: HashMap<String, ToolEventMapper>,
    /// Children already announced with their title / capabilities.
    announced: HashSet<String>,
    /// Children whose last reported state was `running`.
    running: HashSet<String>,
    /// Children that streamed text during the current turn, so the final reply is not repeated.
    emitted_text: HashSet<String>,
    /// Per-child `_meta` values (start time, model, role) gathered from the announcement.
    metas: HashMap<String, SubagentMeta>,
    /// Whether the client consumes the ID-addressed `plan_update` operations.
    plan_operations: bool,
    /// Registry the child mappers take render-only tool metadata from.
    metadata_registry: Option<Arc<ToolMetadataRegistry>>,
}

impl SubagentTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mirrors the parent turn's plan form onto the children: a client that asked for
    /// `plan_update` must not get the legacy `Plan` update from a child's `todo_write`.
    pub fn with_plan_operations(mut self, enabled: bool) -> Self {
        self.plan_operations = enabled;
        self
    }

    /// Hands the registry to every child mapper, so a subagent's file diff is taken out of band
    /// the same way the parent's is.
    pub fn with_metadata_registry(mut self, registry: Arc<ToolMetadataRegistry>) -> Self {
        self.metadata_registry = Some(registry);
        self
    }
    ///
    /// It is derived from the child session id, never from the parent turn: reusing the parent
    /// turn's id would make the client merge two sessions' assistant messages.
    fn message_id(child: &str) -> Option<MessageId> {
        Some(MessageId::new(format!("sub-{child}")))
    }
}

/// Builds the announcement of a child session: title, description, cancel capability and the
/// `running` state.
///
/// This MUST reach the client before any content of that child (the client otherwise drops the
/// content: it cannot attribute it to a session it never learned about).
pub fn subagent_started(
    parent: &SessionId,
    child: &str,
    title: &str,
    description: &str,
    meta: Option<SubagentMeta>,
) -> SessionNotification {
    use agent_client_protocol::schema::MaybeUndefined;
    use agent_client_protocol::v1::schema::{
        RunningStateUpdate, SessionCancelCapabilities, StateUpdate, SubagentSessionCapabilities,
        SubagentUpdate,
    };
    // `capabilities` is sent exactly once: the schema defines it as a whole-object replacement,
    // so repeating it on every frame would re-state (and could clear) the child's capability set.
    let mut update = SubagentUpdate::new(SessionId::new(child.to_string()))
        .title(title.to_string())
        .description(description.to_string())
        .capabilities(SubagentSessionCapabilities::new().cancel(SessionCancelCapabilities::new()))
        .state(StateUpdate::Running(RunningStateUpdate::new()));
    update.meta = match meta.and_then(|meta| meta.to_meta()) {
        Some(meta) => MaybeUndefined::Value(meta),
        // Omitting `_meta` means "unchanged"; `null` would clear metadata another frame set.
        None => MaybeUndefined::Undefined,
    };
    SessionNotification::new(parent.clone(), SessionUpdate::SubagentUpdate(update))
}

/// Reports that an already announced child is running again (a follow-up `agent_send` turn).
pub fn subagent_running(parent: &SessionId, child: &str) -> SessionNotification {
    use agent_client_protocol::v1::schema::{RunningStateUpdate, StateUpdate, SubagentUpdate};
    SessionNotification::new(
        parent.clone(),
        SessionUpdate::SubagentUpdate(
            SubagentUpdate::new(SessionId::new(child.to_string()))
                .state(StateUpdate::Running(RunningStateUpdate::new())),
        ),
    )
}

/// Reports that a child is blocked on a user decision (`session/request_permission`).
///
/// Sent right before the permission request and paired with [`subagent_running`] once the
/// client answered, so a card never keeps claiming "waiting for you" after the decision.
pub fn subagent_requires_action(parent: &SessionId, child: &str) -> SessionNotification {
    use agent_client_protocol::v1::schema::{
        RequiresActionStateUpdate, StateUpdate, SubagentUpdate,
    };
    SessionNotification::new(
        parent.clone(),
        SessionUpdate::SubagentUpdate(
            SubagentUpdate::new(SessionId::new(child.to_string()))
                .state(StateUpdate::RequiresAction(RequiresActionStateUpdate::new())),
        ),
    )
}

/// The idle stop reason for a finished child turn.
///
/// `outcome` uses the vocabulary of the harness `subagent_finished` marker: `success`,
/// `error`, or `cancelled`.
pub fn stop_reason_for(outcome: &str, error: Option<&str>) -> IdleStopReason {
    match outcome {
        // ACP has no `interrupted` idle reason: the turn stopped without finishing, so it answers
        // `cancelled`. `_meta.interrupted` distinguishes the resumable case for a client that
        // renders it differently.
        "cancelled" | "interrupted" => IdleStopReason::Cancelled,
        "error" => IdleStopReason::Error(ErrorStopReason::new().error(AcpError::new(
            i32::from(ErrorCode::InternalError),
            error.unwrap_or("subagent failed").to_string(),
        ))),
        // A turn reported without an outcome ended normally.
        _ => IdleStopReason::EndTurn,
    }
}

/// Reports that a child stopped working; its session stays addressable for a later turn.
///
/// `stop_reason` distinguishes a normal end from a failure or a cancel — without it a client
/// has to guess why the card left the `running` state.
pub fn subagent_idle(
    parent: &SessionId,
    child: &str,
    stop_reason: Option<IdleStopReason>,
    meta: Option<SubagentMeta>,
) -> SessionNotification {
    use agent_client_protocol::schema::MaybeUndefined;
    use agent_client_protocol::v1::schema::{IdleStateUpdate, StateUpdate, SubagentUpdate};
    let mut idle = IdleStateUpdate::new();
    if let Some(reason) = stop_reason {
        idle = idle.stop_reason(reason);
    }
    let mut update =
        SubagentUpdate::new(SessionId::new(child.to_string())).state(StateUpdate::Idle(idle));
    update.meta = match meta.and_then(|meta| meta.to_meta()) {
        Some(meta) => MaybeUndefined::Value(meta),
        None => MaybeUndefined::Undefined,
    };
    SessionNotification::new(parent.clone(), SessionUpdate::SubagentUpdate(update))
}

/// Recognizes the `subagent_finished` marker the harness emits when a child turn ends, and
/// returns its `(outcome, error message)`.
fn subagent_finished(ev: &AgentEvent) -> Option<(String, Option<String>)> {
    if ev.event_type() != AgentEventType::Custom {
        return None;
    }
    let fields = &ev.data().fields;
    if fields.get("kind").and_then(|v| v.as_str()) != Some("subagent_finished") {
        return None;
    }
    let outcome = fields
        .get("outcome")
        .and_then(|v| v.as_str())
        .unwrap_or("success")
        .to_string();
    let error = fields
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some((outcome, error))
}

/// The lifecycle point a subagent frame marks, as far as the parent's child routing table
/// cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentState {
    /// The child is (or just became) active.
    Running,
    /// The child's turn ended; its session stays addressable for a later `agent_send`.
    Finished,
}

/// Classifies a frame from the harness's subagent channel.
pub fn subagent_state(ev: &AgentEvent) -> Option<SubagentState> {
    if ev.event_type() == AgentEventType::SubagentExposed {
        return Some(SubagentState::Running);
    }
    if subagent_finished(ev).is_some() {
        return Some(SubagentState::Finished);
    }
    match ev.event_type() {
        AgentEventType::TextBlockDelta
        | AgentEventType::ThinkingBlockDelta
        | AgentEventType::ToolCallStart
        | AgentEventType::ToolCallDelta
        | AgentEventType::ToolCallEnd
        | AgentEventType::ToolResultStart
        | AgentEventType::ToolResultTextDelta
        | AgentEventType::ToolResultEnd => Some(SubagentState::Running),
        _ => None,
    }
}

/// `OpenIDEA`'s own `session/update` kind: what the agent still runs after a turn ended.
///
/// Not part of ACP. OpenIDEA stops an agent process once its task has been idle for a few
/// minutes (its `release_when_idle`), and the only thing that holds that back is a non-empty
/// `background_tasks` set fed by this update. Subagents reach it as `subagent_update` cards,
/// which its idle release does not look at: a subagent outliving the turn it was started in
/// would therefore lose its process, and its work, a few minutes later.
pub(crate) const OPENIDEA_BACKGROUND_TASKS: &str = "openidea_background_tasks";

/// The subagents a turn left working, as [`OPENIDEA_BACKGROUND_TASKS`] reports them.
///
/// The client keeps the agent up while the reported set is non-empty and starts its idle
/// delay over when the last one finishes, so the update goes out exactly when the set
/// changes: never a repeat of an equal set, and never without the closing `[]`.
#[derive(Default)]
pub struct OpenIdeaTasks {
    running: BTreeSet<String>,
}

impl OpenIdeaTasks {
    /// Notes that `child` started working or stopped; returns the update to send when that
    /// changed the set of working subagents.
    pub fn note(&mut self, child: &str, state: SubagentState) -> Option<serde_json::Value> {
        let changed = match state {
            SubagentState::Running => self.running.insert(child.to_string()),
            SubagentState::Finished => self.running.remove(child),
        };
        changed.then(|| self.update())
    }

    /// The update reporting every working subagent as a background task of the session.
    fn update(&self) -> serde_json::Value {
        let tasks: Vec<serde_json::Value> = self
            .running
            .iter()
            .map(|child| {
                serde_json::json!({
                    "task_id": child,
                    "task_type": "subagent",
                    "description": format!("subagent {child}"),
                })
            })
            .collect();
        serde_json::json!({
            "sessionUpdate": OPENIDEA_BACKGROUND_TASKS,
            "tasks": tasks,
        })
    }
}

/// Translates one `(child, event)` frame from the harness into the `session/update`s a client
/// renders for that subagent.
///
/// The routing rule is the whole contract:
/// - `subagent_update` frames carry the **parent** session id (they belong to the parent's
///   transcript and name the child inside),
/// - the child's own content carries the **child** session id,
/// - every child content frame is preceded by a `subagent_update`, including the first one.
///
/// Returns nothing at all when the client did not advertise `subagents`: an ACP client parses
/// notifications strictly, so an unknown update variant can end the connection.
pub fn subagent_notifications(
    support: &ClientSupport,
    parent: &SessionId,
    child: &str,
    ev: &AgentEvent,
    tracker: &mut SubagentTracker,
) -> Vec<SessionNotification> {
    if !support.supports_subagents() {
        return Vec::new();
    }
    // ① The exposure announces the child (title / description / cancel capability).
    if ev.event_type() == AgentEventType::SubagentExposed {
        let fields = &ev.data().fields;
        let agent_id = fields
            .get("agentId")
            .and_then(|v| v.as_str())
            .unwrap_or(child)
            .to_string();
        let label = fields
            .get("label")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let title = label.unwrap_or_else(|| agent_id.clone());
        let meta = SubagentMeta {
            started_at: Some(now_timestamp()),
            completed_at: None,
            model: fields
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            role: fields
                .get("role")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            interrupted: None,
            prompt: fields
                .get("prompt")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        };
        tracker.metas.insert(child.to_string(), meta.clone());
        tracker.announced.insert(child.to_string());
        tracker.running.insert(child.to_string());
        return vec![subagent_started(
            parent,
            child,
            &title,
            &format!("agent: {agent_id}"),
            Some(meta),
        )];
    }
    // ② The child stopped: optional notice, then `idle` with the reason it stopped. The child
    // stays addressable for a later `agent_send` turn.
    if let Some((outcome, error)) = subagent_finished(ev) {
        let mut out = Vec::new();
        if outcome == "error" {
            if support.supports_notices() {
                out.push(notice(
                    SessionId::new(child.to_string()),
                    NoticeSeverity::Warning,
                    "Subagent failed",
                    error.clone(),
                ));
            }
        }
        tracker.running.remove(child);
        tracker.emitted_text.remove(child);
        let meta = tracker.metas.entry(child.to_string()).or_default();
        if meta.started_at.is_none() {
            // The exposure was filtered upstream (or this is an `agent_send` turn whose
            // announcement never reached us): report the window we actually observed.
            meta.started_at = Some(now_timestamp());
        }
        meta.completed_at = Some(now_timestamp());
        let meta = meta.clone();
        // The card is closed and a later `agent_send` turn announces itself from scratch, so the
        // gathered metadata (and any tool mapping) would only pile up in a long-lived session.
        tracker.metas.remove(child);
        tracker.mappers.remove(child);
        out.push(subagent_idle(
            parent,
            child,
            Some(stop_reason_for(&outcome, error.as_deref())),
            Some(meta),
        ));
        return out;
    }
    // ③ Child content. A frame for a child that is not running means a new turn started
    // (follow-up `agent_send`), or — if the exposure was filtered upstream — the very first
    // thing the client would see. Either way the announcement comes first.
    let mut out = Vec::new();
    if tracker.running.insert(child.to_string()) {
        if tracker.announced.contains(child) {
            out.push(subagent_running(parent, child));
        } else {
            tracker.announced.insert(child.to_string());
            let meta = tracker.metas.get(child).cloned();
            out.push(subagent_started(
                parent,
                child,
                child,
                "agent: (unknown)",
                meta,
            ));
        }
    }
    let sid = SessionId::new(child.to_string());
    // A model that answered without streaming produces no deltas at all: the reply only exists
    // on the result event. Emit it then (never twice: a streamed answer already reached the
    // client delta by delta).
    if ev.event_type() == AgentEventType::AgentResult {
        if tracker.emitted_text.remove(child) {
            return out;
        }
        if let Some(chunk) = map_result_event(sid, ev, SubagentTracker::message_id(child)) {
            out.push(chunk);
        }
        return out;
    }
    if let Some(chunk) = map_delta_event(sid.clone(), ev, SubagentTracker::message_id(child)) {
        tracker.emitted_text.insert(child.to_string());
        out.push(chunk);
        return out;
    }
    let plan_operations = tracker.plan_operations;
    let metadata_registry = tracker.metadata_registry.clone();
    let mapper = tracker.mappers.entry(child.to_string()).or_insert_with(|| {
        let mapper = ToolEventMapper::new()
            .with_plan_operations(plan_operations)
            .with_message_id(SubagentTracker::message_id(child));
        match metadata_registry {
            Some(registry) => mapper.with_metadata_registry(registry),
            None => mapper,
        }
    });
    out.extend(mapper.map(sid, ev));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{SessionId, SessionUpdate};
    use agentscope_core::event::{AgentEvent, EventData};
    use agentscope_core::message::Msg;

    fn sid() -> SessionId {
        SessionId::new("s1")
    }

    fn mid() -> Option<MessageId> {
        Some(MessageId::new("msg-1"))
    }

    #[test]
    fn available_commands_advertises_the_compact_shortcut() {
        let notif = available_commands(sid());
        assert_eq!(notif.session_id, sid());
        match notif.update {
            SessionUpdate::AvailableCommandsUpdate(u) => {
                assert_eq!(u.available_commands.len(), 1);
                let cmd = &u.available_commands[0];
                assert_eq!(cmd.name, "compact");
                assert!(cmd.description.to_lowercase().contains("compact"));
                assert!(cmd.input.is_none());
            }
            other => panic!("expected AvailableCommandsUpdate, got {other:?}"),
        }
    }

    #[test]
    fn text_delta_maps_to_message_chunk() {
        let mut fields = serde_json::Map::new();
        fields.insert("delta".to_string(), serde_json::json!("hello"));
        let ev = AgentEvent::with_fields(AgentEventType::TextBlockDelta, fields);
        let notif = map_delta_event(sid(), &ev, mid()).expect("maps to notification");
        assert!(matches!(notif.update, SessionUpdate::AgentMessageChunk(_)));
    }

    #[test]
    fn thinking_delta_maps_to_thought_chunk() {
        let mut fields = serde_json::Map::new();
        fields.insert("delta".to_string(), serde_json::json!("reasoning"));
        let ev = AgentEvent::with_fields(AgentEventType::ThinkingBlockDelta, fields);
        let notif = map_delta_event(sid(), &ev, mid()).expect("maps to notification");
        assert!(matches!(notif.update, SessionUpdate::AgentThoughtChunk(_)));
    }

    #[test]
    fn empty_delta_maps_to_none() {
        let ev = AgentEvent::AgentEnd(EventData::default());
        assert!(map_delta_event(sid(), &ev, mid()).is_none());
    }

    #[test]
    fn tool_call_creation_waits_for_arguments_then_carries_them() {
        let mut mapper = ToolEventMapper::new();
        let mut start = serde_json::Map::new();
        start.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        start.insert("tool_name".to_string(), serde_json::json!("read_file"));
        // Creation is deferred: nothing is sent until the arguments are known,
        // so the client can render the parameters with the tool call itself.
        assert!(mapper
            .map(
                sid(),
                &AgentEvent::with_fields(AgentEventType::ToolCallStart, start)
            )
            .is_empty());

        let mut delta = serde_json::Map::new();
        delta.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        delta.insert(
            "delta".to_string(),
            serde_json::json!("{\"path\":\"a.txt\"}"),
        );
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta),
        );
        let notif = notifs
            .first()
            .expect("creation emitted once arguments are known");
        match &notif.update {
            SessionUpdate::ToolCall(tc) => {
                assert_eq!(tc.title, "Read File");
                assert_eq!(tc.name.as_deref(), Some("read_file"));
                assert_eq!(tc.status, ToolCallStatus::Pending);
                assert_eq!(tc.raw_input, Some(serde_json::json!({"path": "a.txt"})));
                assert_eq!(
                    tc.locations.len(),
                    1,
                    "path argument must become a location"
                );
                assert_eq!(tc.locations[0].path, std::path::PathBuf::from("a.txt"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn the_model_provided_title_wins_over_the_tool_name() {
        let with_title =
            serde_json::json!({"command": "cargo test", "title": "  Run workspace tests  "});
        assert_eq!(
            tool_title("execute", Some(&with_title)),
            "Run workspace tests"
        );
        // No title argument (older calls, read_file, ...) keeps the humanized name.
        let without = serde_json::json!({"command": "cargo test"});
        assert_eq!(tool_title("execute", Some(&without)), "Execute");
        assert_eq!(tool_title("read_file", None), "Read File");
        // A partial delta is not JSON yet, so the title falls back until the
        // complete arguments arrive in the terminal update.
        assert_eq!(title_from_json_str("execute", "{\"title\":\"ca"), "Execute");
        assert_eq!(
            title_from_json_str("execute", "{\"title\":\"Build\"}"),
            "Build"
        );
        // Over-long titles are truncated to keep the card header readable.
        let long = serde_json::json!({"title": "x".repeat(80)});
        let truncated = tool_title("execute", Some(&long));
        assert_eq!(truncated.chars().count(), MAX_TOOL_TITLE_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn locations_cover_batched_file_paths_and_operations() {
        // read_file: `filePath` is a list, `offset` is 0-indexed.
        let read = locations_from(r#"{"filePath": ["/a.md", "/b.md"], "offset": 40}"#);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].path, std::path::PathBuf::from("/a.md"));
        assert_eq!(read[0].line, Some(41));

        // write_file / edit_file: paths live inside `operations`.
        let write = locations_from(
            r#"{"operations": [{"path": "/a.md", "content": "x"}, {"path": "/b.md", "content": "y"}]}"#,
        );
        let paths: Vec<String> = write
            .iter()
            .map(|l| l.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths, vec!["/a.md", "/b.md"]);
        assert!(write.iter().all(|l| l.line.is_none()));

        // Two edits on one file still render a single chip.
        let dup = locations_from(r#"{"operations": [{"path": "/a.md"}, {"path": "/a.md"}]}"#);
        assert_eq!(dup.len(), 1);

        // edit_file (file-grouped `files` map): the map keys are the paths.
        let files = locations_from(
            r#"{"files":{"/a.md":[{"old_string":"x","new_string":"y"}],"/b.md":[{"old_string":"u","new_string":"v"},{"old_string":"w","new_string":"z"}]}}"#,
        );
        let paths: Vec<String> = files
            .iter()
            .map(|l| l.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths, vec!["/a.md", "/b.md"]);
        assert!(files.iter().all(|l| l.line.is_none()));
    }

    #[test]
    fn tool_call_lifecycle_streams_input_then_output() {
        let mut mapper = ToolEventMapper::new();
        let mut fields = serde_json::Map::new();
        fields.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        fields.insert("tool_name".to_string(), serde_json::json!("read_file"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallStart, fields),
        );

        // Arguments arrive as deltas; later ones are streamed as updates.
        for chunk in [r#"{"path":"a.t"#, r#"xt","line":3}"#] {
            let mut delta = serde_json::Map::new();
            delta.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
            delta.insert("delta".to_string(), serde_json::json!(chunk));
            mapper.map(
                sid(),
                &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta),
            );
        }

        // The model finished emitting arguments: the tool has not run yet.
        let mut end = serde_json::Map::new();
        end.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallEnd, end),
        );
        let notif = notifs.first().expect("maps to tool call update");
        match &notif.update {
            SessionUpdate::ToolCallUpdate(u) => {
                assert_eq!(u.fields.title.as_deref(), Some("Read File"));
                assert_eq!(
                    u.fields.raw_input,
                    Some(serde_json::json!({"path": "a.txt", "line": 3}))
                );
                assert_eq!(u.fields.locations.as_ref().map(|l| l.len()), Some(1));
                assert!(u.fields.status.is_none(), "the tool has not started yet");
            }
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        }

        // Execution starts.
        let mut started = serde_json::Map::new();
        started.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultStart, started),
        );
        let notif = notifs.first().expect("maps to in-progress update");
        match &notif.update {
            SessionUpdate::ToolCallUpdate(u) => {
                assert_eq!(u.fields.status, Some(ToolCallStatus::InProgress));
            }
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        }

        // Output is accumulated and attached on completion, together with the
        // arguments (so the final update fully describes the call).
        let mut out = serde_json::Map::new();
        out.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        out.insert("delta".to_string(), serde_json::json!("file contents"));
        assert!(mapper
            .map(
                sid(),
                &AgentEvent::with_fields(AgentEventType::ToolResultTextDelta, out)
            )
            .is_empty());

        let mut done = serde_json::Map::new();
        done.insert("tool_call_id".to_string(), serde_json::json!("call_1"));
        done.insert("state".to_string(), serde_json::json!("SUCCESS"));
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultEnd, done),
        );
        let notif = notifs.first().expect("maps to completion update");
        match &notif.update {
            SessionUpdate::ToolCallUpdate(u) => {
                assert_eq!(u.fields.status, Some(ToolCallStatus::Completed));
                assert_eq!(
                    u.fields.raw_input,
                    Some(serde_json::json!({"path": "a.txt", "line": 3}))
                );
                assert_eq!(
                    u.fields.raw_output,
                    Some(serde_json::json!("file contents"))
                );
                assert_eq!(u.fields.content.as_ref().map(|c| c.len()), Some(1));
            }
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        }
    }

    #[test]
    fn unknown_tool_call_id_produces_no_notification() {
        // Tools hidden from the UI (`__` prefix) never emit `ToolCallStart`, so
        // their deltas / results must not create a tool call out of thin air.
        let mut mapper = ToolEventMapper::new();
        let mut delta = serde_json::Map::new();
        delta.insert("tool_call_id".to_string(), serde_json::json!("call_x"));
        delta.insert("delta".to_string(), serde_json::json!("{}"));
        assert!(mapper
            .map(
                sid(),
                &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta)
            )
            .is_empty());
    }

    #[test]
    fn tool_error_classification_rides_in_meta_animus() {
        let mut mapper = ToolEventMapper::new();
        let mut start = serde_json::Map::new();
        start.insert("tool_call_id".to_string(), serde_json::json!("call_err"));
        start.insert("tool_name".to_string(), serde_json::json!("task_list"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallStart, start),
        );
        let mut running = serde_json::Map::new();
        running.insert("tool_call_id".to_string(), serde_json::json!("call_err"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultStart, running),
        );
        let mut done = serde_json::Map::new();
        done.insert("tool_call_id".to_string(), serde_json::json!("call_err"));
        done.insert("state".to_string(), serde_json::json!("ERROR"));
        done.insert(
            "metadata".to_string(),
            serde_json::json!({
                "agentscope_error_kind": "invalid_argument",
                "agentscope_error_scope": "status_filter",
                "agentscope_retriable": false,
            }),
        );
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultEnd, done),
        );
        let u = match &notifs[0].update {
            SessionUpdate::ToolCallUpdate(u) => u,
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        };
        assert_eq!(u.fields.status, Some(ToolCallStatus::Failed));
        let animus = u
            .meta
            .as_ref()
            .and_then(|meta| meta.get("animus"))
            .expect("error classification rides in _meta.animus");
        assert_eq!(animus["errorKind"], "invalid_argument");
        assert_eq!(animus["errorScope"], "status_filter");
        assert_eq!(animus["retriable"], false);
        assert!(
            animus.get("toolCallMs").is_some(),
            "execution time still rides alongside: {animus}"
        );
    }

    #[test]
    fn edit_result_metadata_becomes_diff_content() {
        let mut mapper = ToolEventMapper::new();
        let mut start = serde_json::Map::new();
        start.insert("tool_call_id".to_string(), serde_json::json!("call_e"));
        start.insert("tool_name".to_string(), serde_json::json!("edit_file"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallStart, start),
        );
        let mut delta = serde_json::Map::new();
        delta.insert("tool_call_id".to_string(), serde_json::json!("call_e"));
        delta.insert(
            "delta".to_string(),
            serde_json::json!("{\"operations\":[{\"path\":\"a.txt\"}]}"),
        );
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta),
        );

        let mut done = serde_json::Map::new();
        done.insert("tool_call_id".to_string(), serde_json::json!("call_e"));
        done.insert("state".to_string(), serde_json::json!("SUCCESS"));
        done.insert(
            "metadata".to_string(),
            serde_json::json!({
                "acp_diffs": [{"path": "a.txt", "old_text": "old\n", "new_text": "new\n"}]
            }),
        );
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultEnd, done),
        );
        let u = match &notifs[0].update {
            SessionUpdate::ToolCallUpdate(u) => u,
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        };
        let diffs: Vec<_> = u
            .fields
            .content
            .as_ref()
            .expect("content present")
            .iter()
            .filter_map(|c| match c {
                ToolCallContent::Diff(d) => Some(d),
                _ => None,
            })
            .collect();
        assert_eq!(diffs.len(), 1, "one diff expected");
        assert_eq!(diffs[0].path, std::path::PathBuf::from("a.txt"));
        assert_eq!(diffs[0].old_text.as_deref(), Some("old\n"));
        assert_eq!(diffs[0].new_text, "new\n");

        // The same change is also reported in the patch-view shape clients read from
        // `rawOutput.metadata.files`.
        let raw = u.fields.raw_output.as_ref().expect("raw output");
        let files = raw
            .pointer("/metadata/files")
            .and_then(|value| value.as_array())
            .expect("files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["file"], "a.txt");
        assert_eq!(files[0]["status"], "modified");
        assert_eq!(files[0]["additions"], 1);
        assert_eq!(files[0]["deletions"], 1);
        assert_eq!(
            raw.pointer("/metadata/truncated"),
            Some(&serde_json::json!(false))
        );
        let patch = files[0]["patch"].as_str().expect("patch text");
        assert!(patch.ends_with("@@ -1,1 +1,1 @@\n-old\n+new\n"), "{patch}");
    }

    #[test]
    fn a_registry_payload_is_taken_while_mapping_the_result() {
        // The agent parked the diff out of band: the event carries no metadata at all, and the
        // mapper must still render the same diff (and empty the registry).
        let registry = Arc::new(ToolMetadataRegistry::default());
        registry.insert(
            "call_r",
            serde_json::json!({
                "acp_diffs": [{"path": "r.txt", "old_text": "a\n", "new_text": "b\n"}]
            })
            .as_object()
            .cloned()
            .expect("object"),
        );
        let mut mapper = ToolEventMapper::new().with_metadata_registry(Arc::clone(&registry));
        let mut start = serde_json::Map::new();
        start.insert("tool_call_id".to_string(), serde_json::json!("call_r"));
        start.insert("tool_name".to_string(), serde_json::json!("edit_file"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallStart, start),
        );
        let mut delta = serde_json::Map::new();
        delta.insert("tool_call_id".to_string(), serde_json::json!("call_r"));
        delta.insert(
            "delta".to_string(),
            serde_json::json!("{\"operations\":[{\"path\":\"r.txt\"}]}"),
        );
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta),
        );

        let mut done = serde_json::Map::new();
        done.insert("tool_call_id".to_string(), serde_json::json!("call_r"));
        done.insert("state".to_string(), serde_json::json!("SUCCESS"));
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultEnd, done),
        );
        let u = match &notifs[0].update {
            SessionUpdate::ToolCallUpdate(u) => u,
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        };
        let diffs: Vec<_> = u
            .fields
            .content
            .as_ref()
            .expect("content present")
            .iter()
            .filter_map(|c| match c {
                ToolCallContent::Diff(d) => Some(d),
                _ => None,
            })
            .collect();
        assert_eq!(diffs.len(), 1, "one diff expected");
        assert_eq!(diffs[0].new_text, "b\n");
        assert!(
            registry.is_empty(),
            "the payload must be dropped once it has been rendered"
        );
    }

    #[test]
    fn todo_write_emits_plan_update() {
        let mut mapper = ToolEventMapper::new();
        let mut start = serde_json::Map::new();
        start.insert("tool_call_id".to_string(), serde_json::json!("call_t"));
        start.insert("tool_name".to_string(), serde_json::json!("todo_write"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallStart, start),
        );
        let mut delta = serde_json::Map::new();
        delta.insert("tool_call_id".to_string(), serde_json::json!("call_t"));
        delta.insert(
            "delta".to_string(),
            serde_json::json!(
                "{\"todos\":[{\"content\":\"step one\",\"status\":\"completed\",\"priority\":\"high\"},{\"content\":\"step two\",\"status\":\"in_progress\"}]}"
            ),
        );
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta),
        );

        let mut done = serde_json::Map::new();
        done.insert("tool_call_id".to_string(), serde_json::json!("call_t"));
        done.insert("state".to_string(), serde_json::json!("SUCCESS"));
        let notifs = mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultEnd, done),
        );
        assert_eq!(notifs.len(), 2, "tool update + plan update");
        let plan = match &notifs[1].update {
            SessionUpdate::Plan(plan) => plan,
            other => panic!("expected Plan, got {other:?}"),
        };
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(plan.entries[0].content, "step one");
        assert_eq!(plan.entries[0].status, PlanEntryStatus::Completed);
        assert_eq!(plan.entries[0].priority, PlanEntryPriority::High);
        assert_eq!(plan.entries[1].status, PlanEntryStatus::InProgress);
    }

    #[test]
    fn tool_kind_inferred_from_name() {
        assert_eq!(tool_kind_for("read_file"), ToolKind::Read);
        assert_eq!(tool_kind_for("edit_file"), ToolKind::Edit);
        assert_eq!(tool_kind_for("bash"), ToolKind::Execute);
        assert_eq!(tool_kind_for("web_search"), ToolKind::Fetch);
        // Unknown tools (built-in compaction / third-party MCP tools) fall back to Other, not Edit
        assert_eq!(tool_kind_for("compact_conversation"), ToolKind::Other);
        assert_eq!(tool_kind_for("mcp_custom_tool"), ToolKind::Other);
    }

    #[test]
    fn plan_operations_use_id_addressed_update_when_enabled() {
        let mut mapper = ToolEventMapper::new().with_plan_operations(true);
        let notifs = todo_write_result(&mut mapper, "[{\"content\":\"a\",\"status\":\"pending\"}]");
        assert_eq!(notifs.len(), 2, "tool update + plan update");
        let plan = match &notifs[1].update {
            SessionUpdate::PlanUpdate(update) => update,
            other => panic!("expected PlanUpdate, got {other:?}"),
        };
        match &plan.plan {
            agent_client_protocol::v1::schema::PlanUpdateContent::Items(items) => {
                assert_eq!(items.plan_id.to_string(), TODO_PLAN_ID);
                assert_eq!(items.entries.len(), 1);
            }
            other => panic!("expected itemized plan, got {other:?}"),
        }
    }

    #[test]
    fn empty_todo_list_removes_the_id_addressed_plan() {
        let mut mapper = ToolEventMapper::new().with_plan_operations(true);
        let notifs = todo_write_result(&mut mapper, "[]");
        assert_eq!(notifs.len(), 2);
        match &notifs[1].update {
            SessionUpdate::PlanRemoved(removed) => {
                assert_eq!(removed.plan_id.to_string(), TODO_PLAN_ID);
            }
            other => panic!("expected PlanRemoved, got {other:?}"),
        }
    }

    #[test]
    fn compaction_notifications_go_in_progress_then_completed() {
        let notifs = compaction_notifications(sid(), "compaction-1", "retained summary");
        assert_eq!(notifs.len(), 3, "in_progress + summary + completed");
        use agent_client_protocol::v1::schema::CompactionStatus;
        match &notifs[0].update {
            SessionUpdate::CompactionUpdate(u) => {
                assert_eq!(u.compaction_id.to_string(), "compaction-1");
                assert_eq!(u.status, CompactionStatus::InProgress);
            }
            other => panic!("expected CompactionUpdate, got {other:?}"),
        }
        assert!(matches!(
            &notifs[1].update,
            SessionUpdate::CompactionSummaryChunk(_)
        ));
        match &notifs[2].update {
            SessionUpdate::CompactionUpdate(u) => {
                assert_eq!(u.status, CompactionStatus::Completed);
            }
            other => panic!("expected CompactionUpdate, got {other:?}"),
        }
    }

    #[test]
    fn compaction_marker_is_recognized_and_other_custom_events_are_not() {
        let mut fields = serde_json::Map::new();
        fields.insert("kind".to_string(), serde_json::json!("compaction"));
        fields.insert("agent_id".to_string(), serde_json::json!("a1"));
        fields.insert("summary".to_string(), serde_json::json!("s"));
        let ev = AgentEvent::with_fields(AgentEventType::Custom, fields);
        assert_eq!(
            compaction_marker(&ev),
            Some(("a1".to_string(), "s".to_string()))
        );

        let other = AgentEvent::with_fields(AgentEventType::Custom, serde_json::Map::new());
        assert!(compaction_marker(&other).is_none());
        assert!(compaction_marker(&AgentEvent::AgentEnd(EventData::default())).is_none());
    }

    /// Drives a `todo_write` call through the mapper and returns the completion
    /// notifications (tool update first, plan update second).
    fn todo_write_result(
        mapper: &mut ToolEventMapper,
        todos_json: &str,
    ) -> Vec<SessionNotification> {
        let mut start = serde_json::Map::new();
        start.insert("tool_call_id".to_string(), serde_json::json!("call_t"));
        start.insert("tool_name".to_string(), serde_json::json!("todo_write"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallStart, start),
        );
        let mut delta = serde_json::Map::new();
        delta.insert("tool_call_id".to_string(), serde_json::json!("call_t"));
        delta.insert(
            "delta".to_string(),
            serde_json::json!(format!("{{\"todos\":{todos_json}}}")),
        );
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolCallDelta, delta),
        );
        let mut done = serde_json::Map::new();
        done.insert("tool_call_id".to_string(), serde_json::json!("call_t"));
        done.insert("state".to_string(), serde_json::json!("SUCCESS"));
        mapper.map(
            sid(),
            &AgentEvent::with_fields(AgentEventType::ToolResultEnd, done),
        )
    }

    #[test]
    fn thought_chunk_carries_message_id() {
        let mut fields = serde_json::Map::new();
        fields.insert("delta".to_string(), serde_json::json!("reasoning"));
        let ev = AgentEvent::with_fields(AgentEventType::ThinkingBlockDelta, fields);
        let notif = map_delta_event(sid(), &ev, mid()).expect("maps to notification");
        match notif.update {
            SessionUpdate::AgentThoughtChunk(chunk) => {
                assert_eq!(chunk.message_id, mid());
            }
            _ => panic!("expected AgentThoughtChunk"),
        }
    }

    // ---- subagents (`subagent_update`, ACP `unstable_subagents`) ----

    fn parent() -> SessionId {
        SessionId::new("parent")
    }

    fn subagent_support() -> ClientSupport {
        use agent_client_protocol::v1::schema::{ClientCapabilities, SubagentCapabilities};
        let support = ClientSupport::new();
        support.set_capabilities(ClientCapabilities::new().subagents(SubagentCapabilities::new()));
        support
    }

    fn exposure(session: &str, agent_id: &str, label: Option<&str>) -> AgentEvent {
        let mut fields = serde_json::Map::new();
        fields.insert("subagentId".to_string(), serde_json::json!("agent:key:1"));
        fields.insert("agentId".to_string(), serde_json::json!(agent_id));
        fields.insert("sessionId".to_string(), serde_json::json!(session));
        if let Some(label) = label {
            fields.insert("label".to_string(), serde_json::json!(label));
        }
        AgentEvent::with_fields(AgentEventType::SubagentExposed, fields)
    }

    fn finished(outcome: &str, error: Option<&str>) -> AgentEvent {
        let mut fields = serde_json::Map::new();
        fields.insert("kind".to_string(), serde_json::json!("subagent_finished"));
        fields.insert("outcome".to_string(), serde_json::json!(outcome));
        if let Some(error) = error {
            fields.insert("error".to_string(), serde_json::json!(error));
        }
        AgentEvent::with_fields(AgentEventType::Custom, fields)
    }

    fn text_delta(text: &str) -> AgentEvent {
        let mut fields = serde_json::Map::new();
        fields.insert("delta".to_string(), serde_json::json!(text));
        AgentEvent::with_fields(AgentEventType::TextBlockDelta, fields)
    }

    #[test]
    fn the_announcement_serializes_to_the_documented_frame() {
        let notification =
            subagent_started(&parent(), "child", "探索仓库结构", "agent: explorer", None);
        let value = serde_json::to_value(&notification).expect("serializes");
        assert_eq!(
            value,
            serde_json::json!({
                "sessionId": "parent",
                "update": {
                    "sessionUpdate": "subagent_update",
                    "sessionId": "child",
                    "title": "探索仓库结构",
                    "description": "agent: explorer",
                    "capabilities": {"cancel": {}},
                    "state": {"state": "running"},
                }
            })
        );
    }

    #[test]
    fn child_content_goes_to_the_child_session_and_the_announcement_to_the_parent() {
        let support = subagent_support();
        let mut tracker = SubagentTracker::new();
        let mut frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &exposure("child", "explorer", Some("探索仓库结构")),
            &mut tracker,
        );
        frames.extend(subagent_notifications(
            &support,
            &parent(),
            "child",
            &text_delta("发现 3 个模块"),
            &mut tracker,
        ));
        assert_eq!(frames.len(), 2);
        // The outer session id is what the client routes on: the announcement belongs to the
        // parent, the child's own content to the child.
        assert_eq!(frames[0].session_id.to_string(), "parent");
        assert_eq!(frames[1].session_id.to_string(), "child");
        match (&frames[0].update, &frames[1].update) {
            (SessionUpdate::SubagentUpdate(update), SessionUpdate::AgentMessageChunk(chunk)) => {
                assert_eq!(update.session_id.to_string(), "child");
                // Never the parent turn's message id: the client would merge the two sessions.
                assert_eq!(chunk.message_id.clone(), Some(MessageId::new("sub-child")));
            }
            _ => panic!("expected subagent_update followed by agent_message_chunk"),
        }
    }

    #[test]
    fn a_child_frame_is_always_preceded_by_an_announcement() {
        // The exposure rides the parent's stream and may be filtered or delayed; a host that
        // renders the first child chunk anyway would paint into a session it never learned
        // about (the client drops it).
        let support = subagent_support();
        let mut tracker = SubagentTracker::new();
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &text_delta("hello"),
            &mut tracker,
        );
        assert_eq!(frames.len(), 2);
        assert!(matches!(frames[0].update, SessionUpdate::SubagentUpdate(_)));
        assert_eq!(frames[0].session_id.to_string(), "parent");
    }

    #[test]
    fn a_finished_child_is_reported_idle_with_a_notice_only_on_error() {
        let support = subagent_support();
        let mut tracker = subagent_tracker_with_child(&support);
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &finished("success", None),
            &mut tracker,
        );
        assert_eq!(frames.len(), 1);
        let value = serde_json::to_value(&frames[0]).expect("serializes");
        assert_eq!(value["sessionId"], "parent");
        let update = &value["update"];
        assert_eq!(update["sessionUpdate"], "subagent_update");
        assert_eq!(update["sessionId"], "child");
        assert_eq!(update["state"]["state"], "idle");
        // A child has no prompt response of its own: without the stop reason the client has to
        // guess whether the card finished, failed or was cancelled.
        assert_eq!(update["state"]["stopReason"], "end_turn");
        // The card's window: a client that reopens the session still knows how long it ran.
        assert!(
            update["_meta"]["startedAt"].is_string(),
            "the announcement's start time reaches the idle frame: {value}"
        );
        assert!(
            update["_meta"]["completedAt"].is_string(),
            "the end time is recorded on the idle frame: {value}"
        );

        // A failure explains itself first, but only when the client renders notices.
        let mut tracker = subagent_tracker_with_child(&support);
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &finished("error", Some("boom")),
            &mut tracker,
        );
        assert_eq!(frames.len(), 1, "no notice when the capability is absent");
        let value = serde_json::to_value(&frames[0]).expect("serializes");
        assert_eq!(value["update"]["state"]["stopReason"], "error");
        assert_eq!(
            value["update"]["state"]["error"]["message"], "boom",
            "the failure travels with the stop reason: {value}"
        );
    }

    #[test]
    fn a_requires_action_frame_is_paired_with_running() {
        // The pair is the contract: the client only stops claiming "working" if it can tell that
        // the child is blocked on the user, and only resumes when the answer arrives.
        let asked =
            serde_json::to_value(subagent_requires_action(&parent(), "child")).expect("serializes");
        assert_eq!(asked["sessionId"], "parent");
        assert_eq!(asked["update"]["sessionId"], "child");
        assert_eq!(asked["update"]["state"]["state"], "requires_action");
        let resumed =
            serde_json::to_value(subagent_running(&parent(), "child")).expect("serializes");
        assert_eq!(resumed["sessionId"], "parent");
        assert_eq!(resumed["update"]["sessionId"], "child");
        assert_eq!(resumed["update"]["state"]["state"], "running");
    }

    #[test]
    fn a_cancelled_child_reports_the_cancel_stop_reason() {
        // A cancelled child keeps its card addressable; the reason is what tells the client the
        // user (or a `session/cancel`) stopped it instead of the model finishing.
        let support = subagent_support();
        let mut tracker = subagent_tracker_with_child(&support);
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &finished("cancelled", None),
            &mut tracker,
        );
        assert_eq!(frames.len(), 1);
        let value = serde_json::to_value(&frames[0]).expect("serializes");
        assert_eq!(value["update"]["state"]["state"], "idle");
        assert_eq!(value["update"]["state"]["stopReason"], "cancelled");
    }

    #[test]
    fn the_announcement_reports_the_model_and_role_it_was_spawned_with() {
        // The card shows which model and role produced the work; both are only known at spawn
        // time and cannot be recovered from the child's frames.
        let support = subagent_support();
        let mut tracker = SubagentTracker::new();
        let mut fields = serde_json::Map::new();
        fields.insert("agentId".to_string(), serde_json::json!("explorer"));
        fields.insert("sessionId".to_string(), serde_json::json!("child"));
        fields.insert("model".to_string(), serde_json::json!("gpt-5"));
        fields.insert("role".to_string(), serde_json::json!("explorer"));
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &AgentEvent::with_fields(AgentEventType::SubagentExposed, fields),
            &mut tracker,
        );
        let value = serde_json::to_value(&frames[0]).expect("serializes");
        assert_eq!(value["update"]["_meta"]["model"], "gpt-5");
        assert_eq!(value["update"]["_meta"]["role"], "explorer");
    }

    #[test]
    fn a_nested_child_is_reported_under_the_session_that_spawned_it() {
        // The outer session id is the direct parent's, not the root's: a grandchild's card
        // belongs to the intermediate subagent's transcript, and the client routes on that id.
        let support = subagent_support();
        let mut tracker = SubagentTracker::new();
        let intermediate = SessionId::new("child-1");
        let frames = subagent_notifications(
            &support,
            &intermediate,
            "grandchild",
            &text_delta("nested work"),
            &mut tracker,
        );
        assert_eq!(frames.len(), 2, "announcement then content: {frames:#?}");
        assert_eq!(frames[0].session_id.to_string(), "child-1");
        assert_eq!(frames[1].session_id.to_string(), "grandchild");
        match &frames[0].update {
            SessionUpdate::SubagentUpdate(update) => {
                assert_eq!(update.session_id.to_string(), "grandchild");
            }
            _ => panic!("expected the grandchild's announcement"),
        }
    }

    #[test]
    fn nothing_is_sent_when_the_client_did_not_advertise_subagents() {
        // An ACP client parses notifications strictly: an unknown `sessionUpdate` can end the
        // connection, so an unadvertised capability must silence both frame kinds.
        let support = ClientSupport::new();
        assert!(!support.supports_subagents());
        let mut tracker = SubagentTracker::new();
        assert!(subagent_notifications(
            &support,
            &parent(),
            "child",
            &exposure("child", "explorer", None),
            &mut tracker,
        )
        .is_empty());
        assert!(subagent_notifications(
            &support,
            &parent(),
            "child",
            &text_delta("hello"),
            &mut tracker,
        )
        .is_empty());
        assert!(subagent_notifications(
            &support,
            &parent(),
            "child",
            &finished("success", None),
            &mut tracker,
        )
        .is_empty());
    }

    fn subagent_tracker_with_child(support: &ClientSupport) -> SubagentTracker {
        let mut tracker = SubagentTracker::new();
        let frames = subagent_notifications(
            support,
            &parent(),
            "child",
            &exposure("child", "explorer", Some("探索仓库结构")),
            &mut tracker,
        );
        assert_eq!(frames.len(), 1);
        tracker
    }

    #[test]
    fn a_child_that_did_not_stream_still_reaches_the_client() {
        // A provider that answers in one shot emits no delta: without the result mapping the
        // subagent panel would stay empty for its whole run.
        let support = subagent_support();
        let mut tracker = subagent_tracker_with_child(&support);
        let reply = Msg::assistant("no-delta answer");
        let mut fields = serde_json::Map::new();
        fields.insert(
            "reply".to_string(),
            serde_json::to_value(&reply).expect("reply serializes"),
        );
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &AgentEvent::with_fields(AgentEventType::AgentResult, fields),
            &mut tracker,
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].session_id.to_string(), "child");
        match &frames[0].update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                assert_eq!(chunk.message_id, Some(MessageId::new("sub-child")));
            }
            _ => panic!("expected agent_message_chunk"),
        }
    }

    #[test]
    fn a_streamed_child_answer_is_not_repeated_by_its_result() {
        let support = subagent_support();
        let mut tracker = subagent_tracker_with_child(&support);
        let streamed = subagent_notifications(
            &support,
            &parent(),
            "child",
            &text_delta("streamed"),
            &mut tracker,
        );
        assert_eq!(streamed.len(), 1);

        let reply = Msg::assistant("streamed");
        let mut fields = serde_json::Map::new();
        fields.insert(
            "reply".to_string(),
            serde_json::to_value(&reply).expect("reply serializes"),
        );
        let frames = subagent_notifications(
            &support,
            &parent(),
            "child",
            &AgentEvent::with_fields(AgentEventType::AgentResult, fields),
            &mut tracker,
        );
        assert!(frames.is_empty(), "the reply was already streamed");
    }

    #[test]
    fn openidea_background_tasks_follow_the_working_subagents() {
        let mut tasks = OpenIdeaTasks::default();
        let update = tasks
            .note("child-1", SubagentState::Running)
            .expect("a started subagent is reported");
        assert_eq!(update["sessionUpdate"], OPENIDEA_BACKGROUND_TASKS);
        let reported = update["tasks"].as_array().expect("tasks is an array");
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0]["task_id"], "child-1");

        // The client compares the whole array: repeating an equal set is pure noise.
        assert!(
            tasks.note("child-1", SubagentState::Running).is_none(),
            "a subagent already reported working is not reported again"
        );

        // A nested subagent keeps the set non-empty after its parent's turn ended.
        let update = tasks
            .note("child-2", SubagentState::Running)
            .expect("a second subagent is reported");
        assert_eq!(update["tasks"].as_array().unwrap().len(), 2);

        // The last one finishing must still be reported: without the empty array the client
        // would never release the process.
        let update = tasks
            .note("child-1", SubagentState::Finished)
            .expect("one of two finished");
        assert_eq!(update["tasks"].as_array().unwrap().len(), 1);
        let empty = tasks
            .note("child-2", SubagentState::Finished)
            .expect("the last one finished");
        assert_eq!(empty["tasks"], serde_json::json!([]));
        assert!(
            tasks.note("child-2", SubagentState::Finished).is_none(),
            "a finished subagent it never saw working changes nothing"
        );
    }
}
