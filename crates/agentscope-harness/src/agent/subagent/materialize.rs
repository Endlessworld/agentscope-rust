//! Builder-side materialisation of subagent declarations into executable leaf
//! agents, mirroring `HarnessAgentBuilderSupport.buildDeclaredFactory` /
//! `buildGeneralPurposeFactory` / `allowlistedInheritedToolkit` /
//! `deriveChildSessionId`.
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use agentscope_core::agent::{CallableAgent, RuntimeContext};
use agentscope_core::middleware::MiddlewareChain;
use agentscope_core::model::{GenerateOptions, Model};
use agentscope_core::state::AgentStateStore;
use agentscope_core::tool::Toolkit;

use super::{SubagentDeclaration, SubagentFactory, SubagentSessionRepair, SubagentWorkspaceMode};
use crate::agent::memory::compaction::CompactionConfig;
use crate::agent::memory::{MemoryConfig, ToolResultEvictionConfig};
use crate::agent::skill::SkillFilter;
use crate::agent::HarnessAgent;

/// Subagent context section injected into every subagent's system prompt.
/// Establishes identity, rules, output format and prohibited behaviours for a leaf
/// worker (mirrors Java `HarnessAgentBuilderSupport.SUBAGENT_CONTEXT_SECTION`).
pub const SUBAGENT_CONTEXT_SECTION: &str = "# Subagent Context

You are a **subagent** spawned by the main agent for a specific task.

## Your Role
- Complete the assigned task. That's your entire purpose.
- You are NOT the main agent. Don't try to be.

## Rules
1. **Stay focused** — Do your assigned task, nothing else
2. **Complete the task** — Your final message will be automatically reported to the main agent
3. **Don't initiate** — No heartbeats, no proactive actions, no side quests
4. **Be ephemeral** — You may be terminated after task completion. That's fine.
5. **Recover from truncated tool output** — If you see `[truncated: output exceeded context limit]`, re-read only what you need using smaller chunks (read with offset/limit, or targeted grep/head/tail) instead of full re-reads

## Output Format
When complete, your final response should include:
- What you accomplished or found
- Any relevant details the main agent should know
- Keep it concise but informative

## What You DON'T Do
- NO user conversations (that's the main agent's job)
- NO spawning further subagents — you are a leaf worker
- NO pretending to be the main agent
- Return plain text results; let the main agent deliver them to the user";

/// Appends [`SUBAGENT_CONTEXT_SECTION`] to `base`; a blank base yields the section alone.
pub fn build_subagent_sys_prompt(base: &str) -> String {
    let base = base.trim_end();
    if base.is_empty() {
        SUBAGENT_CONTEXT_SECTION.to_string()
    } else {
        format!("{base}\n\n{SUBAGENT_CONTEXT_SECTION}")
    }
}

/// Copy of the parent toolkit narrowed to `allow`; an empty allowlist inherits
/// every tool (mirrors Java `allowlistedInheritedToolkit`).
pub fn allowlisted_inherited_toolkit(parent: &Toolkit, allow: &[String]) -> Toolkit {
    let toolkit = parent.copy();
    if allow.is_empty() {
        return toolkit;
    }
    let mut dropped = Vec::new();
    for name in toolkit.tool_names() {
        if !allow.iter().any(|a| a == &name) {
            toolkit.remove_tool(&name);
            dropped.push(name);
        }
    }
    // A declared allowlist that names a tool the parent does not have (or that drops almost
    // everything) used to be silent: the child then ran without the tools and nothing said why.
    if !dropped.is_empty() {
        tracing::warn!(
            dropped = ?dropped,
            allow = ?allow,
            "subagent declaration allowlist dropped inherited tools"
        );
    }
    toolkit
}

/// Reads the parent's *current* toolkit when a child is materialised.
pub type ToolkitProvider = Arc<dyn Fn() -> Option<Toolkit> + Send + Sync>;

/// Shared slot holding an optional [`ToolkitProvider`].
///
/// The subagent blueprint and the `agent_spawn` tool hold the same slot: the tool is what a host
/// can reach, the blueprint is what the leaf factories read at spawn time.
#[derive(Clone, Default)]
pub struct ToolkitProviderSlot(Arc<RwLock<Option<ToolkitProvider>>>);

impl ToolkitProviderSlot {
    /// Installs the provider.
    pub fn set(&self, provider: ToolkitProvider) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(provider);
    }

    /// The parent's current toolkit, when a provider is installed and still resolves.
    pub fn current(&self) -> Option<Toolkit> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(|provider| provider())
    }
}

/// Runtime metadata key naming the subagent instance whose session the child must journal under.
///
/// The spawn tool mints one instance id per spawned child (`sub-<uuid>`). It must reach
/// [`derive_child_session_id`] through a stable key so the child's durable history is per
/// instance instead of per declaration.
pub const SUBAGENT_INSTANCE_KEY: &str = "agentscope.subagent.instance_id";

/// `{name}[@{parentSessionId}][#{userId}]`, dropping blank segments; SHARED
/// workspace subagents keep the legacy single-bucket form (mirrors Java
/// `deriveChildSessionId`).
///
/// A runtime that names an instance id overrides the derivation: the spawn tool mints one
/// `sub-<uuid>` per spawned child, and the child's journal must be per instance. Without it two
/// children of the same declaration under one parent shared a single journal session, so a
/// follow-up turn could read (and write) another child's transcript.
pub fn derive_child_session_id(decl: &SubagentDeclaration, parent_rc: &RuntimeContext) -> String {
    if let Some(instance) = parent_rc
        .metadata
        .get(SUBAGENT_INSTANCE_KEY)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return instance.to_string();
    }
    if decl.workspace_mode == SubagentWorkspaceMode::Shared {
        return decl.name.clone();
    }
    let sid = sanitize_identifier(parent_rc.session_id());
    let uid = sanitize_identifier(parent_rc.user_id());
    if sid.is_none() && uid.is_none() {
        return decl.name.clone();
    }
    let mut out = decl.name.clone();
    if let Some(sid) = sid {
        out.push('@');
        out.push_str(&sid);
    }
    if let Some(uid) = uid {
        out.push('#');
        out.push_str(&uid);
    }
    out
}

/// Replaces path-hostile characters so the id stays usable as a store key.
fn sanitize_identifier(s: Option<&str>) -> Option<String> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    Some(
        s.chars()
            .map(|c| {
                if c == '/' || c == '\\' || c.is_whitespace() || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect(),
    )
}

/// Resolves the declared subagent's system-prompt base.
///
/// Mirrors Java `resolveDeclaredSysPromptBase`: a declaration workspace reads
/// `<workspace_path>/AGENTS.md`; otherwise the inline prompt body is used.
fn resolve_declared_sys_prompt_base(decl: &SubagentDeclaration) -> String {
    let Some(workspace_path) = &decl.workspace_path else {
        return decl.prompt.clone();
    };
    let agents_md = Path::new(workspace_path).join("AGENTS.md");
    if !agents_md.is_file() {
        return String::new();
    }
    match std::fs::read_to_string(&agents_md) {
        Ok(content) => content,
        Err(error) => {
            tracing::warn!(
                subagent = %decl.name,
                path = %agents_md.display(),
                %error,
                "failed to read subagent AGENTS.md; using an empty base prompt"
            );
            String::new()
        }
    }
}

/// Runtime workspace root for a declared subagent: SHARED reuses the main
/// workspace, ISOLATED gets `agents/<name>/workspace` (mirrors Java
/// `resolveDeclaredWorkspace`).
pub fn resolve_declared_workspace(decl: &SubagentDeclaration, main_workspace: &Path) -> PathBuf {
    if let Some(path) = &decl.workspace_path {
        if decl.workspace_mode == SubagentWorkspaceMode::Shared {
            return main_workspace.to_path_buf();
        }
        return PathBuf::from(path);
    }
    if decl.workspace_mode == SubagentWorkspaceMode::Shared {
        return main_workspace.to_path_buf();
    }
    let isolated = main_workspace
        .join("agents")
        .join(&decl.name)
        .join("workspace");
    let _ = std::fs::create_dir_all(&isolated);
    isolated
}

/// Shared, runtime-swappable slot holding the parent model captured by a
/// [`SubagentBlueprint`]. `HarnessAgent::set_model` writes through it, so a
/// child materialised *after* a runtime model switch inherits the new model
/// instead of the build-time snapshot (children already spawned keep the
/// model they were built with).
#[derive(Clone, Default)]
pub struct SharedModelSlot(Arc<RwLock<Option<Arc<dyn Model>>>>);

impl SharedModelSlot {
    /// Creates a slot pre-loaded with the parent's build-time model.
    pub fn new(model: Option<Arc<dyn Model>>) -> Self {
        Self(Arc::new(RwLock::new(model)))
    }

    /// Current model held by the slot.
    pub fn get(&self) -> Option<Arc<dyn Model>> {
        self.0.read().unwrap().clone()
    }

    /// Publishes a runtime model switch to every child created from now on.
    pub fn set(&self, model: Arc<dyn Model>) {
        *self.0.write().unwrap() = Some(model);
    }
}

/// Resolves the effective model for a declared subagent (mirrors Java `resolveModel`): a blank
/// override inherits the parent model; a failing/absent resolver falls back to it as well.
pub fn resolve_declared_model(
    model_override: Option<&str>,
    parent_model: Option<&Arc<dyn Model>>,
    resolver: Option<&(dyn Fn(&str) -> Option<Arc<dyn Model>> + Send + Sync)>,
    subagent_name: &str,
) -> Option<Arc<dyn Model>> {
    let Some(model_id) = model_override.map(str::trim).filter(|s| !s.is_empty()) else {
        return parent_model.cloned();
    };
    let Some(resolver) = resolver else {
        tracing::warn!(
            "subagent '{subagent_name}': model override '{model_id}' ignored (no model resolver \
             configured), falling back to the parent model"
        );
        return parent_model.cloned();
    };
    match resolver(model_id) {
        Some(model) => Some(model),
        None => {
            tracing::warn!(
                "subagent '{subagent_name}': failed to resolve model '{model_id}', falling back \
                 to the parent model"
            );
            parent_model.cloned()
        }
    }
}

/// Skill filter for a declared subagent (mirrors Java `buildDeclaredFactory`): the declaration's
/// allowlist narrowed by the parent filter, or the parent filter itself when it names none.
pub fn declared_skill_filter(parent: &SkillFilter, decl: &SubagentDeclaration) -> SkillFilter {
    if decl.skills.is_empty() {
        return parent.clone();
    }
    let allowed: Vec<&str> = decl
        .skills
        .iter()
        .map(String::as_str)
        .filter(|name| parent.is_allowed(name))
        .collect();
    SkillFilter::only(&allowed)
}

/// Per-call generation defaults for a declared subagent (mirrors Java `buildDeclaredFactory`):
/// `decl.temperature` / `decl.top_p` overlay the parent's options; unset fields fall back.
pub fn declared_generate_options(
    parent: Option<&GenerateOptions>,
    decl: &SubagentDeclaration,
) -> Option<GenerateOptions> {
    let overlay = (decl.temperature.is_some() || decl.top_p.is_some()).then(|| {
        let mut b = GenerateOptions::builder();
        b.temperature = decl.temperature;
        b.top_p = decl.top_p;
        b.build()
    });
    match (overlay, parent) {
        (Some(overlay), Some(parent)) => Some(GenerateOptions::merge_options(&overlay, parent)),
        (Some(overlay), None) => Some(overlay),
        (None, parent) => parent.cloned(),
    }
}

/// Immutable snapshot of the parent build used to materialise children.
#[derive(Clone)]
pub struct SubagentBlueprint {
    /// Parent model, shared through a slot so a runtime `set_model` switch on
    /// the parent propagates to children spawned after the switch.
    pub model: SharedModelSlot,
    /// Turns a `decl.model` override id into a model (mirrors Java `Builder.modelResolver`).
    pub model_resolver: Option<Arc<dyn Fn(&str) -> Option<Arc<dyn Model>> + Send + Sync>>,
    /// Parent skill filter that children inherit (mirrors Java `capturedSkillFilter`).
    pub skill_filter: SkillFilter,
    /// Parent per-call generation defaults children inherit (Java `capturedGenOpts`).
    pub generate_options: Option<GenerateOptions>,
    pub toolkit: Toolkit,
    /// Reads the parent's live toolkit at spawn time (see [`ToolkitProviderSlot`]).
    pub toolkit_provider: ToolkitProviderSlot,
    /// The middlewares the host registered on the parent builder, shared with every child.
    ///
    /// A child used to be built from scratch, so the parent's tool governance, HITL, audit and
    /// budget middlewares never ran for a subagent. Only the caller-supplied chain is inherited:
    /// the harness's own middlewares (compaction, memory, subagents, sandbox lifecycle, ...) are
    /// rebuilt per child and must not be shared.
    pub inherited_middleware: MiddlewareChain,
    pub cwd: Option<PathBuf>,
    pub main_workspace: PathBuf,
    pub max_iters: i32,
    pub state_store: Option<Arc<dyn AgentStateStore>>,
    /// Parent default children inherit unless their declaration overrides it
    /// (mirrors Java `capturedPendingToolRecovery`).
    pub enable_pending_tool_recovery: bool,
    /// Memory capability flags inherited from the parent
    /// (mirrors Java `capturedDisableMemoryTools` / `capturedDisableMemoryHooks`).
    pub disable_memory_tools: bool,
    pub disable_memory_hooks: bool,
    /// Java `capturedMemoryConfig`: inherited by both general-purpose and declared
    /// children.
    pub memory_config: Option<MemoryConfig>,
    /// Java `capturedDisableWorkspaceContext`: general-purpose children inherit it.
    pub disable_workspace_context: bool,
    /// Java `configurePlanMode`: both general-purpose and declared children inherit
    /// the parent's plan-mode configuration.
    pub plan_mode_enabled: bool,
    pub plan_mode_allow_shell: bool,
    pub plan_file_dir: String,
    /// Java `capturedCompactionConfig` / `capturedDisableCompaction`: general-purpose
    /// children inherit the parent's conversation-compaction settings.
    pub compaction_config: Option<CompactionConfig>,
    pub disable_compaction: bool,
    /// Java `capturedToolResultEvictionConfig` / `capturedDisableToolResultEviction`:
    /// general-purpose children inherit the parent's eviction settings.
    pub tool_result_eviction_config: Option<ToolResultEvictionConfig>,
    pub disable_tool_result_eviction: bool,
    /// Java `capturedAgentTracingLogEnabled`: general-purpose children inherit it.
    pub agent_tracing_log_enabled: bool,
    /// Java `capturedAdditionalContextFiles`: general-purpose children inherit them.
    pub additional_context_files: Vec<String>,
    /// Java `capturedMaxContextTokens`: general-purpose children inherit it.
    pub max_context_tokens: usize,
    /// Java `capturedEnvMemory`: general-purpose children inherit it.
    pub environment_memory: Option<String>,
    /// Java propagates this to both child kinds (even though the flag is currently
    /// not consumed by the main build path).
    pub use_legacy_xml_workspace_context: bool,
    /// Mirrors Java `capturedDisableSessionPersistence`; both child kinds inherit it.
    pub disable_session_persistence: bool,
    /// Out-of-band subagent channel, handed to children that may spawn their own subagents.
    pub subagent_events: Option<crate::tool::SubagentEventSink>,
    /// Runtime hook (permission routing, host session tagging) propagated down the tree.
    pub subagent_runtime_hook: Option<Arc<dyn crate::tool::SubagentRuntimeHook>>,
    /// Declarations the children may spawn themselves (nested delegation).
    pub subagent_declarations: Vec<SubagentDeclaration>,
    /// Depth of the children this blueprint materialises (parent depth + 1).
    pub subagent_depth: u8,
    /// Deepest depth that may still spawn: a child at depth `d` spawns when `d <= max`.
    pub max_subagent_depth: u8,
}

impl SubagentBlueprint {
    /// The toolkit a child materialised now inherits.
    ///
    /// The parent's live toolkit when a provider is installed, otherwise the build-time
    /// snapshot. Reading it at spawn time is what lets a child see tools registered after the
    /// parent was built (a host bridges MCP servers into the live toolkit).
    fn spawn_toolkit(&self) -> Toolkit {
        self.toolkit_provider
            .current()
            .unwrap_or_else(|| self.toolkit.copy())
    }

    /// `general-purpose` (Java `buildGeneralPurposeFactory`): parent model and the full parent
    /// toolkit, static leaf so it cannot spawn further.
    pub fn general_purpose_factory(self: &Arc<Self>) -> Arc<dyn SubagentFactory> {
        Arc::new(self.general_purpose_leaf())
    }

    /// Leaf configuration for the built-in `general-purpose` subagent, split out of
    /// [`Self::general_purpose_factory`] so a test can inspect the resulting agent.
    fn general_purpose_leaf(self: &Arc<Self>) -> LeafFactory {
        LeafFactory {
            blueprint: Arc::clone(self),
            name: "general-purpose-subagent".into(),
            description: "General-purpose subagent for isolated task execution".into(),
            sys_prompt: build_subagent_sys_prompt(""),
            allow: None,
            workspace: self.main_workspace.clone(),
            max_iters: self.max_iters,
            model_override: None,
            skill_filter: Some(self.skill_filter.clone()),
            generate_options: self.generate_options.clone(),
            decl: None,
            enable_pending_tool_recovery: self.enable_pending_tool_recovery,
        }
    }

    /// Declared subagent (Java `buildDeclaredFactory`); `None` for remote targets.
    pub fn declared_factory(
        self: &Arc<Self>,
        decl: &SubagentDeclaration,
    ) -> Option<Arc<dyn SubagentFactory>> {
        Some(Arc::new(self.declared_leaf(decl)?))
    }

    /// Leaf configuration for a declaration, split out of [`Self::declared_factory`] so a
    /// test can inspect the resulting `HarnessAgent` (the factory trait erases the type).
    fn declared_leaf(self: &Arc<Self>, decl: &SubagentDeclaration) -> Option<LeafFactory> {
        if decl.is_remote() {
            return None;
        }
        Some(LeafFactory {
            blueprint: Arc::clone(self),
            name: decl.name.clone(),
            description: decl.description.clone(),
            sys_prompt: build_subagent_sys_prompt(&resolve_declared_sys_prompt_base(decl)),
            allow: Some(decl.tools.clone()),
            workspace: resolve_declared_workspace(decl, &self.main_workspace),
            max_iters: decl.steps.map(|s| s as i32).unwrap_or(self.max_iters),
            model_override: decl.model.clone(),
            skill_filter: Some(declared_skill_filter(&self.skill_filter, decl)),
            generate_options: declared_generate_options(self.generate_options.as_ref(), decl),
            // A declaration may override the parent default (Java: `decl.getEnablePendingToolRecovery() != null ? ... : b.enablePendingToolRecovery`).
            enable_pending_tool_recovery: decl
                .enable_pending_tool_recovery
                .unwrap_or(self.enable_pending_tool_recovery),
            decl: Some(decl.clone()),
        })
    }
}

/// Builds one leaf `HarnessAgent` per spawn from the captured blueprint.
struct LeafFactory {
    blueprint: Arc<SubagentBlueprint>,
    name: String,
    description: String,
    sys_prompt: String,
    /// Tool allowlist from the declaration (`None` = inherit everything).
    ///
    /// Held as the allowlist rather than a pre-filtered toolkit so the narrowing happens
    /// against the parent's *current* tools at spawn time, not the build-time snapshot.
    allow: Option<Vec<String>>,
    workspace: PathBuf,
    max_iters: i32,
    /// Model id from the declaration; `None` inherits the parent model.
    model_override: Option<String>,
    /// Skill filter handed to the child (parent filter, narrowed by `decl.skills`).
    skill_filter: Option<SkillFilter>,
    /// Per-call generation defaults handed to the child.
    generate_options: Option<GenerateOptions>,
    /// `None` for `general-purpose` (no parent-identity bucketing).
    decl: Option<SubagentDeclaration>,
    /// Effective pending-tool recovery flag for the child (declaration override or
    /// parent default). Mirrors Java `capturedPendingToolRecovery`.
    enable_pending_tool_recovery: bool,
}

impl LeafFactory {
    /// Builds the child agent. Split out of [`SubagentFactory::create`] so a test can
    /// read the concrete `HarnessAgent` configuration (the trait returns
    /// `Arc<dyn CallableAgent>`, which has no downcast hook).
    fn build(&self, parent_rc: &RuntimeContext) -> HarnessAgent {
        // Snapshot the parent's tools now, not when this factory was created: a host may have
        // registered tools (MCP servers) after the parent was built, and a child built from the
        // build-time copy silently did not see them.
        let base_toolkit = self.blueprint.spawn_toolkit();
        let toolkit = match &self.allow {
            Some(allow) => allowlisted_inherited_toolkit(&base_toolkit, allow),
            None => base_toolkit,
        };
        let mut builder = HarnessAgent::builder()
            .name(self.name.clone())
            .description(self.description.clone())
            // Depth decides whether this child is a worker or an intermediate node: only a child
            // that may still spawn keeps the subagent surface, which is what makes nested
            // delegation (and a nested `subagent_update`) possible at all.
            .subagent_nesting(
                self.blueprint.subagent_depth,
                self.blueprint.max_subagent_depth,
            )
            .toolkit(toolkit)
            .workspace(self.workspace.clone())
            .sys_prompt(self.sys_prompt.clone())
            .max_iters(self.max_iters)
            .enable_pending_tool_recovery(self.enable_pending_tool_recovery);
        if self.blueprint.subagent_depth > self.blueprint.max_subagent_depth {
            builder = builder.as_leaf_subagent();
        } else {
            // An intermediate child reports its own children to the same host, under the same
            // permission routing, and may spawn the same declared agents — otherwise a nested
            // spawn would be silently invisible to the client that renders it.
            if let Some(events) = &self.blueprint.subagent_events {
                builder = builder.subagent_events(events.clone());
            }
            if let Some(hook) = &self.blueprint.subagent_runtime_hook {
                builder = builder.subagent_runtime_hook(Arc::clone(hook));
            }
            if !self.blueprint.subagent_declarations.is_empty() {
                builder = builder.subagents(self.blueprint.subagent_declarations.clone());
            }
        }
        let parent_model = self.blueprint.model.get();
        let model = resolve_declared_model(
            self.model_override.as_deref(),
            parent_model.as_ref(),
            self.blueprint.model_resolver.as_ref().map(|r| r.as_ref()),
            &self.name,
        );
        if let Some(model) = model {
            builder = builder.model(model);
        }
        // The compactor summarises with the parent model object, not with a per-child copy:
        // a declaration that names its own `model` still compacts with the model the parent
        // runs, so a summary can never hang on a different provider client than the one the
        // parent keeps healthy.
        if let Some(parent_model) = parent_model.clone() {
            builder = builder.compaction_model(parent_model);
        }
        if let Some(filter) = &self.skill_filter {
            builder = builder.skill_filter(filter.clone());
        }
        if let Some(options) = &self.generate_options {
            builder = builder.generate_options_defaults(options.clone());
        }
        if let Some(cwd) = &self.blueprint.cwd {
            builder = builder.cwd(cwd.clone());
        }
        if let Some(store) = &self.blueprint.state_store {
            builder = builder.state_store(Arc::clone(store));
        }
        if !self.blueprint.inherited_middleware.is_empty() {
            // The host's middlewares (tool governance, HITL, audit, budget) run for the child
            // too. The chain is shared by `Arc`, so a counter or budget is observed across the
            // whole tree; the harness's own middlewares are rebuilt per child and are not part
            // of this chain.
            builder = builder.middleware(self.blueprint.inherited_middleware.clone());
        }
        if let Some(decl) = &self.decl {
            builder = builder.session_id(derive_child_session_id(decl, parent_rc));
            // Java `SubAgentTool` runs each child call under the child session **and the
            // parent's user identity**. Without the user id a shared-workspace child falls
            // back to `__anon__` and tenants sharing one subagent name collide on a slot.
            if let Some(user_id) = parent_rc.user_id() {
                builder = builder.user_id(user_id);
            }
        }
        // Java `configurePlanMode` propagates plan mode to both child kinds.
        if self.blueprint.plan_mode_enabled {
            builder = builder
                .enable_plan_mode()
                .plan_file_directory(self.blueprint.plan_file_dir.clone());
            if self.blueprint.plan_mode_allow_shell {
                builder = builder.allow_shell_in_plan_mode();
            }
        }
        // Java propagates the memory pipeline config to both child kinds.
        if let Some(memory_config) = &self.blueprint.memory_config {
            builder = builder.memory(memory_config.clone());
        }
        if self.blueprint.use_legacy_xml_workspace_context {
            builder = builder.use_legacy_xml_workspace_context(true);
        }
        if self.blueprint.disable_session_persistence {
            builder = builder.disable_session_persistence();
        }

        // Java `HarnessAgentBuilderSupport` (declared subagents): the declaration's own
        // compaction setting outranks the inherited parent setting, so a declaration can
        // override — and even re-enable — compaction when the parent disabled it.
        if let Some(decl) = &self.decl {
            match declared_compaction(decl, &self.blueprint) {
                Some(Ok(config)) => builder = builder.compaction(config),
                Some(Err(CompactionDisabled)) => builder = builder.disable_compaction(),
                // Nothing configured on either side: leave the builder untouched.
                None => {}
            }
        }

        // The following were captured only by Java's `buildGeneralPurposeFactory`.
        // Declared children keep the parent defaults, matching Java's current
        // asymmetry.
        if self.decl.is_none() {
            if self.blueprint.disable_workspace_context {
                builder = builder.disable_workspace_context();
            }
            if let Some(environment_memory) = &self.blueprint.environment_memory {
                builder = builder.environment_memory(environment_memory.clone());
            }
            for relative_path in &self.blueprint.additional_context_files {
                builder = builder.additional_context_file(relative_path.clone());
            }
            builder = builder
                .max_context_tokens(self.blueprint.max_context_tokens)
                .enable_agent_tracing_log(self.blueprint.agent_tracing_log_enabled);

            if self.blueprint.disable_tool_result_eviction {
                builder = builder.disable_tool_result_eviction();
            } else if let Some(config) = &self.blueprint.tool_result_eviction_config {
                builder = builder.tool_result_eviction(config.clone());
            }

            // General-purpose children have no declaration, so the parent setting applies
            // unchanged (Java `buildGeneralPurposeFactory`).
            if self.blueprint.disable_compaction {
                builder = builder.disable_compaction();
            } else if let Some(config) = &self.blueprint.compaction_config {
                builder = builder.compaction(config.clone());
            }
        }

        // Java `HarnessAgentBuilderSupport` propagates both memory flags to every
        // declared / general-purpose child. Do the same so a child prompt never
        // advertises memory tools or hooks the parent turned off.
        if self.blueprint.disable_memory_tools {
            builder = builder.disable_memory_tools();
        }
        if self.blueprint.disable_memory_hooks {
            builder = builder.disable_memory_hooks();
        }
        builder.build()
    }
}

/// Resolves a child agent's compaction setting.
///
/// The declaration's own setting outranks the inherited parent setting — a declaration can
/// override, and even re-enable, compaction when the parent disabled it. This mirrors Java
/// `HarnessAgentBuilderSupport` (declared subagents), which checks `decl.isCompactionDisabled()`
/// then `decl.getCompactionConfig()` before `capturedDisableCompaction` /
/// `capturedCompactionConfig`. `None` means "leave the builder alone".
fn declared_compaction(
    decl: &SubagentDeclaration,
    blueprint: &SubagentBlueprint,
) -> Option<Result<CompactionConfig, CompactionDisabled>> {
    if decl.disable_compaction {
        return Some(Err(CompactionDisabled));
    }
    if let Some(config) = &decl.compaction {
        return Some(Ok(config.clone()));
    }
    if blueprint.disable_compaction {
        return Some(Err(CompactionDisabled));
    }
    blueprint.compaction_config.clone().map(Ok)
}

/// Marker returned by [`declared_compaction`] for the "explicitly disabled" case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompactionDisabled;

impl SubagentFactory for LeafFactory {
    fn create(&self, parent_rc: &RuntimeContext) -> Arc<dyn CallableAgent> {
        Arc::new(self.build(parent_rc))
    }

    fn create_with_repair(
        &self,
        parent_rc: &RuntimeContext,
    ) -> (
        Arc<dyn CallableAgent>,
        Option<Arc<dyn SubagentSessionRepair>>,
    ) {
        let agent = Arc::new(self.build(parent_rc));
        let repair = Arc::new(HarnessSessionRepair {
            agent: Arc::clone(&agent),
        });
        (agent, Some(repair))
    }
}

/// Session repair for one instance built by [`LeafFactory`].
///
/// A cancelled subagent turn is aborted mid-flight, so the tool it was running may never
/// produce a result. The journal keeps that call as an unknown outcome and refuses to open the
/// session again until it is settled. Repairing through `abandon_turn` records the unknown
/// outcomes as `interrupted` (never as success) so the same `agent_key` stays usable.
pub(crate) struct HarnessSessionRepair {
    agent: Arc<HarnessAgent>,
}

#[cfg(test)]
impl HarnessSessionRepair {
    /// The repair hook of one child instance, for the spawn-path regression test.
    pub(crate) fn for_agent(agent: Arc<HarnessAgent>) -> Arc<dyn SubagentSessionRepair> {
        Arc::new(Self { agent })
    }
}

/// Message recorded for a subagent tool call whose outcome the aborted turn never observed.
const SUBAGENT_ABANDONED_MESSAGE: &str = "This tool call was dispatched by a subagent turn that \
     was cancelled or stopped before its result was recorded; external side effects, if any, \
     were not verified. It was not retried.";

/// Why a subagent session settles the tool calls it found unsettled.
const SUBAGENT_RECONCILE_REASON: &str =
    "subagent: tool calls an aborted turn left without a recorded outcome";

impl SubagentSessionRepair for HarnessSessionRepair {
    fn repair(&self) -> futures::future::BoxFuture<'_, agentscope_core::error::Result<bool>> {
        Box::pin(async move {
            // No journal means nothing can be unsettled: a child without session persistence
            // has no unknown tool outcome to reconcile.
            let Ok(log) = self.agent.session_log(&RuntimeContext::default()).await else {
                return Ok(false);
            };
            let turns = agentscope_core::journal::TurnViews::read(&*log).await?;
            match turns.latest() {
                // An open turn still owns its uncertainty: closing it settles the dispatch and
                // ends the turn in one step.
                Some(latest) if !latest.ended() => {
                    let turn_id = latest.turn_id.clone();
                    agentscope_core::journal::abandon_turn(log, &turn_id).await
                }
                // A cancelled or failed turn can end with a dispatch that never got a result.
                // There is no open turn left to close, but the recorder still refuses to open
                // the session, so the leftover outcome is settled here instead.
                _ => Ok(
                    !agentscope_core::journal::recovery::settle_uncertain_tool_outcomes(
                        log,
                        SUBAGENT_ABANDONED_MESSAGE,
                        SUBAGENT_RECONCILE_REASON,
                    )
                    .await?
                    .is_empty(),
                ),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::{ContentBlock, Msg, TextBlock, ToolResultBlock};
    use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};

    /// A model that always answers with a fixed text block.
    struct StubModel;

    #[async_trait::async_trait]
    impl Model for StubModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<'_, agentscope_core::error::Result<ChatResponse>> {
            Box::pin(futures::stream::once(async {
                Ok(ChatResponse::builder()
                    .content(vec![ContentBlock::Text(TextBlock::new("ok"))])
                    .build())
            }))
        }

        fn model_name(&self) -> &str {
            "stub"
        }
    }

    /// A tool whose only job is to be countable in a toolkit.
    struct NamedTool(&'static str);

    #[async_trait::async_trait]
    impl agentscope_core::tool::Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "test tool"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object", "properties": {} })
        }
        async fn call(
            &self,
            _args: agentscope_core::message::JsonMap,
            _ctx: agentscope_core::tool::ToolExecutionContext,
        ) -> agentscope_core::error::Result<ToolResultBlock> {
            Ok(ToolResultBlock::text("ok"))
        }
    }

    /// Isolated scratch dir so a child build never touches the repository tree.
    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentscope_subagent_recovery_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// A blueprint carrying the parent's pending-tool-recovery default.
    fn blueprint(parent_flag: bool) -> Arc<SubagentBlueprint> {
        let dir = scratch();
        Arc::new(SubagentBlueprint {
            model: SharedModelSlot::new(Some(Arc::new(StubModel) as Arc<dyn Model>)),
            model_resolver: None,
            skill_filter: SkillFilter::only(&[]),
            generate_options: None,
            toolkit: Toolkit::new(),
            toolkit_provider: ToolkitProviderSlot::default(),
            inherited_middleware: MiddlewareChain::default(),
            cwd: Some(dir.clone()),
            main_workspace: dir,
            max_iters: 5,
            state_store: None,
            enable_pending_tool_recovery: parent_flag,
            disable_memory_tools: false,
            disable_memory_hooks: false,
            memory_config: None,
            disable_workspace_context: false,
            plan_mode_enabled: false,
            plan_mode_allow_shell: false,
            plan_file_dir: "plans".into(),
            compaction_config: None,
            disable_compaction: false,
            tool_result_eviction_config: None,
            disable_tool_result_eviction: false,
            agent_tracing_log_enabled: true,
            additional_context_files: Vec::new(),
            max_context_tokens: 8000,
            environment_memory: None,
            use_legacy_xml_workspace_context: false,
            disable_session_persistence: false,
            subagent_events: None,
            subagent_runtime_hook: None,
            subagent_declarations: Vec::new(),
            subagent_depth: 1,
            max_subagent_depth: 0,
        })
    }

    /// The flag a declared child would actually run with.
    fn declared_child_flag(parent_flag: bool, decl_flag: Option<bool>) -> bool {
        let mut decl = SubagentDeclaration::new("worker", "does work", "You work.");
        decl.enable_pending_tool_recovery = decl_flag;
        blueprint(parent_flag)
            .declared_leaf(&decl)
            .expect("a local declaration yields a leaf")
            .build(&RuntimeContext::new())
            .agent()
            .expect("the child is built with a model")
            .enable_pending_tool_recovery()
    }

    #[test]
    fn a_child_at_the_nesting_limit_is_a_leaf() {
        // The default: a subagent cannot delegate further, so `agent_spawn` is not even
        // registered for it (that is what keeps the recursion bounded).
        let child = Arc::new((*blueprint(false)).clone())
            .general_purpose_leaf()
            .build(&RuntimeContext::new());
        assert!(
            child.spawn_tool().is_none(),
            "a child at the nesting limit must stay a worker"
        );
    }

    #[test]
    fn a_child_allowed_to_nest_keeps_its_own_spawn_tool() {
        // One level of nested delegation: the child may spawn its own workers.
        let mut blueprint = (*blueprint(false)).clone();
        blueprint.subagent_depth = 1;
        blueprint.max_subagent_depth = 1;
        let child = Arc::new(blueprint)
            .general_purpose_leaf()
            .build(&RuntimeContext::new());
        assert!(
            child.spawn_tool().is_some(),
            "an intermediate child must be able to spawn"
        );
    }

    #[test]
    fn disable_session_persistence_is_inherited() {
        let mut blueprint = (*blueprint(false)).clone();
        blueprint.disable_session_persistence = true;
        let child = Arc::new(blueprint)
            .general_purpose_leaf()
            .build(&RuntimeContext::new());
        assert!(child.disable_session_persistence());
    }

    #[test]
    fn a_declared_child_inherits_the_parent_user_id() {
        // Java `SubAgentTool` runs the child under the parent's identity; without it a
        // shared-workspace child resolves to `__anon__` and tenants collide on one slot.
        let decl = SubagentDeclaration::new("worker", "does work", "You work.");
        let parent_rc = RuntimeContext::new().with_user_id("alice");
        let child = blueprint(false)
            .declared_leaf(&decl)
            .expect("a local declaration yields a leaf")
            .build(&parent_rc);
        let agent = child.agent().expect("the child is built with a model");
        assert_eq!(
            agentscope_core::Agent::agent_state(agent).user_id(),
            Some("alice")
        );
    }

    #[test]
    fn a_declared_child_without_a_parent_user_id_stays_anonymous() {
        let decl = SubagentDeclaration::new("worker", "does work", "You work.");
        let child = blueprint(false)
            .declared_leaf(&decl)
            .expect("a local declaration yields a leaf")
            .build(&RuntimeContext::new());
        let agent = child.agent().expect("the child is built with a model");
        assert_eq!(agentscope_core::Agent::agent_state(agent).user_id(), None);
    }

    #[tokio::test]
    async fn a_leaf_factory_hands_out_a_session_repair_hook() {
        // Regression: nothing repaired the journal of a cancelled child, so the unknown tool
        // outcome it left behind made every later `agent_send` to that key fail.
        let factory = blueprint(false).general_purpose_leaf();
        let (_agent, repair) = factory.create_with_repair(&RuntimeContext::new());
        assert!(repair.is_some(), "a persisted leaf must be repairable");
    }

    #[tokio::test]
    async fn repairing_a_clean_session_is_a_no_op() {
        let factory = blueprint(false).general_purpose_leaf();
        let (_agent, repair) = factory.create_with_repair(&RuntimeContext::new());
        let repaired = repair.expect("hook present").repair().await.unwrap();
        assert!(
            !repaired,
            "a session with no open turn has nothing to settle"
        );
    }

    #[tokio::test]
    async fn repairing_a_child_without_session_persistence_is_a_no_op() {
        // No journal means no unknown outcome: the hook must not turn "nothing to repair"
        // into an error the caller has to handle.
        let mut blueprint = (*blueprint(false)).clone();
        blueprint.disable_session_persistence = true;
        let factory = Arc::new(blueprint).general_purpose_leaf();
        let (_agent, repair) = factory.create_with_repair(&RuntimeContext::new());
        let repaired = repair.expect("hook present").repair().await.unwrap();
        assert!(!repaired);
    }

    #[tokio::test]
    async fn session_repair_settles_a_turn_aborted_mid_tool() {
        use agentscope_core::journal::{
            InMemoryThreadJournalStore, JournalEvent, ThreadJournalStore,
        };

        let dir =
            std::env::temp_dir().join(format!("agentscope_subagent_repair_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store: Arc<dyn ThreadJournalStore> = Arc::new(InMemoryThreadJournalStore::new());
        let agent = Arc::new(
            HarnessAgent::builder()
                .name("child")
                .model(Arc::new(StubModel) as Arc<dyn Model>)
                .cwd(dir.clone())
                .workspace(dir.join("ws"))
                .session_log_store(Arc::clone(&store))
                .max_iters(2)
                .build(),
        );
        let ctx = RuntimeContext::new();
        let log = agent.session_log(&ctx).await.expect("journal");

        // What an aborted subagent turn actually leaves behind: a dispatched tool call with no
        // result.
        let state = agentscope_core::state::AgentState::builder().build();
        let checkpoint = serde_json::json!({ "stateJson": state.to_json().unwrap() });
        let events: Vec<JournalEvent> = vec![
            JournalEvent::new(
                "e1",
                1,
                0,
                "state/checkpoint",
                None,
                None,
                true,
                checkpoint.to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e2",
                2,
                0,
                "run/start",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                "{}".to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e3",
                3,
                0,
                "tool/dispatch",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                r#"{"toolCallId":"call-1"}"#.to_string(),
            )
            .unwrap(),
        ];
        let writer = log
            .acquire("run-0", std::time::Duration::from_secs(30))
            .await
            .unwrap();
        log.commit(&writer, "seed", 0, &events).await.unwrap();
        log.release(&writer).await.unwrap();

        // The session refuses to open while the outcome stays unknown.
        let err = agent.call(vec![Msg::user("hi")]).await.unwrap_err();
        assert!(err.to_string().contains("reconciliation required"), "{err}");

        let repair = HarnessSessionRepair {
            agent: Arc::clone(&agent),
        };
        assert!(
            repair.repair().await.unwrap(),
            "the open turn must be closed"
        );

        // Repaired: the same instance accepts a prompt again.
        let reply = agent.call(vec![Msg::user("hi")]).await.unwrap();
        assert_eq!(reply.text_content(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_repair_settles_a_stranded_dispatch_of_an_ended_turn() {
        // Regression: a cancelled/stopped acting phase can end the turn while one of its
        // dispatches never got a result. `abandon_turn` declines ("no open turn"), so repair
        // reported "nothing to do" while the recorder kept refusing the session — the child's
        // `agent_key` stayed unusable for the rest of the process.
        use agentscope_core::journal::{
            InMemoryThreadJournalStore, JournalEvent, ThreadJournalStore,
        };

        let dir = std::env::temp_dir().join(format!(
            "agentscope_subagent_stranded_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store: Arc<dyn ThreadJournalStore> = Arc::new(InMemoryThreadJournalStore::new());
        let agent = Arc::new(
            HarnessAgent::builder()
                .name("child")
                .model(Arc::new(StubModel) as Arc<dyn Model>)
                .cwd(dir.clone())
                .workspace(dir.join("ws"))
                .session_log_store(Arc::clone(&store))
                .max_iters(2)
                .build(),
        );
        let log = agent
            .session_log(&RuntimeContext::new())
            .await
            .expect("journal");
        let state = agentscope_core::state::AgentState::builder().build();
        let facts: Vec<JournalEvent> = vec![
            JournalEvent::new(
                "e1",
                1,
                0,
                "state/checkpoint",
                None,
                None,
                true,
                serde_json::json!({ "stateJson": state.to_json().unwrap() }).to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e2",
                2,
                0,
                "run/start",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                "{}".to_string(),
            )
            .unwrap(),
            JournalEvent::new(
                "e3",
                3,
                0,
                "tool/dispatch",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                r#"{"toolCallId":"call-1"}"#.to_string(),
            )
            .unwrap(),
            // The turn itself ended (a cancel), which is exactly what made repair give up.
            JournalEvent::new(
                "e4",
                4,
                0,
                "turn/cancelled",
                Some("run-0".into()),
                Some("t1".into()),
                true,
                r#"{"status":"cancelled"}"#.to_string(),
            )
            .unwrap(),
        ];
        let writer = log
            .acquire("run-0", std::time::Duration::from_secs(30))
            .await
            .unwrap();
        log.commit(&writer, "seed", 0, &facts).await.unwrap();
        log.release(&writer).await.unwrap();

        let err = agent.call(vec![Msg::user("hi")]).await.unwrap_err();
        assert!(err.to_string().contains("reconciliation required"), "{err}");

        let repair = HarnessSessionRepair {
            agent: Arc::clone(&agent),
        };
        assert!(
            repair.repair().await.unwrap(),
            "the stranded dispatch must be settled even though no turn is open"
        );

        let reply = agent.call(vec![Msg::user("hi")]).await.unwrap();
        assert_eq!(reply.text_content(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stub distinguishable by `model_name`.
    struct NamedStub(&'static str);

    #[async_trait::async_trait]
    impl Model for NamedStub {
        fn stream(
            &self,
            _messages: Vec<agentscope_core::message::Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> futures::stream::BoxStream<'_, agentscope_core::error::Result<ChatResponse>> {
            Box::pin(futures::stream::once(async {
                Ok(ChatResponse::builder()
                    .content(vec![ContentBlock::Text(TextBlock::new("ok"))])
                    .build())
            }))
        }

        fn model_name(&self) -> &str {
            self.0
        }
    }

    /// `HarnessAgent::set_model` publishes the switch through the shared slot,
    /// so a child materialised afterwards must be built with the new model.
    #[test]
    fn model_switch_propagates_to_children_created_afterwards() {
        let bp = blueprint(false);
        bp.model
            .set(Arc::new(NamedStub("switched")) as Arc<dyn Model>);
        let child = bp.general_purpose_leaf().build(&RuntimeContext::new());
        let model = child
            .agent()
            .expect("the child is built with a model")
            .model();
        assert_eq!(model.model_name(), "switched");
    }

    #[test]
    fn declared_workspace_reads_agents_md_for_the_system_prompt() {
        let workspace = scratch().join("declared_agents_md");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("AGENTS.md"),
            "# Workspace Persona\nUse the project conventions.",
        )
        .unwrap();

        let mut decl = SubagentDeclaration::new("worker", "does work", "");
        decl.workspace_path = Some(workspace.to_string_lossy().to_string());
        let child = blueprint(false)
            .declared_leaf(&decl)
            .expect("a local declaration yields a leaf")
            .build(&RuntimeContext::new());
        let prompt = child
            .agent()
            .expect("the child is built with a model")
            .sys_prompt();
        assert!(prompt.contains("Workspace Persona"), "{prompt}");
        assert!(prompt.contains("Use the project conventions."), "{prompt}");
        assert!(prompt.contains("Subagent Context"), "{prompt}");
    }

    #[test]
    fn declared_inline_prompt_is_used_without_a_workspace() {
        let mut decl = SubagentDeclaration::new("worker", "does work", "Inline Persona");
        decl.workspace_path = None;
        let child = blueprint(false)
            .declared_leaf(&decl)
            .expect("a local declaration yields a leaf")
            .build(&RuntimeContext::new());
        let prompt = child
            .agent()
            .expect("the child is built with a model")
            .sys_prompt();
        assert!(prompt.contains("Inline Persona"), "{prompt}");
        assert!(prompt.contains("Subagent Context"), "{prompt}");
    }

    /// #3178: the child adapts the parent's *current* toolkit, not the build-time copy.
    ///
    /// A host that registers tools after building the agent (ACP writes MCP tools into the
    /// toolkit then) used to leave every subagent without them.
    #[test]
    fn a_leaf_built_after_the_host_registers_a_tool_sees_it() {
        let bp = blueprint(false);
        let mut host = Toolkit::new();
        host.register_tool(Arc::new(NamedTool("mcp_search")));
        bp.toolkit_provider
            .set(Arc::new(move || Some(host.clone())));

        let child = bp.general_purpose_leaf().build(&RuntimeContext::new());
        let names = child.toolkit().tool_names();
        assert!(
            names.contains(&"mcp_search".to_string()),
            "the child must see the tool registered after build: {names:?}"
        );
    }

    #[test]
    fn declared_child_inherits_the_parent_default() {
        assert!(
            declared_child_flag(true, None),
            "a declaration without an override must inherit the parent's true"
        );
        assert!(
            !declared_child_flag(false, None),
            "a declaration without an override must inherit the parent's false"
        );
    }

    #[test]
    fn declaration_override_beats_the_parent_default() {
        assert!(
            declared_child_flag(false, Some(true)),
            "declaration true must beat parent false"
        );
        assert!(
            !declared_child_flag(true, Some(false)),
            "declaration false must beat parent true"
        );
    }

    #[test]
    fn general_purpose_child_inherits_the_parent_default() {
        for flag in [true, false] {
            let child = blueprint(flag)
                .general_purpose_leaf()
                .build(&RuntimeContext::new());
            assert_eq!(
                child
                    .agent()
                    .expect("the child is built with a model")
                    .enable_pending_tool_recovery(),
                flag,
                "general-purpose must inherit the parent flag ({flag})"
            );
        }
    }

    // ---- declaration-level compaction priority (Java `HarnessAgentBuilderSupport`) ----

    /// The resolved outcome the builder would apply, flattened for assertions.
    #[derive(Debug, PartialEq, Eq)]
    enum CompactionOutcome {
        Disabled,
        Trigger(usize),
        Unset,
    }

    fn outcome(
        declaration: Option<(bool, Option<usize>)>,
        parent_disabled: bool,
        parent_trigger: Option<usize>,
    ) -> CompactionOutcome {
        let mut blueprint = (*blueprint(false)).clone();
        blueprint.disable_compaction = parent_disabled;
        blueprint.compaction_config =
            parent_trigger.map(|t| CompactionConfig::builder().trigger_messages(t).build());
        let mut decl = SubagentDeclaration::new("worker", "does work", "You work.");
        if let Some((disabled, trigger)) = declaration {
            decl.disable_compaction = disabled;
            decl.compaction =
                trigger.map(|t| CompactionConfig::builder().trigger_messages(t).build());
        }
        match declared_compaction(&decl, &blueprint) {
            Some(Ok(config)) => CompactionOutcome::Trigger(config.trigger_messages),
            Some(Err(CompactionDisabled)) => CompactionOutcome::Disabled,
            None => CompactionOutcome::Unset,
        }
    }

    #[test]
    fn declaration_compaction_beats_the_parent_config() {
        assert_eq!(
            outcome(Some((false, Some(20))), false, Some(50)),
            CompactionOutcome::Trigger(20),
            "the declaration's config must win over the parent's"
        );
    }

    #[test]
    fn declaration_compaction_re_enables_when_the_parent_disabled_it() {
        assert_eq!(
            outcome(Some((false, Some(15))), true, None),
            CompactionOutcome::Trigger(15),
            "a declaration-level config re-enables compaction the parent disabled"
        );
    }

    #[test]
    fn declaration_disable_beats_every_inherited_setting() {
        assert_eq!(
            outcome(Some((true, None)), false, Some(50)),
            CompactionOutcome::Disabled,
            "disable_compaction beats the parent's config"
        );
        assert_eq!(
            outcome(Some((true, Some(20))), false, Some(50)),
            CompactionOutcome::Disabled,
            "disable_compaction also beats its own declaration-level config"
        );
    }

    #[test]
    fn declaration_without_compaction_inherits_the_parent() {
        assert_eq!(
            outcome(None, false, Some(30)),
            CompactionOutcome::Trigger(30),
            "no declaration setting inherits the parent config"
        );
        assert_eq!(
            outcome(None, true, None),
            CompactionOutcome::Disabled,
            "no declaration setting inherits the parent's disable"
        );
        assert_eq!(
            outcome(None, false, None),
            CompactionOutcome::Unset,
            "neither side configures compaction: the builder is untouched"
        );
    }
}
