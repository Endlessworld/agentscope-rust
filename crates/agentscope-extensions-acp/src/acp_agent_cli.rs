//! ACP Agent CLI — interactive coding agent client over stdio.
//!
//! Spawns `acp_harness_agent` as a subprocess and communicates via the
//! Agent Client Protocol. Provides a REPL for sending prompts and
//! receiving streaming responses with tool-call visibility.
//!
//! Usage:
//!   cargo run -p agentscope-harness --bin acp_agent_cli
//!   (or run the built acp_agent_cli.exe next to acp_harness_agent.exe)
//!
//! The agent subprocess is resolved as a sibling `acp_harness_agent.exe` next
//! to this binary, or via the `ACP_AGENT_EXE` environment variable.
//!
//! Environment variables (inherited by the agent subprocess):
//!   CODING_MODEL_ID  — model id (default: ling-3.0-flash-fin-free)
//!   OPENAI_API_KEY   — API key
//!   OPENAI_BASE_URL  — custom API base URL
//!
//! Slash commands:
//!   /model <model-id>  — switch the active model at runtime
//!   /models            — list available models (from ~/.agentscope/models.json)
//!   /quit | /exit      — exit

// Same allocator rationale as `acp_harness_agent`: a prompt allocator that returns peak memory to
// the OS is worth it on Linux/glibc, while the Windows CRT already does it (see that file).
#[cfg(all(unix, not(feature = "alloc-stats")))]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Diagnostic build (`--features alloc-stats`): replaces the platform allocator so `[mem]` lines can
// report live heap bytes -- the number that separates real data from pages the allocator kept.
#[cfg(feature = "alloc-stats")]
#[global_allocator]
static COUNTING_ALLOCATOR: agentscope_extensions_acp::mem::counting::CountingAlloc =
    agentscope_extensions_acp::mem::counting::CountingAlloc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::util::MatchDispatch;
use agent_client_protocol::v1::schema::{
    ClientCapabilities, ClientSessionCapabilities, CompactionCapabilities, CompactionStatus,
    ContentBlock, CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
    ElicitationAction, ElicitationCapabilities, ElicitationContentValue,
    ElicitationFormCapabilities, ElicitationMode, ElicitationPropertySchema, InitializeRequest,
    NoticeCapabilities, PermissionOptionKind, PlanCapabilities, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    SessionConfigKind, SessionConfigSelectOptions, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, StopReason, TextContent, ToolCallContent, ToolCallLocation,
    ToolCallStatus, ToolKind,
};
use agent_client_protocol::v1::{ActiveSession, ConnectionTo, Dispatch, SessionMessage};
use agent_client_protocol::{AcpAgent, Agent, Client, Handled, UntypedMessage};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Error)]
enum CliError {
    #[error("Failed to build agent command: {0}")]
    AgentCommand(String),
    #[error("ACP connection failed: {0}")]
    Connection(#[from] agent_client_protocol::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, CliError>;

/// Build the `AcpAgent` that spawns the harness agent as a subprocess.
///
/// The agent executable is resolved from the directory of the currently running
/// CLI binary (they are built together), and can be overridden with the
/// `ACP_AGENT_EXE` environment variable.
fn build_agent_command() -> Result<AcpAgent> {
    // 1) explicit override via env var
    if let Ok(exe) = std::env::var("ACP_AGENT_EXE") {
        if !exe.trim().is_empty() {
            return AcpAgent::from_args([exe]).map_err(|e| CliError::AgentCommand(e.to_string()));
        }
    }
    // 2) sibling executable next to this CLI binary
    let mut path = std::env::current_exe().map_err(|e| CliError::AgentCommand(e.to_string()))?;
    path.set_file_name("acp_harness_agent.exe");
    if !path.exists() {
        return Err(CliError::AgentCommand(format!(
            "agent executable not found at {} (set ACP_AGENT_EXE to override)",
            path.display()
        )));
    }
    AcpAgent::from_args([path.to_string_lossy().to_string()])
        .map_err(|e| CliError::AgentCommand(e.to_string()))
}

/// Converts a `ContentBlock` to displayable text.
fn content_to_string(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(TextContent { text, .. }) => text.clone(),
        ContentBlock::Image(_) => "[image]".into(),
        ContentBlock::Audio(_) => "[audio]".into(),
        _ => String::new(),
    }
}

const DIM: &str = "\x1b[90m"; // bright black — light gray for thinking text
const RESET: &str = "\x1b[0m";

/// Compact single-line rendering of a JSON value, truncated for display.
fn truncate_json(v: &serde_json::Value, max: usize) -> String {
    truncate_str(&v.to_string(), max)
}

/// Truncates to `max` bytes, snapping back to a UTF-8 character boundary so
/// multi-byte characters are never split.
fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push('…');
    out
}

/// Pretty status label for a tool call.
fn status_label(status: &ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::InProgress => "running",
        ToolCallStatus::Completed => "completed",
        ToolCallStatus::Failed => "failed",
        _ => "unknown",
    }
}

/// Pretty label for an ACP `ToolKind`.
fn kind_label(kind: &ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switch-mode",
        _ => "other",
    }
}

/// Per-tool-call rendering state. Streaming updates repeat the same `raw_input`
/// / `raw_output` payloads, so the last printed values are tracked to avoid
/// flooding the terminal.
#[derive(Default)]
struct ToolView {
    name: Option<String>,
    title: Option<String>,
    kind: Option<&'static str>,
    last_input: Option<String>,
    last_output: Option<String>,
    last_diff: Option<String>,
}

/// Renders an ACP `Plan` (structured todo list) into printable lines.
fn render_plan(entries: &[agent_client_protocol::v1::schema::PlanEntry]) -> Vec<String> {
    use agent_client_protocol::v1::schema::{PlanEntryPriority, PlanEntryStatus};
    if entries.is_empty() {
        return vec![format!("{DIM}[plan] cleared{RESET}")];
    }
    let open = entries
        .iter()
        .filter(|e| !matches!(e.status, PlanEntryStatus::Completed))
        .count();
    let mut lines = vec![format!("{DIM}[plan] {open} open todo(s){RESET}")];
    for e in entries {
        let marker = match e.status {
            PlanEntryStatus::Completed => "[x]",
            PlanEntryStatus::InProgress => "[~]",
            _ => "[ ]",
        };
        let prio = match e.priority {
            PlanEntryPriority::High => " (high)",
            PlanEntryPriority::Low => " (low)",
            _ => "",
        };
        lines.push(format!("{DIM}  {marker} {}{prio}{RESET}", e.content));
    }
    lines
}

/// Renders a `ToolCallContent::Diff` as a compact `diff: path (-a/+b)` summary line.
fn render_diff(diff: &agent_client_protocol::v1::schema::Diff) -> String {
    let old = diff.old_text.as_deref().unwrap_or("");
    let removed = old.lines().count();
    let added = diff.new_text.lines().count();
    format!(
        "{DIM}  diff: {} (-{removed}/+{added} lines){RESET}",
        diff.path.display()
    )
}

/// Renders a tool-call notification into the lines to print, updating the
/// per-call view. Covers every field the agent pushes: name, title, status,
/// kind, locations, raw input and output (preferring structured `content`).
fn render_tool(
    views: &mut HashMap<String, ToolView>,
    id: &str,
    name: Option<String>,
    title: Option<String>,
    kind: Option<ToolKind>,
    status: Option<ToolCallStatus>,
    locations: &[ToolCallLocation],
    content: &[ToolCallContent],
    raw_input: Option<&serde_json::Value>,
    raw_output: Option<&serde_json::Value>,
) -> Vec<String> {
    let view = views.entry(id.to_string()).or_default();
    if name.is_some() {
        view.name = name;
    }
    if title.is_some() {
        view.title = title;
    }
    let mut lines = Vec::new();
    if let Some(status) = status {
        let label = view.name.as_deref().or(view.title.as_deref()).unwrap_or(id);
        lines.push(format!("[tool] {} ({})", label, status_label(&status)));
    }
    if let Some(kind) = kind {
        let label = kind_label(&kind);
        if view.kind.is_none() {
            view.kind = Some(label);
            lines.push(format!("{DIM}  kind: {label}{RESET}"));
        }
    }
    if !locations.is_empty() {
        let paths: Vec<String> = locations
            .iter()
            .map(|l| match l.line {
                Some(line) => format!("{}:{}", l.path.display(), line),
                None => l.path.display().to_string(),
            })
            .collect();
        lines.push(format!("{DIM}  at : {}{RESET}", paths.join(", ")));
    }
    if let Some(input) = raw_input {
        let rendered = truncate_json(input, 2000);
        if view.last_input.as_deref() != Some(rendered.as_str()) {
            view.last_input = Some(rendered.clone());
            lines.push(format!("{DIM}  in : {rendered}{RESET}"));
        }
    }
    let output = content
        .iter()
        .find_map(|c| match c {
            ToolCallContent::Content(c) => {
                let text = content_to_string(&c.content);
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            }
            _ => None,
        })
        .or_else(|| raw_output.map(|v| v.to_string()));
    if let Some(output) = output {
        let rendered = truncate_str(&output, 2000);
        if view.last_output.as_deref() != Some(rendered.as_str()) {
            view.last_output = Some(rendered.clone());
            lines.push(format!("{DIM}  out: {rendered}{RESET}"));
        }
    }
    // Inline file diffs attached by write/edit tools.
    for c in content {
        if let ToolCallContent::Diff(diff) = c {
            let rendered = render_diff(diff);
            if view.last_diff.as_deref() != Some(rendered.as_str()) {
                view.last_diff = Some(rendered.clone());
                lines.push(rendered);
            }
        }
    }
    lines
}

/// Frame-paced stdout writer. Incoming chunks are queued and drained by a
/// background renderer task on a fixed timer, spreading bursty arrivals into a
/// smooth continuous stream. Text and tool markers share one ordered stream.
struct Output {
    tx: mpsc::UnboundedSender<PacedMsg>,
}

enum PacedMsg {
    Chunk(String),
    Sync(oneshot::Sender<()>),
}

const FRAME_MS: u64 = 16;
const BYTES_PER_FRAME: usize = 40;

/// Number of bytes to emit this frame, clamped to a UTF-8 character boundary so
/// multi-byte characters are never split across frames.
fn frame_cut(pending: &str) -> usize {
    let cap = pending.len().min(BYTES_PER_FRAME);
    if pending.is_char_boundary(cap) {
        cap
    } else {
        // cap fell inside a multi-byte char: step back to the previous boundary
        // (byte 0 is always a boundary, so this terminates).
        let mut idx = cap;
        while idx > 0 && !pending.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }
}

impl Output {
    fn new() -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<PacedMsg>();
        tokio::spawn(async move {
            use std::io::Write;
            let mut pending = String::new();
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(FRAME_MS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(PacedMsg::Chunk(s)) => pending.push_str(&s),
                        Some(PacedMsg::Sync(ack)) => {
                            if !pending.is_empty() {
                                let mut stdout = std::io::stdout().lock();
                                let _ = stdout.write_all(pending.as_bytes());
                                let _ = stdout.flush();
                                pending.clear();
                            }
                            let _ = ack.send(());
                        }
                        None => break,
                    },
                    _ = interval.tick() => {
                        if pending.is_empty() {
                            continue;
                        }
                        let take = frame_cut(&pending);
                        let out: String = pending.drain(..take).collect();
                        let mut stdout = std::io::stdout().lock();
                        let _ = stdout.write_all(out.as_bytes());
                        let _ = stdout.flush();
                    }
                }
            }
        });
        Self { tx }
    }

    /// Queue one chunk of streamed text (rendered on the frame timer).
    fn write(&mut self, s: &str) {
        let _ = self.tx.send(PacedMsg::Chunk(s.to_string()));
    }

    /// Queue a discrete line (e.g. a tool-call marker).
    fn line(&mut self, s: &str) {
        let _ = self.tx.send(PacedMsg::Chunk(format!("{s}\n")));
    }

    /// Drain all pending output immediately and wait until the renderer has
    /// caught up (used at turn end so the next prompt doesn't interleave).
    async fn flush(&mut self) {
        let (ack, rx) = oneshot::channel();
        let _ = self.tx.send(PacedMsg::Sync(ack));
        let _ = rx.await;
    }
}

/// Process a single session update, returning `true` if the turn ended.
///
/// `last_was_thinking` tracks whether the most recent output was thinking
/// text so that a blank line can be inserted before the next non-thinking
/// content (tool call or agent message).
async fn process_update(
    output: &mut Output,
    update: SessionMessage,
    views: &mut HashMap<String, ToolView>,
    last_was_thinking: &mut bool,
) -> Result<bool> {
    match update {
        SessionMessage::Message(message) => {
            MatchDispatch::new(message.into_raw())
                .if_notification(async |notif: SessionNotification| {
                    match notif.update {
                        SessionUpdate::AgentMessageChunk(chunk) => {
                            let text = content_to_string(&chunk.content);
                            if !text.is_empty() {
                                if *last_was_thinking {
                                    output.line("");
                                    *last_was_thinking = false;
                                }
                                output.write(&text);
                            }
                        }
                        SessionUpdate::AgentThoughtChunk(chunk) => {
                            // Thinking text rendered in light gray.
                            let text = content_to_string(&chunk.content);
                            if !text.is_empty() {
                                output.write(&format!("{DIM}{text}{RESET}"));
                                *last_was_thinking = true;
                            }
                        }
                        SessionUpdate::ToolCall(tc) => {
                            if *last_was_thinking {
                                output.line("");
                                *last_was_thinking = false;
                            }
                            for line in render_tool(
                                views,
                                &tc.tool_call_id.0,
                                tc.name.clone(),
                                Some(tc.title.clone()),
                                Some(tc.kind),
                                Some(tc.status),
                                &tc.locations,
                                &tc.content,
                                tc.raw_input.as_ref(),
                                tc.raw_output.as_ref(),
                            ) {
                                output.line(&line);
                            }
                        }
                        SessionUpdate::ToolCallUpdate(u) => {
                            if *last_was_thinking {
                                output.line("");
                                *last_was_thinking = false;
                            }
                            for line in render_tool(
                                views,
                                &u.tool_call_id.0,
                                u.fields.name.clone(),
                                u.fields.title.clone(),
                                u.fields.kind,
                                u.fields.status,
                                u.fields.locations.as_deref().unwrap_or(&[]),
                                u.fields.content.as_deref().unwrap_or(&[]),
                                u.fields.raw_input.as_ref(),
                                u.fields.raw_output.as_ref(),
                            ) {
                                output.line(&line);
                            }
                            // Failed tool calls carry their structured error classification in
                            // `_meta.animus`; show it dimmed so a client can tell a bad argument
                            // from a transient upstream failure without parsing the message.
                            if u.fields.status == Some(ToolCallStatus::Failed) {
                                if let Some(animus) =
                                    u.meta.as_ref().and_then(|meta| meta.get("animus"))
                                {
                                    if let Some(kind) =
                                        animus.get("errorKind").and_then(|v| v.as_str())
                                    {
                                        let scope = animus
                                            .get("errorScope")
                                            .and_then(|v| v.as_str())
                                            .map(|s| format!(" scope={s}"))
                                            .unwrap_or_default();
                                        let retriable = animus
                                            .get("retriable")
                                            .and_then(|v| v.as_bool())
                                            .map(|b| format!(" retriable={b}"))
                                            .unwrap_or_default();
                                        output.line(&format!(
                                            "{DIM}  error: {kind}{scope}{retriable}{RESET}"
                                        ));
                                    }
                                }
                            }
                        }
                        SessionUpdate::UsageUpdate(u) => {
                            // Context-window gauge: `used` tokens in context
                            // out of `size`. Rendered inline as a dim line.
                            if u.size > 0 {
                                let pct = (u.used as f64 / u.size as f64 * 100.0).min(100.0);
                                output.line(&format!(
                                    "{DIM}[context] {}/{} tokens ({:.1}%){RESET}",
                                    u.used, u.size, pct
                                ));
                            }
                        }
                        SessionUpdate::Plan(plan) => {
                            if *last_was_thinking {
                                output.line("");
                                *last_was_thinking = false;
                            }
                            for line in render_plan(&plan.entries) {
                                output.line(&line);
                            }
                        }
                        SessionUpdate::Notice(n) => {
                            if *last_was_thinking {
                                output.line("");
                                *last_was_thinking = false;
                            }
                            let detail = n
                                .description
                                .as_ref()
                                .map(|d| format!(": {d}"))
                                .unwrap_or_default();
                            output.line(&format!("{DIM}[notice] {}{detail}{RESET}", n.title));
                        }
                        SessionUpdate::CurrentModeUpdate(u) => {
                            output.line(&format!("{DIM}[mode] {}{RESET}", u.current_mode_id));
                        }
                        SessionUpdate::ConfigOptionUpdate(u) => {
                            for option in &u.config_options {
                                if let SessionConfigKind::Select(select) = &option.kind {
                                    let mut values = Vec::new();
                                    match &select.options {
                                        SessionConfigSelectOptions::Ungrouped(items) => {
                                            values.extend(items.iter());
                                        }
                                        SessionConfigSelectOptions::Grouped(groups) => {
                                            for group in groups {
                                                values.extend(group.options.iter());
                                            }
                                        }
                                        _ => {}
                                    }
                                    let current = values
                                        .into_iter()
                                        .find(|value| value.value == select.current_value);
                                    let current_name = current
                                        .map(|value| value.name.clone())
                                        .unwrap_or_else(|| select.current_value.to_string());
                                    let detail = current
                                        .and_then(|value| value.description.as_deref())
                                        .map(|description| format!(" — {description}"))
                                        .unwrap_or_default();
                                    output.line(&format!(
                                        "{DIM}[config] {} = {current_name}{detail}{RESET}",
                                        option.name
                                    ));
                                }
                            }
                        }
                        SessionUpdate::CompactionUpdate(u) => {
                            let status = match u.status {
                                CompactionStatus::InProgress => "in_progress",
                                CompactionStatus::Completed => "completed",
                                _ => "other",
                            };
                            output.line(&format!(
                                "{DIM}[compaction] {} ({status}){RESET}",
                                u.compaction_id
                            ));
                        }
                        SessionUpdate::CompactionSummaryChunk(chunk) => {
                            let summary = content_to_string(&chunk.content);
                            if !summary.is_empty() {
                                output.line(&format!(
                                    "{DIM}[compaction] {} summary:{RESET}",
                                    chunk.compaction_id
                                ));
                                output.write(&summary);
                                output.line("");
                            }
                        }
                        SessionUpdate::PlanUpdate(u) => {
                            if let agent_client_protocol::v1::schema::PlanUpdateContent::Items(
                                items,
                            ) = &u.plan
                            {
                                if *last_was_thinking {
                                    output.line("");
                                    *last_was_thinking = false;
                                }
                                for line in render_plan(&items.entries) {
                                    output.line(&line);
                                }
                            }
                        }
                        SessionUpdate::PlanRemoved(_) => {
                            output.line(&format!("{DIM}[plan] cleared{RESET}"));
                        }
                        _ => {}
                    }
                    Ok(())
                })
                .await
                .if_request(async |req: RequestPermissionRequest, responder| {
                    let outcome = req
                        .options
                        .iter()
                        .find(|o| {
                            matches!(
                                o.kind,
                                PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
                            )
                        })
                        .map_or(RequestPermissionOutcome::Cancelled, |opt| {
                            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                opt.option_id.clone(),
                            ))
                        });
                    responder.respond(RequestPermissionResponse::new(outcome))?;
                    Ok(())
                })
                .await
                .if_request(async |req: CreateElicitationRequest, responder| {
                    responder.respond(prompt_elicitation(&req))?;
                    Ok(())
                })
                .await
                .otherwise(async |_| Ok(()))
                .await?;
            Ok(false)
        }
        SessionMessage::PromptResponse(response) => {
            match response?.stop_reason {
                StopReason::EndTurn => {}
                StopReason::Cancelled => output.line("[Cancelled]"),
                StopReason::Refusal => output.line("[Agent refused]"),
                _ => {}
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Reads one answer line for a form field; `None` on EOF (treated as cancel).
fn read_answer(label: &str) -> Option<String> {
    eprint!("{label}: ");
    let _ = std::io::Write::flush(&mut std::io::stderr());
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(line.trim().to_string()),
        Err(_) => None,
    }
}

/// The user's answer to one form field.
enum FieldAnswer {
    Value(ElicitationContentValue),
    Skip,
    Decline,
    Cancel,
}

/// Renders an elicitation form on stderr and collects the user's answers from
/// stdin, returning the ACP response.
///
/// Runs inside the connection's `if_request` handler. During a prompt turn the
/// REPL is parked in `read_update()`, so stdin is free for the form. `/decline`
/// and `/cancel` abort; an empty line accepts the default (or skips).
fn prompt_elicitation(req: &CreateElicitationRequest) -> CreateElicitationResponse {
    let ElicitationMode::Form(form) = &req.mode else {
        // This CLI only advertises form mode.
        eprintln!("{DIM}[elicitation] unsupported mode{RESET}");
        return CreateElicitationResponse::new(ElicitationAction::Cancel);
    };

    eprintln!();
    eprintln!("[form] {}", req.message);
    if let Some(title) = &form.requested_schema.title {
        eprintln!("[form] {title}");
    }
    if let Some(description) = &form.requested_schema.description {
        eprintln!("{DIM}{description}{RESET}");
    }

    let required: Vec<&str> = form
        .requested_schema
        .required
        .as_ref()
        .map(|names| names.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut content = BTreeMap::new();
    for (name, schema) in &form.requested_schema.properties {
        match ask_property(name, schema, required.contains(&name.as_str())) {
            FieldAnswer::Value(value) => {
                content.insert(name.clone(), value);
            }
            FieldAnswer::Skip => {}
            FieldAnswer::Decline => {
                return CreateElicitationResponse::new(ElicitationAction::Decline);
            }
            FieldAnswer::Cancel => {
                return CreateElicitationResponse::new(ElicitationAction::Cancel);
            }
        }
    }

    CreateElicitationResponse::new(ElicitationAction::Accept(
        ElicitationAcceptAction::new().content(content),
    ))
}

/// Prompts for a single property, honouring its schema kind.
fn ask_property(name: &str, schema: &ElicitationPropertySchema, required: bool) -> FieldAnswer {
    let mut label = format!("{name}");
    if required {
        label.push_str(" (required)");
    }
    let mut hint = String::new();

    match schema {
        ElicitationPropertySchema::String(prop) => {
            if let Some(options) = &prop.enum_values {
                hint = format!(" [{}]", options.join(" | "));
            } else if let Some(options) = &prop.one_of {
                let rendered: Vec<&str> = options.iter().map(|o| o.title.as_str()).collect();
                hint = format!(" [{}]", rendered.join(" | "));
            }
        }
        ElicitationPropertySchema::Number(prop) => {
            hint = range_hint(prop.minimum, prop.maximum);
        }
        ElicitationPropertySchema::Integer(prop) => {
            hint = range_hint(
                prop.minimum.map(|v| v as f64),
                prop.maximum.map(|v| v as f64),
            );
        }
        ElicitationPropertySchema::Boolean(_) => hint = " [y/n]".to_string(),
        ElicitationPropertySchema::Array(_) => hint = " [comma-separated]".to_string(),
        _ => {
            // Unknown/future control: the protocol forbids rendering it as a
            // known one, so the CLI skips it.
            eprintln!("{DIM}[form] skipping unsupported field `{name}`{RESET}");
            return FieldAnswer::Skip;
        }
    }

    let Some(raw) = read_answer(&format!("{label}{hint}")) else {
        return FieldAnswer::Cancel;
    };
    match raw.as_str() {
        "/decline" => return FieldAnswer::Decline,
        "/cancel" => return FieldAnswer::Cancel,
        "" => {
            // Empty accepts the declared default, else skips.
            if let Some(value) = default_value(schema) {
                return FieldAnswer::Value(value);
            }
            if required {
                eprintln!("{DIM}[form] `{name}` is required and was left empty{RESET}");
            }
            return FieldAnswer::Skip;
        }
        _ => {}
    }

    match parse_answer(schema, &raw) {
        Some(value) => FieldAnswer::Value(value),
        None => {
            eprintln!("{DIM}[form] could not parse `{raw}` for `{name}`; skipping{RESET}");
            FieldAnswer::Skip
        }
    }
}

/// Formats a `[min..max]` hint, or an empty string when unconstrained.
fn range_hint(minimum: Option<f64>, maximum: Option<f64>) -> String {
    match (minimum, maximum) {
        (None, None) => String::new(),
        (min, max) => format!(" [{}..{}]", display_bound(min), display_bound(max)),
    }
}

fn display_bound(value: Option<f64>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "*".to_string(),
    }
}

/// Parses a raw line into the value kind the property declares.
fn parse_answer(schema: &ElicitationPropertySchema, raw: &str) -> Option<ElicitationContentValue> {
    match schema {
        ElicitationPropertySchema::String(prop) => {
            if let Some(options) = &prop.enum_values {
                if !options.iter().any(|option| option == raw) {
                    return None;
                }
            }
            if let Some(options) = &prop.one_of {
                let matched = options
                    .iter()
                    .find(|option| option.value == raw || option.title == raw)?;
                return Some(ElicitationContentValue::String(matched.value.clone()));
            }
            Some(ElicitationContentValue::String(raw.to_string()))
        }
        ElicitationPropertySchema::Number(_) => {
            Some(ElicitationContentValue::Number(raw.parse::<f64>().ok()?))
        }
        ElicitationPropertySchema::Integer(_) => {
            Some(ElicitationContentValue::Integer(raw.parse::<i64>().ok()?))
        }
        ElicitationPropertySchema::Boolean(_) => match raw.to_ascii_lowercase().as_str() {
            "y" | "yes" | "true" | "1" => Some(ElicitationContentValue::Boolean(true)),
            "n" | "no" | "false" | "0" => Some(ElicitationContentValue::Boolean(false)),
            _ => None,
        },
        ElicitationPropertySchema::Array(_) => Some(ElicitationContentValue::StringArray(
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        )),
        _ => None,
    }
}

/// The field's declared default, when present.
fn default_value(schema: &ElicitationPropertySchema) -> Option<ElicitationContentValue> {
    match schema {
        ElicitationPropertySchema::String(prop) => {
            prop.default.clone().map(ElicitationContentValue::String)
        }
        ElicitationPropertySchema::Number(prop) => {
            prop.default.map(ElicitationContentValue::Number)
        }
        ElicitationPropertySchema::Integer(prop) => {
            prop.default.map(ElicitationContentValue::Integer)
        }
        ElicitationPropertySchema::Boolean(prop) => {
            prop.default.map(ElicitationContentValue::Boolean)
        }
        ElicitationPropertySchema::Array(prop) => prop
            .default
            .clone()
            .map(ElicitationContentValue::StringArray),
        _ => None,
    }
}

/// Read a line from stdin, returning `None` on EOF.
fn read_input() -> Result<Option<String>> {
    eprint!("> ");
    std::io::Write::flush(&mut std::io::stderr())?;
    let mut input = String::new();
    match std::io::stdin().read_line(&mut input) {
        Ok(0) => Ok(None),
        Ok(_) => Ok(Some(input.trim().to_string())),
        Err(e) => Err(CliError::Io(e)),
    }
}

/// List the available models by reading `~/.agentscope/models.json` (the same
/// config file the harness agent reads at startup). Prints each provider's
/// models and marks the configured default model.
///
/// Prints a hint when the file is missing or unparseable.
fn list_models() {
    let path = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| home.join(".agentscope").join("models.json"));

    let Some(path) = path else {
        eprintln!("[model] cannot locate the model config file (HOME/USERPROFILE not set)");
        return;
    };

    let Ok(content) = std::fs::read_to_string(&path) else {
        eprintln!(
            "[model] config file not found at {} (run the harness agent once to create it)",
            path.display()
        );
        return;
    };

    let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
        eprintln!("[model] failed to parse config file at {}", path.display());
        return;
    };

    let default_model = json
        .get("default_model")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let providers = json
        .get("providers")
        .and_then(|v| v.as_object())
        .map(|m| m.iter().collect::<Vec<_>>())
        .unwrap_or_default();

    if providers.is_empty() {
        eprintln!("[model] no providers found in {}", path.display());
        return;
    }

    println!("[model] available models (default: {default_model}):");
    for (name, provider) in providers {
        // Models are grouped by wire protocol:
        // `{ "completions": [...], "messages": [...], "responses": [...] }`.
        let grouped = provider.get("models").and_then(|v| v.as_object());
        let mut printed_any = false;
        if let Some(groups) = grouped {
            for group in ["completions", "messages", "responses"] {
                let Some(models) = groups.get(group).and_then(|v| v.as_array()) else {
                    continue;
                };
                for m in models.iter().filter_map(|m| m.as_str()) {
                    if !printed_any {
                        println!("  {name}:");
                        printed_any = true;
                    }
                    let mark = if m == default_model { " *" } else { "" };
                    println!("    - {m} ({group}){mark}");
                }
            }
        }
        if !printed_any {
            println!("  {name}: (no models)");
        }
    }
}

/// Switch the session's active model via the `session/set_config_option`
/// ACP request (config id `model`).
///
/// The agent updates its `config.model` for subsequent prompts. The model id
/// must be one of the ids advertised by the agent (see the `models` list in
/// `acp_harness_agent.rs`, which ultimately comes from `~/.agentscope/models.json`).
async fn set_model(session: &ActiveSession<'static, Agent>, model: &str) -> Result<()> {
    let session_id = session.session_id().clone();
    let request = SetSessionConfigOptionRequest::new(session_id, "model", model);
    session
        .connection()
        .send_request_to(Agent, request)
        .block_task()
        .await?;
    eprintln!("[model] switched to '{model}'");
    Ok(())
}

/// Run the interactive REPL loop.
async fn run_repl(session: &mut ActiveSession<'static, Agent>) -> Result<()> {
    let mut views: HashMap<String, ToolView> = HashMap::new();
    loop {
        let input = match read_input()? {
            Some(s) if s.is_empty() => continue,
            Some(s) if s == "/quit" || s == "/exit" => break,
            Some(s) if s == "/model" || s.starts_with("/model ") => {
                let model = s.trim_start_matches("/model").trim();
                if model.is_empty() {
                    eprintln!(
                        "Usage: /model <model-id>   (e.g. /model nemotron-3.5-lightning-free)"
                    );
                    continue;
                }
                set_model(session, model).await?;
                continue;
            }
            Some(s) if s == "/models" || s == "/model?" || s == "/model-list" => {
                list_models();
                continue;
            }
            Some(s) => s,
            None => break,
        };

        session.send_prompt(input)?;

        let mut output = Output::new();
        let mut last_was_thinking = false;
        loop {
            let update = session.read_update().await?;
            if process_update(&mut output, update, &mut views, &mut last_was_thinking).await? {
                break;
            }
        }
        output.flush().await;
        println!();
    }
    Ok(())
}

fn main() -> Result<()> {
    agentscope_extensions_acp::panic_log::install("acp_agent_cli");
    agentscope_extensions_acp::mem::runtime().block_on(run())
}

async fn run() -> Result<()> {
    agentscope_extensions_acp::retention::apply_session_defaults();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    agentscope_core::model::catalog::ModelCatalog::global().spawn_background_refresh();

    let agent = build_agent_command()?;
    eprintln!("Spawning harness agent...");

    Client
        .v1()
        .on_receive_dispatch(
            async |message: Dispatch<UntypedMessage, UntypedMessage>, _cx| {
                Ok(Handled::No {
                    message,
                    retry: false,
                })
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_with(agent, |cx: ConnectionTo<Agent>| async move {
            let _init = cx
                .send_request(
                    // Advertise the client-side capabilities this CLI can consume so
                    // the agent may emit notices / compaction / plan operations
                    // instead of degrading them to plain messages.
                    InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
                        ClientCapabilities::new()
                            .session(
                                ClientSessionCapabilities::new()
                                    .notices(NoticeCapabilities::new())
                                    .compaction(CompactionCapabilities::new()),
                            )
                            .plan(PlanCapabilities::new())
                            // Advertise form elicitation so the agent may expose
                            // its `ask_user` tool (it is not registered
                            // otherwise: the protocol forbids requesting an
                            // un-advertised mode).
                            .elicitation(
                                ElicitationCapabilities::new()
                                    .form(ElicitationFormCapabilities::new()),
                            ),
                    ),
                )
                .block_task()
                .await?;

            let mut session = match std::env::var("ACP_SESSION_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
            {
                // Restore an existing session by id: `session/load` replays
                // history, `session/resume` continues without replay. Both are
                // only valid when the agent advertised the matching capability;
                // the CLI passes the id explicitly, so it trusts the caller.
                Some(id) => {
                    let cwd = PathBuf::from(".");
                    if std::env::var("ACP_SESSION_REPLAY").is_ok() {
                        let session = cx
                            .load_session(id, cwd)
                            .block_task()
                            .start_session()
                            .await?
                            .session;
                        eprintln!("[session] restored via session/load");
                        session
                    } else {
                        let session = cx
                            .resume_session(id, cwd)
                            .block_task()
                            .start_session()
                            .await?
                            .session;
                        eprintln!("[session] restored via session/resume");
                        session
                    }
                }
                None => {
                    cx.build_session(PathBuf::from("."))
                        .block_task()
                        .start_session()
                        .await?
                        .session
                }
            };

            eprintln!("Connected! Type your prompts below. (Ctrl-D or /quit to exit)\n");

            run_repl(&mut session)
                .await
                .map_err(agent_client_protocol::Error::into_internal_error)?;

            Ok(())
        })
        .await?;

    eprintln!("\nSession ended.");
    Ok(())
}
