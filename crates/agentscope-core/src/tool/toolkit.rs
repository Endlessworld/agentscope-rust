//! Toolkit manages the registration, retrieval, grouping, validation and
//! execution of agent tools. Mirrors `io.agentscope.core.tool.Toolkit`.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::error::Result;
use crate::message::{JsonMap, ToolResultBlock, ToolUseBlock};
use crate::model::{ExecutionConfig, ToolSchema};

use super::config::ToolkitConfig;
use super::executor::ToolExecutor;
use super::group::{ToolGroup, ToolGroupManager, ToolGroupScope};
use super::tool::Tool;

/// Manages tool registration, grouping, schema generation and dispatch.
#[derive(Clone)]
pub struct Toolkit {
    tools: Arc<std::sync::Mutex<HashMap<String, Arc<dyn Tool>>>>,
    groups: ToolGroupManager,
    config: ToolkitConfig,
    executor: ToolExecutor,
    presets: Arc<std::sync::Mutex<HashMap<String, JsonMap>>>,
    /// Tool name → originating MCP client (Java `RegisteredToolFunction.mcpClientName`).
    mcp_client_names: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Tool name → sub-agent entry point (Java `RegisteredToolFunction.subAgent`).
    sub_agent_names: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Names routed to the external-tool path by [`Toolkit::route_externally`].
    external_names: Arc<std::sync::Mutex<HashSet<String>>>,
}

impl Default for Toolkit {
    fn default() -> Self {
        Self {
            tools: Arc::new(std::sync::Mutex::new(HashMap::new())),
            groups: ToolGroupManager::new(),
            config: ToolkitConfig::default(),
            executor: ToolExecutor::new(),
            presets: Arc::new(std::sync::Mutex::new(HashMap::new())),
            mcp_client_names: Arc::new(std::sync::Mutex::new(HashMap::new())),
            sub_agent_names: Arc::new(std::sync::Mutex::new(HashMap::new())),
            external_names: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }
}

impl std::fmt::Debug for Toolkit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Toolkit")
            .field("tools", &self.tool_names())
            .field("active_groups", &self.groups.get_active_groups())
            .finish()
    }
}

impl Toolkit {
    /// Creates a new empty toolkit.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new empty toolkit with the given configuration.
    pub fn with_config(config: ToolkitConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Returns the current configuration.
    pub fn config(&self) -> &ToolkitConfig {
        &self.config
    }

    /// Returns the current configuration as a value.
    pub fn get_config(&self) -> ToolkitConfig {
        self.config.clone()
    }

    /// Replaces the toolkit configuration.
    pub fn set_config(&mut self, config: ToolkitConfig) {
        self.config = config;
    }

    /// Returns a copy of this toolkit (shared tool instances, independent
    /// grouping and configuration).
    ///
    /// Toolkit-aware tools (Java `ToolkitAware`) are deep-copy rebound to the
    /// new copy via [`Tool::rebind_toolkit`], so meta tools such as
    /// `reset_equipped_tools` mutate the owning snapshot, never the original.
    pub fn copy(&self) -> Toolkit {
        let tools = self.tools.lock().unwrap().clone();
        let presets = self.presets.lock().unwrap().clone();
        let mcp_client_names = self.mcp_client_names.lock().unwrap().clone();
        let sub_agent_names = self.sub_agent_names.lock().unwrap().clone();
        let external_names = self.external_names.lock().unwrap().clone();
        let copied = Toolkit {
            tools: Arc::new(std::sync::Mutex::new(tools)),
            groups: self.groups.copy(),
            config: self.config.clone(),
            executor: self.executor.clone(),
            presets: Arc::new(std::sync::Mutex::new(presets)),
            mcp_client_names: Arc::new(std::sync::Mutex::new(mcp_client_names)),
            sub_agent_names: Arc::new(std::sync::Mutex::new(sub_agent_names)),
            external_names: Arc::new(std::sync::Mutex::new(external_names)),
        };
        let rebinds: Vec<(String, Arc<dyn Tool>)> = copied
            .tools
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, tool)| tool.rebind_toolkit(&copied).map(|t| (name.clone(), t)))
            .collect();
        for (name, tool) in rebinds {
            copied.tools.lock().unwrap().insert(name, tool);
        }
        copied
    }

    // ------------------------------------------------------------------
    // Registration
    // ------------------------------------------------------------------

    /// Registers a tool by name.
    pub fn register_tool(&self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        self.tools.lock().unwrap().insert(name, tool);
    }

    /// Starts a fluent [`ToolRegistration`] against this toolkit.
    pub fn register(&self) -> super::registration::ToolRegistration<'_> {
        super::registration::ToolRegistration::new(self)
    }
    /// Registers a schema-only (external) tool.
    pub fn register_schema(&self, schema: ToolSchema) {
        let tool = Arc::new(crate::tool::SchemaOnlyTool::new(schema));
        self.register_tool(tool);
    }

    /// Registers several tools at once.
    pub fn register_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        for t in tools {
            self.register_tool(t);
        }
    }

    /// Returns the names of all registered tools.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.lock().unwrap().keys().cloned().collect()
    }

    /// Retrieves a tool by name.
    pub fn get_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.lock().unwrap().get(name).cloned()
    }

    /// Resolves a tool by name under a per-call [`ToolRequestConfig`], composing it with
    /// this shared registry. External tools from the config take priority; in
    /// [`ToolMergeMode::ExternalOnly`] the backend is hidden entirely. Neither the
    /// registry nor the config is mutated.
    pub fn get_tool_with(
        &self,
        name: &str,
        config: Option<&super::tool_request_config::ToolRequestConfig>,
    ) -> Option<Arc<dyn Tool>> {
        match config {
            Some(config) => config.resolve_tool(name, self),
            None => self.get_tool(name),
        }
    }

    /// Returns the schemas of all currently active tools.
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.tool_schemas_for(&self.groups.get_active_groups())
    }

    /// Returns the schemas of the tools active for the given group set.
    ///
    /// The result is sorted by tool name: the registry is a `HashMap`, whose iteration
    /// order is unspecified and changes after rehashing or in a new process. The schema
    /// list renders at the head of every request, so an unstable order would invalidate
    /// the provider's prompt cache for the whole conversation.
    pub fn tool_schemas_for(&self, active_groups: &[String]) -> Vec<ToolSchema> {
        let tools = self.tools.lock().unwrap();
        let mut out = Vec::new();
        for (name, tool) in tools.iter() {
            if self.groups.is_active_tool_for(name, active_groups) {
                out.push(tool.schema());
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Routes calls to this registered tool name through the external-tool path.
    ///
    /// Mirrors Java `Toolkit.routeExternally`: the policy follows the name across
    /// registration refreshes and is inherited by [`Toolkit::copy`], while the registered
    /// tool still supplies its schema, permissions and registration metadata.
    pub fn route_externally(&self, name: &str) -> Result<()> {
        if self.get_tool(name).is_none() {
            return Err(crate::error::Error::Tool(format!("Unknown tool: {name}")));
        }
        self.external_names.lock().unwrap().insert(name.to_string());
        Ok(())
    }

    /// Whether `name` was routed externally by [`Toolkit::route_externally`].
    pub(crate) fn is_routed_externally(&self, name: &str) -> bool {
        self.external_names.lock().unwrap().contains(name)
    }

    /// Whether a tool is intrinsically external or routed externally by this toolkit.
    pub fn is_external_tool(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap()
            .get(name)
            .map(|t| t.is_external() || self.is_routed_externally(name))
            .unwrap_or(false)
    }

    /// Whether `name` resolves to an external tool under a per-call
    /// [`ToolRequestConfig`]. Externally injected (schema-only) tools are recognised here in
    /// addition to backend-registered external tools and names routed externally.
    pub fn is_external_tool_with(
        &self,
        name: &str,
        config: Option<&super::tool_request_config::ToolRequestConfig>,
    ) -> bool {
        self.get_tool_with(name, config)
            .map(|t| t.is_external() || self.is_routed_externally(name))
            .unwrap_or(false)
    }

    /// Returns the schemas visible for the active groups under a per-call config.
    ///
    /// Backend schemas shadowed by an external tool are dropped, and
    /// [`ToolMergeMode::ExternalOnly`](super::tool_request_config::ToolMergeMode::ExternalOnly)
    /// skips the backend entirely — both without unregistering anything.
    pub fn tool_schemas_with(
        &self,
        config: Option<&super::tool_request_config::ToolRequestConfig>,
    ) -> Vec<ToolSchema> {
        self.tool_schemas_for_call(config, None)
    }

    /// Returns the schemas visible for the active groups under a per-call config **and** the
    /// call's capability surface.
    ///
    /// Grant filtering runs in the same pass: a backend tool the caller is not granted is
    /// treated as non-existent, so it never reaches the model. System tools bypass trimming
    /// (they are the agent's own bookkeeping), and externally injected tools stay
    /// caller-controlled — the caller supplied them for this call. A missing surface means
    /// unrestricted, mirroring [`CapabilitySurface::grants_tool`].
    pub fn tool_schemas_for_call(
        &self,
        config: Option<&super::tool_request_config::ToolRequestConfig>,
        surface: Option<&crate::agent::CapabilitySurface>,
    ) -> Vec<ToolSchema> {
        let active_groups = self.groups.get_active_groups();
        let mut out = Vec::new();
        if !config.is_some_and(|c| c.hides_backend()) {
            let tools = self.tools.lock().unwrap();
            for (name, tool) in tools.iter() {
                if config.is_some_and(|c| c.overrides(name)) {
                    continue;
                }
                if !self.groups.is_active_tool_for(name, &active_groups) {
                    continue;
                }
                // A tool an active EXTERNAL group owns is not part of the unrestricted caller's
                // surface (#1953): the group exists for host code and sub-agent whitelists,
                // which carry a capability surface and are filtered by the grant check below
                // instead.
                if surface.is_none() && self.groups.is_tool_hidden_from_parent(name) {
                    continue;
                }
                if let Some(surface) = surface {
                    let groups = self.groups.tool_group_names_for(name);
                    if !surface.grants_tool(name, &groups, tool.is_system()) {
                        continue;
                    }
                }
                out.push(tool.schema());
            }
        }
        if let Some(config) = config {
            for tool in config.external_tools().values() {
                out.push(tool.schema());
            }
        }
        // Same stability requirement as `tool_schemas_for`: backend and external tools are
        // merged from two maps, so the combined list must be ordered deterministically.
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// The groups a tool currently belongs to (mechanical lookup for the capability gate).
    pub fn tool_groups_for(&self, name: &str) -> Vec<String> {
        self.groups.tool_group_names_for(name)
    }

    /// Whether a tool may run in parallel with itself. Unknown tools default to
    /// safe, mirroring the Java behaviour for legacy `AgentTool` instances that
    /// do not opt out via `isConcurrencySafe`.
    pub fn is_concurrency_safe_tool(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap()
            .get(name)
            .map(|t| t.is_concurrency_safe())
            .unwrap_or(true)
    }

    /// Whether a tool may be invoked (respecting the active groups).
    pub fn is_tool_active(&self, name: &str) -> bool {
        self.groups.is_active_tool(name)
    }

    // ------------------------------------------------------------------
    // Execution
    // ------------------------------------------------------------------

    /// Executes a single tool call through the governance pipeline.
    pub async fn call_tool(
        &self,
        call: &ToolUseBlock,
        ctx: crate::tool::ToolExecutionContext,
    ) -> Result<ToolResultBlock> {
        self.reject_if_hidden_from_parent(&call.name, &ctx)?;
        self.executor
            .execute(self, call, ctx, self.config.execution_config.as_ref())
            .await
    }

    /// Executes a single tool call with an explicit config.
    pub async fn call_tool_with_config(
        &self,
        call: &ToolUseBlock,
        ctx: crate::tool::ToolExecutionContext,
        config: Option<&ExecutionConfig>,
    ) -> Result<ToolResultBlock> {
        self.reject_if_hidden_from_parent(&call.name, &ctx)?;
        self.executor.execute(self, call, ctx, config).await
    }

    /// Rejects a call to a tool an active EXTERNAL group keeps off the parent's surface.
    ///
    /// The parent agent runs without a capability surface, so this entry check is what keeps an
    /// EXTERNAL group's tools out of its reach; a caller that *does* carry a surface (a
    /// sub-agent with a whitelist) is left to the grant gate (#1953). The call is reported the
    /// same way a missing tool is, so the model cannot probe for tools it was never shown.
    fn reject_if_hidden_from_parent(
        &self,
        name: &str,
        ctx: &crate::tool::ToolExecutionContext,
    ) -> Result<()> {
        if ctx.capability_surface().is_some() || !self.groups.is_tool_hidden_from_parent(name) {
            return Ok(());
        }
        Err(super::executor::tool_not_found(name))
    }

    /// Executes multiple tool calls, honoring the toolkit's parallel flag.
    pub async fn call_tools(
        &self,
        calls: &[ToolUseBlock],
        ctx: crate::tool::ToolExecutionContext,
    ) -> Vec<Result<ToolResultBlock>> {
        self.executor
            .execute_all(
                self,
                calls,
                ctx,
                self.config.execution_config.as_ref(),
                self.config.parallel,
            )
            .await
    }

    /// Executes multiple tool calls with an explicit config and parallel flag.
    pub async fn call_tools_with_config(
        &self,
        calls: &[ToolUseBlock],
        ctx: crate::tool::ToolExecutionContext,
        config: Option<&ExecutionConfig>,
        parallel: bool,
    ) -> Vec<Result<ToolResultBlock>> {
        self.executor
            .execute_all(self, calls, ctx, config, parallel)
            .await
    }

    // ------------------------------------------------------------------
    // Preset parameters
    // ------------------------------------------------------------------

    /// Sets preset parameters for a tool (LLM input cannot override these).
    pub fn set_preset_parameters(&self, name: &str, presets: JsonMap) {
        self.presets
            .lock()
            .unwrap()
            .insert(name.to_string(), presets);
    }

    /// Returns a copy of the preset parameters for a tool.
    pub fn preset_parameters(&self, name: &str) -> JsonMap {
        self.presets
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Checks whether a preset overrides a tool argument without exposing the preset value.
    ///
    /// Returns `false` for an unknown tool or an absent key. Mirrors Java
    /// `Toolkit#hasToolPresetParameter`.
    pub fn has_tool_preset_parameter(&self, tool_name: &str, parameter_name: &str) -> bool {
        self.presets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(tool_name)
            .is_some_and(|presets| presets.contains_key(parameter_name))
    }

    /// Merges preset parameters over the given input (presets take precedence).
    pub fn merge_presets(&self, name: &str, input: JsonMap) -> JsonMap {
        let presets = self.presets.lock().unwrap().get(name).cloned();
        match presets {
            Some(p) => {
                let mut merged = input;
                for (k, v) in p {
                    merged.insert(k, v);
                }
                merged
            }
            None => input,
        }
    }

    // ------------------------------------------------------------------
    // Registration metadata (mcpClientName / subAgent)
    // ------------------------------------------------------------------

    /// Tags a tool with its originating MCP client name.
    pub fn set_mcp_client_name(&self, tool: &str, client: String) {
        self.mcp_client_names
            .lock()
            .unwrap()
            .insert(tool.to_string(), client);
    }

    /// Returns the MCP client a tool originates from, if any.
    pub fn mcp_client_name(&self, tool: &str) -> Option<String> {
        self.mcp_client_names.lock().unwrap().get(tool).cloned()
    }

    /// Tags a tool as a sub-agent entry point.
    pub fn set_sub_agent_name(&self, tool: &str, agent: String) {
        self.sub_agent_names
            .lock()
            .unwrap()
            .insert(tool.to_string(), agent);
    }

    /// Returns the sub-agent behind a tool, if any.
    pub fn sub_agent_name(&self, tool: &str) -> Option<String> {
        self.sub_agent_names.lock().unwrap().get(tool).cloned()
    }

    // ------------------------------------------------------------------
    // Groups
    // ------------------------------------------------------------------

    pub fn create_tool_group(&self, name: &str, description: &str, active: bool) {
        self.groups.create_tool_group(name, description, active);
    }

    pub fn create_tool_group_with_scope(
        &self,
        name: &str,
        description: &str,
        active: bool,
        scope: ToolGroupScope,
    ) {
        self.groups
            .create_tool_group_with_scope(name, description, active, scope);
    }

    pub fn register_tool_group(&self, group: ToolGroup) {
        self.groups.register_tool_group(group);
    }

    pub fn update_tool_groups(&self, groups: &[String], active: bool) {
        self.groups.update_tool_groups(groups, active);
    }

    pub fn get_active_groups(&self) -> Vec<String> {
        self.groups.get_active_groups()
    }

    pub fn set_active_groups(&self, groups: &[String]) {
        self.groups.set_active_groups(groups);
    }

    pub fn get_tool_group(&self, name: &str) -> Option<ToolGroup> {
        self.groups.get_tool_group(name)
    }

    pub fn get_tool_group_names(&self) -> Vec<String> {
        self.groups.get_tool_group_names()
    }

    /// Names of all META-scoped tool groups (manageable by `reset_equipped_tools`).
    pub fn meta_group_names(&self) -> Vec<String> {
        self.groups.get_meta_group_names()
    }

    /// Human-readable summary of the META-scoped tool groups (tool instructions).
    pub fn groups_notes(&self) -> String {
        self.groups.get_notes()
    }

    /// Implements the `reset_equipped_tools` meta tool logic: validates that all
    /// requested groups exist and are META-scoped, then replaces the active set.
    /// Returns a human-readable description of the resulting state.
    pub fn reset_equipped_tools(&self, to_activate: &[String]) -> Result<String> {
        for group in to_activate {
            self.groups.validate_group_exists(group)?;
            if let Some(g) = self.groups.get_tool_group(group) {
                if g.scope() != ToolGroupScope::Meta {
                    return Err(crate::error::Error::Tool(format!(
                        "Group '{}' is not manageable by this tool.",
                        group
                    )));
                }
            }
        }

        self.groups.replace_meta_active_groups(to_activate);

        if to_activate.is_empty() {
            return Ok("All tool groups are currently deactivated.".to_string());
        }

        let group_names = to_activate.join(", ");
        let mut result = format!("The currently activated tool group(s): {}.\n", group_names);

        let has_instructions = to_activate.iter().any(|g| {
            self.groups
                .get_tool_group(g)
                .map(|grp| !grp.description().is_empty())
                .unwrap_or(false)
        });
        if has_instructions {
            result.push_str("<tool-instructions>\n");
            for g in to_activate {
                if let Some(grp) = self.groups.get_tool_group(g) {
                    if !grp.description().is_empty() {
                        result.push_str(&format!(
                            "<group name=\"{}\">{}</group>\n",
                            grp.name(),
                            grp.description()
                        ));
                    }
                }
            }
            result.push_str("</tool-instructions>");
        }
        Ok(result)
    }

    /// Registers the built-in `reset_equipped_tools` meta tool onto this toolkit.
    pub fn register_meta_tools(&self) {
        let tool = super::meta::MetaToolFactory::new(self).create_reset_equipped_tools();
        self.register_tool(Arc::new(tool));
    }

    /// Adds an existing tool to a group.
    pub fn add_tool_to_group(&self, group: &str, tool: &str) {
        self.groups.add_tool_to_group(group, tool);
    }

    /// Removes a tool from a group.
    pub fn remove_tool_from_group(&self, group: &str, tool: &str) {
        self.groups.remove_tool_from_group(group, tool);
    }

    // ------------------------------------------------------------------
    // Deletion (honours allow_tool_deletion)
    // ------------------------------------------------------------------

    pub fn remove_tool(&self, name: &str) {
        if !self.config.allow_tool_deletion {
            tracing::warn!("Tool deletion is disabled; ignoring remove of '{}'", name);
            return;
        }
        self.tools.lock().unwrap().remove(name);
    }

    pub fn remove_tool_if_same(&self, name: &str, expected: &Arc<dyn Tool>) -> bool {
        if !self.config.allow_tool_deletion {
            tracing::warn!("Tool deletion is disabled; ignoring remove of '{}'", name);
            return false;
        }
        let mut tools = self.tools.lock().unwrap();
        let removed = match tools.get(name) {
            Some(cur) => Arc::ptr_eq(cur, expected),
            None => false,
        };
        if removed {
            tools.remove(name);
        }
        removed
    }

    pub fn remove_tools(&self, names: &HashSet<String>) {
        if !self.config.allow_tool_deletion {
            tracing::warn!("Tool deletion is disabled; ignoring bulk remove");
            return;
        }
        let mut tools = self.tools.lock().unwrap();
        for n in names {
            tools.remove(n);
        }
    }

    pub fn remove_tool_groups(&self, groups: &[String]) {
        let orphans = self.groups.remove_tool_groups(groups);
        if !self.config.allow_tool_deletion {
            tracing::warn!("Tool deletion is disabled; ignoring removal of groups");
            return;
        }
        if !orphans.is_empty() {
            self.remove_tools(&orphans);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolExecutionContext;

    #[test]
    fn has_tool_preset_parameter_reports_an_override_without_exposing_its_value() {
        // Mirrors Java `Toolkit#hasToolPresetParameter` (used to reject presets for
        // `skillId` / `path` on the skill loader).
        let toolkit = Toolkit::new();
        let mut presets = JsonMap::new();
        presets.insert("skillId".to_string(), serde_json::json!("fixed"));
        toolkit.set_preset_parameters("load_skill_through_path", presets);

        assert!(toolkit.has_tool_preset_parameter("load_skill_through_path", "skillId"));
        assert!(!toolkit.has_tool_preset_parameter("load_skill_through_path", "path"));
        assert!(!toolkit.has_tool_preset_parameter("unknown", "skillId"));
    }

    #[test]
    fn tool_schemas_are_sorted_by_name() {
        let toolkit = Toolkit::new();
        // Eight deliberately reverse-ordered registrations: a `HashMap` walk would match
        // the expected order by chance only 1/8! of the time.
        for name in [
            "hotel", "golf", "foxtrot", "echo", "delta", "charlie", "bravo", "alpha",
        ] {
            toolkit.register_schema(ToolSchema::new(name, "test tool"));
        }
        let schemas = toolkit.tool_schemas();
        let names: Vec<&str> = schemas.iter().map(|schema| schema.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel"]
        );
    }

    fn surface(
        groups_granted: Option<&[&str]>,
        tools_granted: Option<&[&str]>,
    ) -> crate::agent::CapabilitySurface {
        let set = |values: Option<&[&str]>| {
            values.map(|vs| {
                vs.iter()
                    .map(|v| v.to_string())
                    .collect::<std::collections::BTreeSet<_>>()
            })
        };
        crate::agent::CapabilitySurface::new(None, set(groups_granted), set(tools_granted))
    }

    #[test]
    fn a_capability_surface_trims_the_backend_schemas_the_model_sees() {
        let toolkit = Toolkit::new();
        toolkit.register_tool(Arc::new(crate::tool::FunctionTool::new(
            "web_read",
            "read",
            serde_json::json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("ok"))),
        )));
        toolkit.register_tool(Arc::new(crate::tool::FunctionTool::new(
            "execute",
            "run",
            serde_json::json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("ok"))),
        )));
        toolkit.register_tool(Arc::new(crate::tool::FunctionTool::new(
            "web_search",
            "search",
            serde_json::json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("ok"))),
        )));
        toolkit.create_tool_group("search", "search tools", true);
        toolkit.add_tool_to_group("search", "web_search");

        // No surface → nothing is trimmed (the pre-existing behaviour).
        let untrimmed = toolkit.tool_schemas_for_call(None, None);
        assert_eq!(untrimmed.len(), 3);

        let granted = surface(Some(&["search"]), Some(&["web_read"]));
        let names: Vec<String> = toolkit
            .tool_schemas_for_call(None, Some(&granted))
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["web_read", "web_search"]);

        // A deny-everything surface still keeps the framework meta tool.
        let toolkit = Toolkit::new();
        toolkit.register_tool(Arc::new(crate::tool::FunctionTool::new(
            "execute",
            "run",
            serde_json::json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("ok"))),
        )));
        toolkit.register_meta_tools();
        let denied = crate::agent::CapabilitySurface::deny_all();
        let names: Vec<String> = toolkit
            .tool_schemas_for_call(None, Some(&denied))
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(
            names,
            vec!["reset_equipped_tools"],
            "the system meta tool must survive a deny-all surface"
        );
    }

    #[tokio::test]
    async fn an_active_external_group_is_hidden_from_an_unrestricted_caller() {
        // #1953: an EXTERNAL group is a host-managed surface (sub-agent whitelists, host code).
        // Activating it must not add its tools to the parent agent's model-facing schemas, and
        // a call that names one must look like a missing tool rather than a permission error.
        let toolkit = Toolkit::new();
        toolkit.register_tool(Arc::new(crate::tool::FunctionTool::new(
            "spawn_worker",
            "host-managed",
            serde_json::json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("ok"))),
        )));
        toolkit.create_tool_group_with_scope(
            "worker",
            "host managed",
            true,
            crate::tool::ToolGroupScope::External,
        );
        toolkit.add_tool_to_group("worker", "spawn_worker");

        assert!(
            toolkit.tool_schemas_for_call(None, None).is_empty(),
            "the parent's surface must not carry the external tool"
        );
        let granted = surface(Some(&["worker"]), None);
        let visible: Vec<String> = toolkit
            .tool_schemas_for_call(None, Some(&granted))
            .into_iter()
            .map(|schema| schema.name)
            .collect();
        assert_eq!(
            visible,
            vec!["spawn_worker"],
            "a capability surface that grants the group still reaches the tool"
        );

        let call = ToolUseBlock::new("c1", "spawn_worker", crate::message::JsonMap::new());
        let error = toolkit
            .call_tool(&call, ToolExecutionContext::default())
            .await
            .expect_err("the unrestricted caller must not run it");
        assert!(
            error.to_string().contains("Tool not found"),
            "the rejection must not leak the tool's existence; got: {error}"
        );
    }

    fn echo_function_tool() -> Arc<dyn Tool> {
        Arc::new(crate::tool::FunctionTool::new(
            "echo",
            "echo",
            serde_json::json!({"type": "object"}),
            Box::new(|_, _| Ok(ToolResultBlock::text("ok"))),
        ))
    }

    #[tokio::test]
    async fn routing_a_tool_externally_marks_it_external() {
        let toolkit = Toolkit::new();
        toolkit.register_tool(echo_function_tool());
        assert!(!toolkit.is_external_tool("echo"));
        assert!(!toolkit.is_external_tool_with("echo", None));

        toolkit.route_externally("echo").expect("known tool routes");

        assert!(toolkit.is_external_tool("echo"));
        assert!(toolkit.is_external_tool_with("echo", None));
        let call = ToolUseBlock::new("c1", "echo", crate::message::JsonMap::new());
        let error = toolkit
            .call_tool(&call, ToolExecutionContext::default())
            .await
            .expect_err("the executor must short-circuit an externally routed tool");
        assert!(
            error
                .to_string()
                .contains("is external and cannot be executed"),
            "got: {error}"
        );
    }

    #[test]
    fn routing_an_unknown_tool_externally_is_rejected() {
        let toolkit = Toolkit::new();
        let error = toolkit
            .route_externally("ghost")
            .expect_err("an unknown name cannot be routed");
        assert!(
            error.to_string().contains("Unknown tool: ghost"),
            "got: {error}"
        );
    }

    #[test]
    fn external_routing_survives_a_copy_and_a_registration_refresh() {
        let toolkit = Toolkit::new();
        toolkit.register_tool(echo_function_tool());
        toolkit.route_externally("echo").expect("known tool routes");

        let copied = toolkit.copy();
        assert!(copied.is_external_tool("echo"));

        // The policy follows the name, not the instance registered under it.
        toolkit.register_tool(echo_function_tool());
        assert!(toolkit.is_external_tool("echo"));
    }

    #[test]
    fn schema_only_tools_stay_external_without_routing() {
        let toolkit = Toolkit::new();
        toolkit.register_schema(ToolSchema::new("provided", "host-provided"));
        assert!(toolkit.is_external_tool("provided"));
        assert!(toolkit.is_external_tool_with("provided", None));
    }
}
