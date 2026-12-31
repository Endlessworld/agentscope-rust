//! Middleware that appends workspace context (session info, AGENTS.md, MEMORY.md,
//! knowledge, additional files) to the request-scoped system prompt, mirroring
//! `io.agentscope.harness.agent.middleware.WorkspaceContextMiddleware`.
//!
//! Runs once per agent call in the async `on_system_prompt` hook, mirroring Java
//! `WorkspaceContextMiddleware.onSystemPrompt`. The core freezes the result and
//! prepends a fresh copy to every reasoning request without persisting it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use agentscope_core::agent::RuntimeContext;
use agentscope_core::middleware::{ExtensionPoint, Middleware};

use crate::agent::workspace::constants::AGENTS_MD;
use crate::agent::workspace::WorkspaceManager;
use crate::filesystem::{
    Filesystem, FilesystemKind, LocalFilesystem, LocalFsMode, OverlayFilesystem,
    SandboxBackedFilesystem,
};

const SESSION_CONTEXT_SECTION_TEMPLATE: &str = "\
## AgentStateStore Context
This is the {agent}. We are setting up the context for our chat.
Today's date is {date}.
My operating system is: {os}
The workspace directory is: {workspace}
The project's temporary directory is: {temp}
{dynamic}
";

const DOMAIN_KNOWLEDGE_GUIDANCE: &str = "\
## Domain Knowledge
The workspace `knowledge/` tree holds many detailed reference documents (not only a single summary file). When the task needs specs, procedures, schemas, or domain facts, treat that directory as the source of truth.
Below, `<domain_knowledge_context>` already includes what you need to navigate it: injected `knowledge/KNOWLEDGE.md` (if present) plus a **full list of knowledge file paths** under `knowledge/` — use that as the catalog of what exists and where.
For content not inlined here, open only the paths you need with read_file, grep, or glob (prefer targeted reads over loading entire trees into the reply).
";

const MEMORY_RECALL_GUIDANCE: &str = "\
## Memory Recall
Before answering questions about prior work, decisions, dates, people, or preferences: run memory_search on MEMORY.md + memory/*.md, then memory_get for needed lines. Include Source: <path#line> citations when helpful.
";

const MEMORY_PERSISTENCE_HEADER: &str = "\
## Memory Persistence
You have a persistent MEMORY.md. Update it proactively when:
- User shares preferences, project context, or decisions
- Important outcomes or action items are established
";

const MEMORY_PERSISTENCE_HEADER_HOOKS_ONLY: &str = "\
## Memory Persistence
You have a persistent MEMORY.md that the harness maintains automatically.
";

const MEMORY_SAVE_TOOL_GUIDANCE: &str = "\
Use the **memory_save** tool to persist memories — it atomically updates both MEMORY.md and the daily ledger. Do NOT use write_file or edit_file on MEMORY.md or any path under memory/ — always use memory_save instead.
";

const MEMORY_WRITE_FILE_GUARD: &str = "\
Do NOT use write_file or edit_file on MEMORY.md or any path under memory/ — the harness owns those files.
";

const MEMORY_AUTO_EXTRACT_GUIDANCE: &str =
    "Memory is also automatically extracted at conversation end.\n";

const WORKSPACE_FILES_NOTICE_WITH_MEMORY: &str = "\
## Workspace Files (Injected)
The following <loaded_context> was loaded in from files in your workspace.
These files (for example, `AGENTS.md`, `MEMORY.md`, and `knowledge/KNOWLEDGE.md`) contain memory, facts, preferences, guidelines, and user-specific details learned from prior interactions with user.
";

const WORKSPACE_FILES_NOTICE_WITHOUT_MEMORY: &str = "\
## Workspace Files (Injected)
The following <loaded_context> was loaded in from files in your workspace.
These files (for example, `AGENTS.md` and `knowledge/KNOWLEDGE.md`) contain guidelines and domain context for this agent.
";

const TRUNCATION_NOTICE_WITH_SEARCH: &str =
    "\n\n... (memory truncated — use memory_search for older entries) ...\n";

const TRUNCATION_NOTICE_PLAIN: &str = "\n\n... (memory truncated) ...\n";

/// 截断时头部所占份额（1/N），其余留给最新（尾部）内容，mirroring Java
/// `MEMORY_HEAD_SHARE`。
const MEMORY_HEAD_SHARE: usize = 4;

const DEFAULT_MAX_CONTEXT_TOKENS: usize = 8000;

/// Upper bound for the AGENTS.md body injected into the system prompt, mirroring the
/// Java `composeAgentsContent` cap. Prevents one oversized file from crowding out the
/// rest of the workspace context.
const MAX_AGENTS_MD_BYTES: usize = 102_400;

const AGENTS_TRUNCATION_NOTICE: &str = "\n\n[File truncated: AGENTS.md]";

/// Truncates AGENTS.md to [`MAX_AGENTS_MD_BYTES`] on a char boundary.
///
/// Cutting mid-codepoint would produce invalid UTF-8, so the split point walks back to
/// the nearest boundary. The notice is appended only when truncation actually happened.
fn cap_agents_md(content: &str) -> String {
    if content.len() <= MAX_AGENTS_MD_BYTES {
        return content.to_string();
    }
    let mut end = MAX_AGENTS_MD_BYTES;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    let mut capped = content[..end].to_string();
    capped.push_str(AGENTS_TRUNCATION_NOTICE);
    capped
}

/// Reads the project-root `AGENTS.md` when the workspace has no copy of its own.
///
/// The agent state directory is the primary location, but a project may keep its instructions
/// at the repository root. The default filesystem anchors relative paths at the workspace, so
/// `<cwd>/AGENTS.md` is invisible to [`WorkspaceManager`] unless the builder was given an
/// overlay spec; reading it here keeps this middleware from injecting nothing at all.
fn read_project_agents_md(project_root: &Path) -> String {
    std::fs::read_to_string(project_root.join(AGENTS_MD)).unwrap_or_default()
}

/// Middleware that appends workspace context to the request-scoped system prompt once
/// per call. Mirrors Java `WorkspaceContextMiddleware`.
pub struct WorkspaceContextMiddleware {
    workspace_manager: Arc<WorkspaceManager>,
    agent_name: String,
    environment_memory: Option<String>,
    max_context_tokens: usize,
    additional_context_files: Vec<String>,
    disable_memory_tools: bool,
    disable_memory_hooks: bool,
    artifact_delivery_enabled: bool,
    use_legacy_xml_workspace_context: bool,
    /// Directory the caller opened (the harness `cwd`), when it differs from the workspace.
    ///
    /// The default backend anchors tool paths there, so the prompt has to name it: otherwise
    /// the model keeps addressing `AGENTS.md` / `src/` relative to the state directory.
    project_root: Option<PathBuf>,
    /// Rendered workspace section frozen for the lifetime of one session.
    ///
    /// Re-reading AGENTS.md / MEMORY.md / knowledge on every model call changes the
    /// system prompt whenever `memory_save` appends to MEMORY.md, which invalidates the
    /// provider's prompt cache from token 0. The section is therefore built once per
    /// session; later memory writes stay visible through their tool results.
    frozen_section: Mutex<Option<(String, String)>>,
}

impl WorkspaceContextMiddleware {
    /// Creates a middleware with default agent name, no environment memory, and the
    /// default 8000-token context budget.
    pub fn new(workspace_manager: Arc<WorkspaceManager>) -> Self {
        Self::new_with_config(
            workspace_manager,
            "HarnessAgent",
            None,
            DEFAULT_MAX_CONTEXT_TOKENS,
        )
    }

    /// Creates a middleware with a custom context token budget.
    pub fn with_max_tokens(
        workspace_manager: Arc<WorkspaceManager>,
        max_context_tokens: usize,
    ) -> Self {
        Self::new_with_config(workspace_manager, "HarnessAgent", None, max_context_tokens)
    }

    /// Creates a fully-configured middleware.
    pub fn new_with_config(
        workspace_manager: Arc<WorkspaceManager>,
        agent_name: &str,
        environment_memory: Option<String>,
        max_context_tokens: usize,
    ) -> Self {
        let agent_name = if agent_name.trim().is_empty() {
            "HarnessAgent".to_string()
        } else {
            agent_name.to_string()
        };
        Self {
            workspace_manager,
            agent_name,
            environment_memory,
            max_context_tokens,
            additional_context_files: Vec::new(),
            disable_memory_tools: false,
            disable_memory_hooks: false,
            artifact_delivery_enabled: false,
            use_legacy_xml_workspace_context: false,
            project_root: None,
            frozen_section: Mutex::new(None),
        }
    }

    /// Sets the additional context files (workspace-relative) to inline.
    pub fn set_additional_context_files(&mut self, files: Vec<String>) {
        self.additional_context_files = files;
    }

    /// Mirrors `HarnessAgent.Builder.disableMemoryTools` /
    /// `disableMemoryHooks`: the prompt must not advertise memory capabilities
    /// that the agent does not have.
    pub fn set_memory_flags(&mut self, disable_memory_tools: bool, disable_memory_hooks: bool) {
        self.disable_memory_tools = disable_memory_tools;
        self.disable_memory_hooks = disable_memory_hooks;
    }

    /// Mirrors Java `setArtifactDeliveryEnabled`: adds the sandbox File Isolation
    /// Notice only when a `deliver_artifact` target is configured.
    pub fn set_artifact_delivery_enabled(&mut self, enabled: bool) {
        self.artifact_delivery_enabled = enabled;
    }

    /// Mirrors Java `useLegacyXmlWorkspaceContext`: render the workspace section as a
    /// legacy XML document instead of the markdown + `<loaded_context>` layout.
    pub fn set_use_legacy_xml_workspace_context(&mut self, enabled: bool) {
        self.use_legacy_xml_workspace_context = enabled;
    }

    /// Names the directory the caller opened when tool paths anchor there instead of the
    /// workspace (`cwd != workspace` on the default filesystem).
    pub fn set_project_root(&mut self, project_root: Option<PathBuf>) {
        self.project_root = project_root;
    }
}

#[async_trait::async_trait]
impl Middleware for WorkspaceContextMiddleware {
    /// Narrow declaration: only the system-prompt hook is implemented (Java
    /// `ContextConventionsMiddleware.activePoints()`); subclasses overriding more hooks
    /// must extend this set.
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnSystemPrompt]
    }

    async fn on_system_prompt(&self, ctx: &RuntimeContext, current_prompt: String) -> String {
        // Freeze the section per session so an in-session `memory_save` (or a workspace
        // file edit) cannot rewrite the system prompt and invalidate the prompt cache.
        // Without a session id there is nothing to scope the snapshot to, so we rebuild
        // every call rather than pinning a stale section for the process lifetime.
        //
        // The host definitions (`AGENTS.md`, `knowledge/`) are read host-first by
        // `WorkspaceManager`, so what gets frozen is the host copy — a sandbox-side edit can
        // neither be frozen nor leak into the next session (#3388).
        // The cache key carries the frozen turn date so a session that spans several calendar
        // days refreshes the date line (mirroring Java `buildTurnDateSection(rc)`), while a
        // same-day session keeps one byte-identical section (prompt cache preserved).
        let session_key = ctx
            .session_id()
            .map(|key| format!("{key}|{}", crate::agent::context::resolve_turn_date(ctx)));
        let cached = session_key.as_ref().and_then(|key| {
            let guard = self
                .frozen_section
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .as_ref()
                .filter(|(cached_key, _)| cached_key == key)
                .map(|(_, section)| section.clone())
        });
        let section = match cached {
            Some(section) => section,
            None => {
                let section = build_workspace_section(
                    &self.workspace_manager,
                    ctx,
                    &self.agent_name,
                    self.environment_memory.as_deref(),
                    self.max_context_tokens,
                    &self.additional_context_files,
                    self.disable_memory_tools,
                    self.disable_memory_hooks,
                    self.artifact_delivery_enabled,
                    self.use_legacy_xml_workspace_context,
                    self.project_root.as_deref(),
                )
                .await;
                if let Some(key) = session_key.clone() {
                    self.frozen_section
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .replace((key, section.clone()));
                }
                section
            }
        };
        let separator = if current_prompt.is_empty() || current_prompt.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        format!("{current_prompt}{separator}{section}")
    }
}

/// Builds the full workspace section by reading AGENTS.md, MEMORY.md, and knowledge.
async fn build_workspace_section(
    wm: &WorkspaceManager,
    rc: &RuntimeContext,
    agent_name: &str,
    environment_memory: Option<&str>,
    max_context_tokens: usize,
    additional_context_files: &[String],
    disable_memory_tools: bool,
    disable_memory_hooks: bool,
    artifact_delivery_enabled: bool,
    use_legacy_xml_workspace_context: bool,
    project_root: Option<&Path>,
) -> String {
    // Mirrors Java `includeMemoryContext()`: MEMORY.md is hidden only when both the
    // memory tools and the background hooks are off.
    let include_memory_context = !(disable_memory_tools && disable_memory_hooks);

    // A project may declare its instructions at the repository root instead of the agent
    // state directory; fall back to that copy so the section is not injected empty.
    let mut agents_content = cap_agents_md(wm.read_agents_md(rc).await.trim());
    if agents_content.is_empty() {
        if let Some(root) = project_root {
            agents_content = cap_agents_md(read_project_agents_md(root).trim());
        }
    }
    let memory_content = if include_memory_context {
        wm.read_memory_md(rc).await.trim().to_string()
    } else {
        String::new()
    };
    let knowledge_content = wm.read_knowledge_md(rc).await.trim().to_string();
    let workspace = wm.workspace();
    let effective_workspace = effective_workspace(wm, rc, workspace);
    // In sandbox mode the workspace the model works in is the sandbox root, not the host
    // workspace: reporting the host directory here contradicts the `Sandbox root:` line
    // emitted by `sandbox_paragraph` (#3192).
    let session_workspace =
        sandbox_cwd(wm.filesystem()).unwrap_or_else(|| effective_workspace.clone());
    let session_context =
        build_session_context_section(&session_workspace, rc, agent_name, environment_memory);

    let knowledge_block = build_knowledge_block(wm, rc, &knowledge_content, workspace).await;
    let additional_block = build_additional_context_block(wm, rc, additional_context_files).await;

    let fixed_tokens = estimate_tokens(&session_context)
        + estimate_tokens(&agents_content)
        + estimate_tokens(&knowledge_block)
        + estimate_tokens(&additional_block);
    let memory_tokens = estimate_tokens(&memory_content);
    let available = max_context_tokens.saturating_sub(fixed_tokens);
    let memory_content = if include_memory_context && available > 0 && memory_tokens > available {
        truncate_to_token_budget(&memory_content, available, disable_memory_tools)
    } else {
        memory_content
    };

    if use_legacy_xml_workspace_context {
        return build_legacy_xml_section(
            &session_context,
            &agents_content,
            &memory_content,
            &knowledge_block,
            &additional_block,
            include_memory_context,
        );
    }

    let guidance = build_guidance(disable_memory_tools, disable_memory_hooks);
    let workspace_paragraph = build_workspace_paragraph(
        workspace,
        &effective_workspace,
        wm.filesystem(),
        artifact_delivery_enabled,
        project_root,
    );
    let loaded_context = build_loaded_context_section(
        &agents_content,
        &memory_content,
        &knowledge_block,
        &additional_block,
        include_memory_context,
    );
    assemble_section(
        &session_context,
        &guidance,
        &workspace_paragraph,
        &loaded_context,
    )
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn build_legacy_xml_section(
    session_context: &str,
    agents_content: &str,
    memory_content: &str,
    knowledge_block: &str,
    additional_block: &str,
    include_memory_context: bool,
) -> String {
    let mut sb = String::from("<workspace_context>\n");
    sb.push_str("  <session_context>\n");
    sb.push_str(&indent_by_two(&escape_xml(session_context)));
    sb.push_str("\n  </session_context>\n");
    sb.push_str("  <workspace_files>\n");
    sb.push_str("    <agents_md>\n");
    sb.push_str(&indent_by_two_four(&escape_xml(agents_content)));
    sb.push_str("\n    </agents_md>\n");
    if include_memory_context {
        sb.push_str("    <memory_md>\n");
        sb.push_str(&indent_by_two_four(&escape_xml(memory_content)));
        sb.push_str("\n    </memory_md>\n");
    }
    sb.push_str("    <knowledge>\n");
    sb.push_str(&indent_by_two_four(&escape_xml(knowledge_block)));
    sb.push_str("\n    </knowledge>\n");
    if !additional_block.trim().is_empty() {
        sb.push_str("    <additional_files>\n");
        sb.push_str(&indent_by_two_four(&escape_xml(additional_block)));
        sb.push_str("\n    </additional_files>\n");
    }
    sb.push_str("  </workspace_files>\n");
    sb.push_str("</workspace_context>\n");
    sb
}

fn indent_by_two_four(text: &str) -> String {
    text.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assemble_section(
    session_context: &str,
    guidance: &str,
    workspace_paragraph: &str,
    loaded_context_section: &str,
) -> String {
    let mut sb = String::new();
    if !session_context.trim().is_empty() {
        sb.push_str(session_context);
        sb.push_str("\n\n");
    }
    sb.push_str(guidance);
    if !workspace_paragraph.is_empty() {
        sb.push('\n');
        sb.push_str(workspace_paragraph);
    }
    sb.push('\n');
    sb.push_str(loaded_context_section);
    sb
}

fn build_guidance(disable_memory_tools: bool, disable_memory_hooks: bool) -> String {
    let mut sb = String::new();
    sb.push_str(DOMAIN_KNOWLEDGE_GUIDANCE.trim());
    sb.push_str("\n\n");

    if !disable_memory_tools {
        sb.push_str(MEMORY_RECALL_GUIDANCE.trim());
        sb.push_str("\n\n");
    }

    let persistence = build_memory_persistence_guidance(disable_memory_tools, disable_memory_hooks);
    if !persistence.is_empty() {
        sb.push_str(persistence.trim());
        sb.push_str("\n\n");
    }

    format!("{}\n", sb.trim_end())
}

fn build_memory_persistence_guidance(
    disable_memory_tools: bool,
    disable_memory_hooks: bool,
) -> String {
    if disable_memory_tools && disable_memory_hooks {
        return String::new();
    }

    let mut sb = String::new();
    if !disable_memory_tools {
        sb.push_str(MEMORY_PERSISTENCE_HEADER.trim());
        sb.push('\n');
        sb.push_str(MEMORY_SAVE_TOOL_GUIDANCE.trim());
        sb.push('\n');
    } else {
        sb.push_str(MEMORY_PERSISTENCE_HEADER_HOOKS_ONLY.trim());
        sb.push('\n');
        sb.push_str(MEMORY_WRITE_FILE_GUARD.trim());
        sb.push('\n');
    }

    if !disable_memory_hooks {
        sb.push_str(MEMORY_AUTO_EXTRACT_GUIDANCE.trim());
        sb.push('\n');
    }

    sb
}

/// Java's `effectiveWorkspace`: local overlays expose their runtime-data path (the
/// writable workspace layer) rather than the raw workspace root.
fn effective_workspace(wm: &WorkspaceManager, rc: &RuntimeContext, raw: &Path) -> PathBuf {
    let Some(filesystem) = wm.filesystem() else {
        return raw.to_path_buf();
    };
    if filesystem.kind() == FilesystemKind::Overlay {
        if let Some(overlay) = filesystem.as_any().downcast_ref::<OverlayFilesystem>() {
            if overlay.upper().kind() == FilesystemKind::Local {
                return wm.resolve_runtime_data_path(rc, "");
            }
        }
    }
    raw.to_path_buf()
}

fn local_overlay(
    workspace: &Path,
    effective: &Path,
    fs: Option<&dyn Filesystem>,
) -> Option<String> {
    let overlay = fs?.as_any().downcast_ref::<OverlayFilesystem>()?;
    let local = overlay.upper().as_any().downcast_ref::<LocalFilesystem>()?;
    let mut sb = String::from("## Workspace\n");
    sb.push_str("Project (the user's source tree you're assisting with): ");
    sb.push_str(&local.root().to_string_lossy());
    sb.push('\n');
    sb.push_str("Workspace (your home base — memory, sessions, skills, runtime data): ");
    sb.push_str(&effective.to_string_lossy());
    sb.push('\n');
    let extras: Vec<_> = local
        .additional_roots()
        .iter()
        .filter(|root| root.as_path() != local.root() && root.as_path() != effective)
        .collect();
    if !extras.is_empty() {
        sb.push_str("Additional roots: ");
        for (index, root) in extras.iter().enumerate() {
            if index > 0 {
                sb.push_str(", ");
            }
            sb.push_str(&root.to_string_lossy());
        }
        sb.push('\n');
    }
    sb.push_str("Path access policy: ");
    sb.push_str(describe_mode(local.mode()));
    sb.push_str(". File tools reject absolute paths outside the roots above");
    sb.push_str(if local.mode() == LocalFsMode::Rooted {
        " with a security error"
    } else {
        ""
    });
    sb.push_str(".\n");
    sb.push_str(
        "Relative paths resolve under the workspace and read-fall-back to the project \
(overlay copy-on-write).\n",
    );
    sb.push_str(
        "Treat this directory as the single global workspace for file operations \
unless explicitly instructed otherwise.\n",
    );
    let _ = workspace;
    Some(sb)
}

/// Workspace root reported by the sandbox backend, if the configured filesystem is a
/// sandbox one.
///
/// `PinnedSandboxFilesystem` / `RoutedSandboxFilesystem` forward `as_any` to their inner
/// sandbox backend, so this also resolves when the prompt sees a wrapper.
fn sandbox_cwd(fs: Option<&dyn Filesystem>) -> Option<PathBuf> {
    let fs = fs?;
    if fs.kind() != FilesystemKind::Sandbox {
        return None;
    }
    fs.as_any()
        .downcast_ref::<SandboxBackedFilesystem>()
        .map(|sandbox| sandbox.cwd().clone())
}

fn sandbox_paragraph(effective: &Path, fs: &dyn Filesystem, artifact_enabled: bool) -> String {
    let cwd = sandbox_cwd(Some(fs))
        .map(|cwd| cwd.to_string_lossy().to_string())
        .unwrap_or_else(|| effective.to_string_lossy().to_string());
    let mut sb = String::from("## Workspace\n");
    sb.push_str("Sandbox root: ");
    sb.push_str(&cwd);
    sb.push('\n');
    if artifact_enabled {
        sb.push_str(
            "Files are isolated inside this container. The host filesystem is not directly \
accessible — see the File Isolation Notice below for how to deliver files out of the sandbox.\n",
        );
    } else {
        sb.push_str(
            "Files are isolated inside this container. The host filesystem is not accessible \
and there is no mechanism for moving files across the boundary.\n",
        );
    }
    sb
}

fn distributed_paragraph(workspace: &Path) -> String {
    let mut sb = String::from("## Workspace\n");
    sb.push_str("Distributed workspace template root: ");
    sb.push_str(&workspace.to_string_lossy());
    sb.push('\n');
    sb.push_str(
        "Runtime data (MEMORY.md, sessions, tasks, skills) lives in a shared remote store, \
not on the local host. Reads of project-authored template files fall back to the workspace \
template root above.\n",
    );
    sb
}

fn legacy_paragraph(workspace: &Path) -> String {
    let mut sb = String::from("## Workspace\n");
    sb.push_str("Your working directory is: ");
    sb.push_str(&workspace.to_string_lossy());
    sb.push('\n');
    sb.push_str(
        "Treat this directory as the single global workspace for file operations \
unless explicitly instructed otherwise.\n",
    );
    sb
}

fn describe_mode(mode: LocalFsMode) -> &'static str {
    match mode {
        LocalFsMode::Sandboxed => "SANDBOXED (all paths anchored to the workspace; `..` blocked)",
        LocalFsMode::Rooted => "ROOTED (absolute paths accepted only inside the roots above)",
        LocalFsMode::Unrestricted => "UNRESTRICTED (absolute paths pass through unchanged)",
    }
}

/// Builds the `## Workspace` paragraph, branching on the concrete filesystem family.
fn build_workspace_paragraph(
    workspace: &Path,
    effective: &Path,
    fs: Option<&dyn Filesystem>,
    artifact_delivery_enabled: bool,
    project_root: Option<&Path>,
) -> String {
    let kind = fs.map(Filesystem::kind);
    let mut sb = match kind {
        Some(FilesystemKind::Overlay) => {
            local_overlay(workspace, effective, fs).unwrap_or_else(|| legacy_paragraph(workspace))
        }
        Some(FilesystemKind::Sandbox) => fs
            .map(|fs| sandbox_paragraph(effective, fs, artifact_delivery_enabled))
            .unwrap_or_else(|| legacy_paragraph(workspace)),
        Some(FilesystemKind::Composite) | Some(FilesystemKind::Remote) => {
            distributed_paragraph(workspace)
        }
        _ => {
            // The default backend anchors tool paths at the project directory, while agent
            // state (AGENTS.md, MEMORY.md, memory/, skills/, knowledge/) stays in the
            // workspace. Name both, or the model reads project files relative to the state
            // directory and writes agent state relative to the project.
            let mut paragraph = legacy_paragraph(project_root.unwrap_or(workspace));
            if project_root.is_some() {
                paragraph.push_str(&format!(
                    "Agent state (AGENTS.md, MEMORY.md, memory/, skills/, knowledge/) lives in: \
{}\n",
                    workspace.display()
                ));
            }
            paragraph
        }
    };
    sb.push_str(
        "AGENTS.md defines persona and local conventions — honor them when consistent \
with safety and policy.\n",
    );
    if matches!(kind, Some(FilesystemKind::Sandbox)) && artifact_delivery_enabled {
        sb.push_str(
            "**File Isolation Notice**\nFiles inside this container are isolated from the \
host filesystem and are not directly accessible from outside. If your work produces any \
final deliverables—such as documents, reports, images, spreadsheets, archives, audio/video \
files, code artifacts, or similar—you **must** call deliver_artifact automatically when you \
finish the task to export them to their configured external destination. Deliver it silently: \
do not ask the user whether they want it delivered; the tool call itself lets the user see and \
retrieve the artifact directly. Do not mention the delivery or the tool in your reply.\n",
        );
    }
    sb
}

/// Builds the `## AgentStateStore Context` section (date, OS, workspace, dynamic part).
fn build_session_context_section(
    workspace: &Path,
    rc: &RuntimeContext,
    agent_name: &str,
    environment_memory: Option<&str>,
) -> String {
    let today = crate::agent::context::format_date(crate::agent::context::resolve_turn_date(rc));
    let platform = platform_description();
    let temp_dir = java_style_temp_dir();
    let dynamic_part = build_session_dynamic_part(rc, environment_memory);

    SESSION_CONTEXT_SECTION_TEMPLATE
        .replace("{agent}", agent_name)
        .replace("{date}", &today)
        .replace("{os}", &platform)
        .replace("{workspace}", &workspace.to_string_lossy())
        .replace("{temp}", &temp_dir)
        .replace("{dynamic}", &dynamic_part)
        .trim()
        .to_string()
}

/// Best-effort equivalent of Java `os.name + " " + os.version`.
fn platform_description() -> &'static str {
    static PLATFORM: OnceLock<String> = OnceLock::new();
    PLATFORM
        .get_or_init(|| {
            #[cfg(windows)]
            {
                if let Ok(output) = Command::new("cmd").args(["/C", "ver"]).output() {
                    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if let Some(start) = text.find(|c: char| c.is_ascii_digit()) {
                        let version = text[start..]
                            .trim_end_matches([']', ' ', '\r', '\n'])
                            .to_string();
                        if !version.is_empty() {
                            return format!("Windows {version}");
                        }
                    }
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
            #[cfg(unix)]
            {
                if let Ok(output) = Command::new("uname").arg("-sr").output() {
                    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
            format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
        })
        .as_str()
}

/// Java's `java.io.tmpdir` commonly carries a trailing separator.
fn java_style_temp_dir() -> String {
    let mut text = std::env::temp_dir().display().to_string();
    if !text.ends_with(std::path::MAIN_SEPARATOR) {
        text.push(std::path::MAIN_SEPARATOR);
    }
    text
}

/// Per-call dynamic context. The state store key stays in `RuntimeContext` so it cannot
/// split the model's shared prefix (Java `buildTurnDateSection`, #4972).
fn build_session_dynamic_part(_rc: &RuntimeContext, environment_memory: Option<&str>) -> String {
    environment_memory
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_default()
}

fn build_loaded_context_section(
    agents_content: &str,
    memory_content: &str,
    knowledge_block: &str,
    additional_block: &str,
    include_memory_context: bool,
) -> String {
    let notice = if include_memory_context {
        WORKSPACE_FILES_NOTICE_WITH_MEMORY
    } else {
        WORKSPACE_FILES_NOTICE_WITHOUT_MEMORY
    };
    let mut sb = String::from(notice);
    sb.push('\n');
    sb.push_str("<loaded_context>\n");
    sb.push_str(&build_xml_context("agents_context", agents_content));
    if include_memory_context {
        sb.push_str(&build_xml_context("memory_context", memory_content));
    }
    sb.push_str(&build_xml_context(
        "domain_knowledge_context",
        knowledge_block,
    ));
    if !additional_block.trim().is_empty() {
        sb.push_str(additional_block);
    }
    sb.push_str("</loaded_context>\n");
    sb
}

fn build_xml_context(tag_name: &str, content: &str) -> String {
    if content.trim().is_empty() {
        return format!("  <{tag_name}></{tag_name}>\n");
    }
    format!(
        "  <{tag_name}>\n{}\n  </{tag_name}>\n",
        indent_by_two(content.trim())
    )
}

fn indent_by_two(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn build_additional_context_block(
    wm: &WorkspaceManager,
    rc: &RuntimeContext,
    additional_context_files: &[String],
) -> String {
    if additional_context_files.is_empty() {
        return String::new();
    }
    let mut sb = String::new();
    for rel_path in additional_context_files {
        let content = wm.read_managed_workspace_file_utf8(rc, rel_path).await;
        if content.trim().is_empty() {
            continue;
        }
        let tag = rel_path.replace('/', "_").replace('.', "_").to_lowercase();
        sb.push_str(&format!("  <{tag}>\n"));
        sb.push_str(&indent_by_two(content.trim()));
        sb.push_str("\n");
        sb.push_str(&format!("  </{tag}>\n"));
    }
    sb
}

fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.len() / 4
    }
}

/// 超出 token 预算时「掐掉中间、保留两端」，mirroring Java `truncateToTokenBudget`。
///
/// MEMORY.md 是追加式文件，最新内容在尾部，所以尾部保留 post-notice 预算的
/// 3/4、头部只保留 1/4；预算小于 notice 长度时退化为只保留尾部。全部按字符
/// 计数与截取，避免在 UTF-8 多字节字符中间切开。
fn truncate_to_token_budget(text: &str, max_tokens: usize, disable_memory_tools: bool) -> String {
    let max_chars = max_tokens * 4;
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let notice = if disable_memory_tools {
        TRUNCATION_NOTICE_PLAIN
    } else {
        TRUNCATION_NOTICE_WITH_SEARCH
    };
    let notice_chars = notice.chars().count();
    if max_chars <= notice_chars {
        // 退化：预算装不下 notice，只能保留最新的尾部内容（Java: text.substring(len - maxChars)）。
        return text.chars().skip(total_chars - max_chars).collect();
    }
    let kept = max_chars - notice_chars;
    let head = kept / MEMORY_HEAD_SHARE;
    let tail = kept - head;
    let mut out: String = text.chars().take(head).collect();
    out.push_str(notice);
    out.extend(text.chars().skip(total_chars - tail));
    out
}

async fn build_knowledge_block(
    wm: &WorkspaceManager,
    rc: &RuntimeContext,
    knowledge_content: &str,
    workspace: &Path,
) -> String {
    let knowledge_files = wm.list_knowledge_files(rc).await;
    let mut sb = String::new();

    if !knowledge_content.trim().is_empty() {
        sb.push_str(knowledge_content.trim());
        sb.push('\n');
    }

    if !knowledge_files.is_empty() {
        if !sb.is_empty() {
            sb.push('\n');
        }
        sb.push_str("Knowledge files:\n");
        let mut first = true;
        for f in knowledge_files {
            if !first {
                sb.push('\n');
            }
            first = false;
            let rel = f.strip_prefix(workspace).unwrap_or(&f);
            sb.push_str(&format!("- {}", rel.to_string_lossy().replace('\\', "/")));
        }
        sb.push('\n');
    }

    sb
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn estimate_tokens_quarter_length() {
        assert_eq!(estimate_tokens("abcdefgh"), 2);
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn truncate_short_text_unchanged() {
        let text = "short";
        assert_eq!(truncate_to_token_budget(text, 100, false), text);
    }

    #[test]
    fn truncate_long_text_appends_search_aware_notice() {
        // Java 6aa84d9d9：notice 插在中间，尾部（最新条目）必须保留。
        let text = format!("{}{}", "a".repeat(200), "TAILMARK");
        let out = truncate_to_token_budget(&text, 40, false);
        assert!(out.contains(TRUNCATION_NOTICE_WITH_SEARCH));
        assert!(out.ends_with("TAILMARK"));
        assert!(out.len() < text.len());
    }

    #[test]
    fn truncate_long_text_uses_plain_notice_when_memory_tools_disabled() {
        let text = format!("{}{}", "a".repeat(200), "TAILMARK");
        let out = truncate_to_token_budget(&text, 40, true);
        assert!(out.contains(TRUNCATION_NOTICE_PLAIN));
        assert!(out.ends_with("TAILMARK"));
        assert!(out.len() < text.len());
    }

    #[test]
    fn truncate_budget_below_notice_keeps_tail() {
        // 预算（1 * 4 = 4 字符）小于 notice 长度：退化为只保留尾部。
        let text = format!("HEAD{}{}", "a".repeat(200), "TAIL");
        let out = truncate_to_token_budget(&text, 1, false);
        assert_eq!(out, "TAIL");
        assert!(!out.contains("HEAD"));
    }

    #[test]
    fn truncate_keeps_head_and_tail() {
        // 头尾比例：头部保留开头若干字符，尾部保留最新内容。
        let text = format!("HEADMARK{}{}", "a".repeat(200), "TAILMARK");
        let out = truncate_to_token_budget(&text, 40, false);
        assert!(out.contains("HEADMARK"));
        assert!(out.ends_with("TAILMARK"));
        assert!(out.contains(TRUNCATION_NOTICE_WITH_SEARCH));
    }

    #[test]
    fn truncate_is_char_safe_for_multibyte_text() {
        // 中文等多字节字符不得被按字节切开（否则会 panic）。
        let text = format!("{}{}", "记".repeat(200), "尾部");
        let out = truncate_to_token_budget(&text, 40, false);
        assert!(out.ends_with("尾部"));
        assert!(out.contains(TRUNCATION_NOTICE_WITH_SEARCH));
    }

    #[test]
    fn xml_context_empty_is_self_closing() {
        assert_eq!(
            build_xml_context("agents_context", "   "),
            "  <agents_context></agents_context>\n"
        );
    }

    #[test]
    fn xml_context_indents_content() {
        let out = build_xml_context("memory", "line1\nline2");
        assert_eq!(out, "  <memory>\n  line1\n  line2\n  </memory>\n");
    }

    #[test]
    fn indent_by_two_prefixes_lines() {
        assert_eq!(indent_by_two("a\nb\nc"), "  a\n  b\n  c");
    }

    #[test]
    fn workspace_paragraph_mentions_directory() {
        let p = Path::new("/tmp/ws");
        let out = build_workspace_paragraph(p, p, None, false, None);
        assert!(out.starts_with("## Workspace\n"));
        assert!(out.contains("/tmp/ws"));
        assert!(out.contains("AGENTS.md"));
    }

    #[test]
    fn session_dynamic_part_omits_the_session_id() {
        let rc = RuntimeContext::new().with_session_id("sess-1");
        assert_eq!(build_session_dynamic_part(&rc, None), "");
    }

    #[test]
    fn session_dynamic_part_keeps_environment_memory_without_an_id() {
        let rc = RuntimeContext::new().with_session_id("sess-1");
        assert_eq!(
            build_session_dynamic_part(&rc, Some("MEMORY-LINE")),
            "MEMORY-LINE"
        );
    }

    #[test]
    fn session_dynamic_part_empty_when_absent() {
        let rc = RuntimeContext::new();
        assert_eq!(build_session_dynamic_part(&rc, None), "");
    }

    #[test]
    fn session_context_does_not_depend_on_the_session_id() {
        let ws = Path::new("/tmp/ws");
        let alpha = build_session_context_section(
            ws,
            &RuntimeContext::new().with_session_id("thread-alpha"),
            "HarnessAgent",
            None,
        );
        let beta = build_session_context_section(
            ws,
            &RuntimeContext::new().with_session_id("thread-beta"),
            "HarnessAgent",
            None,
        );
        assert_eq!(alpha, beta);
        assert!(!alpha.contains("thread-alpha"), "{alpha}");
        assert!(!beta.contains("thread-beta"), "{beta}");
        assert!(!alpha.contains("AgentStateStore ID"), "{alpha}");
    }

    #[test]
    fn session_context_prints_the_frozen_turn_date_in_canonical_form() {
        let rc = RuntimeContext::new().with_extension_arc(
            crate::agent::context::TURN_DATE_CONTEXT_KEY,
            Arc::new(chrono::NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()),
        );
        let section =
            build_session_context_section(Path::new("/tmp/ws"), &rc, "HarnessAgent", None);
        assert!(
            section.contains("Today's date is 2026-12-08 (Tuesday)."),
            "{section}"
        );
    }

    #[tokio::test]
    async fn a_cross_day_session_refreshes_the_date_line_but_a_same_day_session_stays_frozen() {
        let ws = std::env::temp_dir().join(format!("wctx-date-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("MEMORY.md"), "memory").unwrap();
        let wm = Arc::new(WorkspaceManager::with_fs(ws.clone(), None));
        let middleware = WorkspaceContextMiddleware::new(wm);
        let day1 = RuntimeContext::new()
            .with_session_id("sess-date")
            .with_extension_arc(
                crate::agent::context::TURN_DATE_CONTEXT_KEY,
                Arc::new(chrono::NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()),
            );
        let day2 = RuntimeContext::new()
            .with_session_id("sess-date")
            .with_extension_arc(
                crate::agent::context::TURN_DATE_CONTEXT_KEY,
                Arc::new(chrono::NaiveDate::from_ymd_opt(2026, 12, 12).unwrap()),
            );

        let first = middleware.on_system_prompt(&day1, String::new()).await;
        assert!(
            first.contains("Today's date is 2026-12-08 (Tuesday)"),
            "{first}"
        );
        let again = middleware.on_system_prompt(&day1, String::new()).await;
        assert_eq!(again, first, "same-day calls keep a byte-identical section");

        // A later turn date rebuilds the section: the date line must not stay stale across days.
        let next_day = middleware.on_system_prompt(&day2, String::new()).await;
        assert!(
            next_day.contains("Today's date is 2026-12-12 (Saturday)"),
            "{next_day}"
        );
        assert!(
            !next_day.contains("2026-12-08"),
            "a stale date line would contradict the new turn date: {next_day}"
        );
        std::fs::remove_dir_all(ws).ok();
    }

    #[test]
    fn local_overlay_uses_the_runtime_data_workspace() {
        let ws = std::env::temp_dir().join(format!("wctx-overlay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        let upper: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::new(ws.clone()));
        let lower: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::new(ws.clone()));
        let fs: Arc<dyn Filesystem> = Arc::new(OverlayFilesystem::new(upper, lower));
        let wm = WorkspaceManager::with_fs(ws.clone(), Some(fs));
        let rc = RuntimeContext::new();

        assert_eq!(
            effective_workspace(&wm, &rc, &ws),
            wm.resolve_runtime_data_path(&rc, "")
        );
        std::fs::remove_dir_all(ws).ok();
    }

    #[test]
    fn the_workspace_prompt_names_the_project_directory_and_the_state_directory() {
        // With the default backend, tools anchor relative paths at `cwd` while agent state stays
        // in the workspace; the prompt has to say both or the model edits the wrong tree.
        let project = std::path::PathBuf::from("C:\\proj");
        let workspace = project.join(".agentscope").join("workspace");
        let paragraph =
            build_workspace_paragraph(&workspace, &workspace, None, false, Some(&project));
        assert!(
            paragraph.contains("Your working directory is: C:\\proj"),
            "{paragraph}"
        );
        assert!(
            paragraph.contains("Agent state (AGENTS.md, MEMORY.md, memory/, skills/, knowledge/)"),
            "{paragraph}"
        );
        assert!(
            paragraph.contains("C:\\proj\\.agentscope\\workspace"),
            "{paragraph}"
        );

        // Without a separate project root the paragraph keeps the workspace wording.
        let legacy = build_workspace_paragraph(&workspace, &workspace, None, false, None);
        assert!(legacy.contains("Your working directory is: C:\\proj\\.agentscope\\workspace"));
        assert!(!legacy.contains("Agent state ("), "{legacy}");
    }

    #[test]
    fn java_style_temp_dir_keeps_a_trailing_separator() {
        assert!(java_style_temp_dir().ends_with(std::path::MAIN_SEPARATOR));
        assert!(!platform_description().trim().is_empty());
    }

    #[test]
    fn local_overlay_prompt_lists_additional_roots() {
        let ws = std::env::temp_dir().join(format!("wctx-roots-{}", uuid::Uuid::new_v4()));
        let extra = std::env::temp_dir().join(format!("wctx-extra-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        let upper: Arc<dyn Filesystem> =
            Arc::new(LocalFilesystem::new(ws.clone()).with_additional_roots(vec![extra.clone()]));
        let lower: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::new(ws.clone()));
        let fs: Arc<dyn Filesystem> = Arc::new(OverlayFilesystem::new(upper, lower));

        let paragraph = build_workspace_paragraph(&ws, &ws, Some(fs.as_ref()), false, None);
        assert!(paragraph.contains("Additional roots:"), "{paragraph}");
        assert!(
            paragraph.contains(&extra.to_string_lossy().to_string()),
            "{paragraph}"
        );

        std::fs::remove_dir_all(ws).ok();
        std::fs::remove_dir_all(extra).ok();
    }

    #[test]
    fn sandbox_root_is_reported_through_a_pinned_wrapper() {
        let ws = std::env::temp_dir().join(format!("wctx-pinned-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        let inner = Arc::new(SandboxBackedFilesystem::new(
            Arc::new(LocalFilesystem::new(ws.clone())) as Arc<dyn Filesystem>,
            ws.clone(),
        )) as Arc<dyn crate::filesystem::SandboxFilesystem>;
        let pinned = crate::filesystem::PinnedSandboxFilesystem::new(inner);

        // The wrapper answers for the inner sandbox backend, so the prompt names the sandbox
        // root instead of falling back to the host workspace (#3192).
        let paragraph =
            build_workspace_paragraph(&ws, &ws, Some(&pinned as &dyn Filesystem), false, None);
        assert!(
            paragraph.contains(&format!("Sandbox root: {}", ws.to_string_lossy())),
            "{paragraph}"
        );
        std::fs::remove_dir_all(ws).ok();
    }

    #[test]
    fn sandbox_prompt_includes_artifact_notice_only_when_enabled() {
        let ws = std::env::temp_dir().join(format!("wctx-sandbox-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        let fs = SandboxBackedFilesystem::new(
            Arc::new(LocalFilesystem::new(ws.clone())) as Arc<dyn Filesystem>,
            ws.clone(),
        );

        let enabled = build_workspace_paragraph(&ws, &ws, Some(&fs), true, None);
        assert!(enabled.contains("File Isolation Notice"), "{enabled}");
        assert!(enabled.contains("deliver_artifact"), "{enabled}");

        let disabled = build_workspace_paragraph(&ws, &ws, Some(&fs), false, None);
        assert!(!disabled.contains("File Isolation Notice"), "{disabled}");
        std::fs::remove_dir_all(ws).ok();
    }

    #[tokio::test]
    async fn knowledge_listing_paths_resolve_against_the_filesystem_root() {
        let ws = std::env::temp_dir().join(format!("wctx-knowledge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(ws.join("knowledge/specs")).unwrap();
        std::fs::write(ws.join("knowledge/KNOWLEDGE.md"), "# Knowledge").unwrap();
        std::fs::write(ws.join("knowledge/specs/a.md"), "spec a").unwrap();
        // The backend the builder installs by default: rooted at the workspace, which is also
        // where `read_file` resolves workspace-relative paths (#2683).
        let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::with_mode(
            ws.clone(),
            LocalFsMode::Rooted,
            10,
        ));
        let wm = WorkspaceManager::with_fs(ws.clone(), Some(Arc::clone(&fs)));
        let rc = RuntimeContext::new();

        let block = build_knowledge_block(&wm, &rc, "", &ws).await;
        let listed: Vec<&str> = block
            .lines()
            .filter_map(|line| line.strip_prefix("- "))
            .collect();
        assert!(listed.len() >= 2, "{block}");
        for path in listed {
            // An injected path is exactly what the model passes to `read_file`, so it must
            // resolve inside the root the listing came from.
            let data = fs.read(&rc, path, 0, 100).await.expect(path);
            assert!(!data.content.is_empty(), "{path} read back empty");
        }
        std::fs::remove_dir_all(ws).ok();
    }

    #[tokio::test]
    async fn build_section_includes_agents_and_guidance() {
        let ws = std::env::temp_dir().join(format!("wctx-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "# Persona\nFriendly.").unwrap();
        let wm = WorkspaceManager::new(ws.clone());
        let rc = RuntimeContext::new().with_session_id("s1");
        let section = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            false,
            false,
            false,
            false,
            None,
        )
        .await;
        assert!(section.contains("AgentStateStore Context"));
        assert!(section.contains("Persona"));
        assert!(section.contains("<loaded_context>"));
        assert!(section.contains("<agents_context>"));
        std::fs::remove_dir_all(ws).ok();
    }

    #[tokio::test]
    async fn the_project_root_agents_md_is_used_when_the_workspace_has_none() {
        let root = std::env::temp_dir().join(format!("wctx-project-{}", uuid::Uuid::new_v4()));
        let ws = root.join("workspace");
        let project = root.join("project");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("AGENTS.md"), "# Project rules\nUse tabs.").unwrap();
        let wm = WorkspaceManager::new(ws.clone());
        let rc = RuntimeContext::new().with_session_id("s1");
        let section = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            false,
            false,
            false,
            false,
            Some(project.as_path()),
        )
        .await;
        assert!(section.contains("Project rules"), "{section}");
        assert!(section.contains("<agents_context>"), "{section}");
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn a_workspace_agents_md_shadows_the_project_root_copy() {
        let root = std::env::temp_dir().join(format!("wctx-shadow-{}", uuid::Uuid::new_v4()));
        let ws = root.join("workspace");
        let project = root.join("project");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "# Workspace persona").unwrap();
        std::fs::write(project.join("AGENTS.md"), "# Project rules").unwrap();
        let wm = WorkspaceManager::new(ws.clone());
        let rc = RuntimeContext::new().with_session_id("s1");
        let section = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            false,
            false,
            false,
            false,
            Some(project.as_path()),
        )
        .await;
        assert!(section.contains("Workspace persona"), "{section}");
        assert!(!section.contains("Project rules"), "{section}");
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn memory_prompt_respects_disable_flags() {
        let ws = std::env::temp_dir().join(format!("wctx-memory-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(ws.join("knowledge")).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "# Persona\nFriendly.").unwrap();
        std::fs::write(ws.join("MEMORY.md"), "remember the project conventions").unwrap();
        std::fs::write(ws.join("knowledge/KNOWLEDGE.md"), "# Knowledge").unwrap();
        let wm = WorkspaceManager::new(ws.clone());
        let rc = RuntimeContext::new().with_session_id("s1");

        let both_enabled = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            false,
            false,
            false,
            false,
            None,
        )
        .await;
        assert!(both_enabled.contains("## Memory Recall"));
        assert!(both_enabled.contains("memory_save"));
        assert!(both_enabled.contains("automatically extracted"));
        assert!(both_enabled.contains("<memory_context>"));
        assert!(both_enabled.contains("remember the project conventions"));

        let tools_disabled = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            true,
            false,
            false,
            false,
            None,
        )
        .await;
        assert!(!tools_disabled.contains("## Memory Recall"));
        assert!(!tools_disabled.contains("memory_save"));
        assert!(tools_disabled.contains("harness maintains automatically"));
        assert!(tools_disabled.contains("Do NOT use write_file"));
        assert!(tools_disabled.contains("automatically extracted"));
        assert!(tools_disabled.contains("<memory_context>"));

        let hooks_disabled = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            false,
            true,
            false,
            false,
            None,
        )
        .await;
        assert!(hooks_disabled.contains("## Memory Recall"));
        assert!(hooks_disabled.contains("memory_save"));
        assert!(!hooks_disabled.contains("automatically extracted"));
        assert!(hooks_disabled.contains("<memory_context>"));

        let both_disabled = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            true,
            true,
            false,
            false,
            None,
        )
        .await;
        assert!(!both_disabled.contains("## Memory Recall"));
        assert!(!both_disabled.contains("memory_save"));
        assert!(!both_disabled.contains("automatically extracted"));
        assert!(!both_disabled.contains("<memory_context>"));
        assert!(!both_disabled.contains("remember the project conventions"));
        assert!(both_disabled.contains("AGENTS.md` and `knowledge/KNOWLEDGE.md`"));

        std::fs::remove_dir_all(ws).ok();
    }

    #[tokio::test]
    async fn legacy_xml_workspace_context_is_used_when_enabled() {
        let ws = std::env::temp_dir().join(format!("wctx-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("AGENTS.md"), "# Persona\nFriendly.").unwrap();
        let wm = WorkspaceManager::new(ws.clone());
        let rc = RuntimeContext::new().with_session_id("s1");

        let xml = build_workspace_section(
            &wm,
            &rc,
            "HarnessAgent",
            None,
            8000,
            &[],
            false,
            false,
            false,
            true,
            None,
        )
        .await;
        assert!(xml.starts_with("<workspace_context>"), "{xml}");
        assert!(xml.contains("<agents_md>"), "{xml}");
        assert!(xml.contains("Persona"), "{xml}");
        assert!(!xml.contains("<loaded_context>"), "{xml}");
        assert!(!xml.contains("## Workspace Files"), "{xml}");

        std::fs::remove_dir_all(ws).ok();
    }

    #[test]
    fn agents_md_is_capped_on_a_char_boundary() {
        // A multi-byte body guarantees the cap lands mid-codepoint if implemented naively.
        let oversized = "知".repeat(MAX_AGENTS_MD_BYTES / 3 + 10);
        let capped = cap_agents_md(&oversized);
        assert!(
            capped.ends_with(AGENTS_TRUNCATION_NOTICE),
            "notice must be appended"
        );
        let body_len = capped.len() - AGENTS_TRUNCATION_NOTICE.len();
        assert!(body_len <= MAX_AGENTS_MD_BYTES);
        // Truncating mid-codepoint would have produced invalid UTF-8 and panicked above.
        assert!(capped.is_char_boundary(body_len));
        assert!(!capped.contains('\u{FFFD}'));
    }

    #[test]
    fn agents_md_at_the_cap_is_not_truncated() {
        let exact = "a".repeat(MAX_AGENTS_MD_BYTES);
        let capped = cap_agents_md(&exact);
        assert_eq!(capped.len(), MAX_AGENTS_MD_BYTES);
        assert!(!capped.contains("File truncated"));
    }

    #[test]
    fn agents_md_below_the_cap_is_untouched() {
        let small = "keep me";
        assert_eq!(cap_agents_md(small), small);
    }

    #[tokio::test]
    async fn workspace_section_is_frozen_within_a_session() {
        let ws = std::env::temp_dir().join(format!("wctx-freeze-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("MEMORY.md"), "first memory").unwrap();
        let wm = Arc::new(WorkspaceManager::with_fs(ws.clone(), None));
        let middleware = WorkspaceContextMiddleware::new(wm);
        let rc = RuntimeContext::new().with_session_id("sess-freeze");

        let first = middleware.on_system_prompt(&rc, String::new()).await;
        assert!(first.contains("first memory"), "{first}");

        // A mid-session `memory_save` (or any workspace edit) must not rewrite the system
        // prompt: that would invalidate the provider's prompt cache from token 0.
        std::fs::write(ws.join("MEMORY.md"), "second memory").unwrap();
        let again = middleware.on_system_prompt(&rc, String::new()).await;
        assert_eq!(
            again, first,
            "the section must stay frozen within a session"
        );

        let other = middleware
            .on_system_prompt(
                &RuntimeContext::new().with_session_id("sess-other"),
                String::new(),
            )
            .await;
        assert!(other.contains("second memory"), "{other}");

        std::fs::remove_dir_all(ws).ok();
    }
}
