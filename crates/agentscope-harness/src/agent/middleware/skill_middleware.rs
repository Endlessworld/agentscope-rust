//! Skill middlewares, mirroring `HarnessSkillMiddleware`, `SkillUsageMiddleware`
//! and `SkillCuratorMiddleware`.
//!
//! `HarnessSkillMiddleware` injects the `<available_skills>` block into the system
//! prompt (rebuilt per call from the live repositories), `SkillUsageMiddleware`
//! records skill activity, and `SkillCuratorMiddleware` periodically runs the
//! background [`SkillCurator`].
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Error;
use agentscope_core::middleware::{
    AgentInput, EventStream, ExtensionPoint, Middleware, MiddlewareChain, Next,
};
use agentscope_core::tool::{ToolRequestConfig, Toolkit, TOOL_REQUEST_CONFIG_CONTEXT_KEY};
use futures::StreamExt;

use crate::agent::skill::curator::{SkillCurator, SkillUsageStore};
use crate::agent::skill::load_tool::{LazyLoadSkillTool, LoadSkillTool};
use crate::agent::skill::model::{AgentSkill, HarnessSkillEntry, SkillCatalog, SkillFilter};
use crate::agent::skill::promoter::SkillVisibilityFilter;
use crate::agent::skill::prompt::SkillPromptBuilder;
use crate::agent::skill::repository::SkillRepository;
use crate::agent::skill::shell_path::ShellPathPolicy;
use crate::agent::skill::stager::{self, RepoBound, SkillRepo};

/// Builds the visible skill entries from an ordered repository list, applying the
/// base [`SkillFilter`] and optional [`SkillVisibilityFilter`]. Higher-priority
/// repositories (later in the list) override earlier ones by `skillId`.
pub fn build_skill_entries(
    repos: &[Arc<dyn SkillRepository>],
    filter: &SkillFilter,
    visibility: Option<&Arc<dyn SkillVisibilityFilter>>,
) -> Vec<HarnessSkillEntry> {
    let mut by_id: HashMap<String, HarnessSkillEntry> = HashMap::new();
    for repo in repos {
        for skill in repo.load() {
            let name = skill.name().to_string();
            if !filter.is_allowed(&name) {
                continue;
            }
            if let Some(vis) = visibility {
                let candidate = crate::agent::skill::curator::build_candidate(
                    &name,
                    &skill.description(),
                    skill
                        .resources()
                        .get("SKILL.md")
                        .map(|s| s.as_str())
                        .unwrap_or(""),
                    skill.resources(),
                    5,
                );
                if !vis.is_visible(&candidate) {
                    continue;
                }
            }
            let id = skill.skill_id();
            by_id.insert(id, HarnessSkillEntry::new(skill));
        }
    }
    let mut entries: Vec<HarnessSkillEntry> = by_id.into_values().collect();
    entries.sort_by(|a, b| a.skill().skill_id().cmp(&b.skill().skill_id()));
    entries
}

/// Middleware injecting the available-skills prompt block, mirroring
/// `HarnessSkillMiddleware` (and its `frozen` variant).
pub struct HarnessSkillMiddleware {
    repos: Vec<Arc<dyn SkillRepository>>,
    filter: SkillFilter,
    visibility: Option<Arc<dyn SkillVisibilityFilter>>,
    shell_policy: ShellPathPolicy,
    workspace_root: Option<PathBuf>,
    frozen: bool,
    /// Tool-only mode (Java `DynamicSkillMiddleware.toolOnly`): no staged copies, no
    /// `files-root`, and the load tool reads the in-memory resource map.
    tool_only: bool,
    /// 惰性缓存：首次访问时才构建目录/索引，避免启动即全量读盘（嵌入式优化）。
    cache: std::sync::Mutex<SkillCache>,
}

/// 惰性构建的技能目录与索引缓存。
#[derive(Default)]
struct SkillCache {
    catalog: Option<SkillCatalog>,
    index: Option<HashMap<String, PathBuf>>,
    names: Option<HashMap<String, String>>,
    /// Tool-only mode only: `skillId -> in-memory skill` (its resource map backs the loader).
    skills: Option<HashMap<String, AgentSkill>>,
    /// 构建时各仓库的轻量新鲜度指纹（目录条目数 + 顶层 mtime）；变化则整份缓存失效。
    freshness: Option<u64>,
}

impl HarnessSkillMiddleware {
    pub fn new(
        repos: Vec<Arc<dyn SkillRepository>>,
        filter: SkillFilter,
        visibility: Option<Arc<dyn SkillVisibilityFilter>>,
        shell_policy: ShellPathPolicy,
        workspace_root: Option<PathBuf>,
    ) -> Self {
        Self {
            repos,
            filter,
            visibility,
            shell_policy,
            workspace_root,
            frozen: false,
            tool_only: false,
            cache: std::sync::Mutex::new(SkillCache::default()),
        }
    }

    /// Frozen variant (no dynamic skill promotion); mirrors `HarnessSkillMiddleware.frozen`.
    pub fn frozen(
        repos: Vec<Arc<dyn SkillRepository>>,
        filter: SkillFilter,
        visibility: Option<Arc<dyn SkillVisibilityFilter>>,
        shell_policy: ShellPathPolicy,
        workspace_root: Option<PathBuf>,
    ) -> Self {
        Self {
            repos,
            filter,
            visibility,
            shell_policy,
            workspace_root,
            frozen: true,
            tool_only: false,
            cache: std::sync::Mutex::new(SkillCache::default()),
        }
    }

    /// Tool-only variant (Java `DynamicSkillMiddleware.toolOnly`): skills are offered only
    /// through `load_skill_through_path`. Nothing is staged under the workspace, no
    /// `files-root` is published and no code-execution instructions are rendered; the load
    /// tool reads the skill's in-memory resource map (falling back to its origin directory).
    pub fn tool_only(repos: Vec<Arc<dyn SkillRepository>>) -> Self {
        Self::tool_only_with(repos, SkillFilter::all())
    }

    /// Tool-only variant with a base [`SkillFilter`].
    pub fn tool_only_with(repos: Vec<Arc<dyn SkillRepository>>, filter: SkillFilter) -> Self {
        Self {
            repos,
            filter,
            visibility: None,
            shell_policy: ShellPathPolicy::no_shell(),
            workspace_root: None,
            frozen: false,
            tool_only: true,
            cache: std::sync::Mutex::new(SkillCache::default()),
        }
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub fn is_tool_only(&self) -> bool {
        self.tool_only
    }

    /// The runtime loader tool name (Java `SkillToolFactory.LOAD_TOOL_NAME`).
    pub const LOADER_NAME: &'static str = LoadSkillTool::TOOL_NAME;

    /// Chain-level check (Java `DynamicSkillMiddleware.validatePromptMiddlewares`): a
    /// tool-only instance must be the only skill middleware participating in the system
    /// prompt, otherwise two instances would publish two repository lists.
    pub fn validate_prompt_middlewares(
        participants: &[&Arc<dyn Middleware>],
    ) -> std::result::Result<(), String> {
        let mut dynamic_count = 0usize;
        let mut has_tool_only = false;
        for mw in participants {
            let Some(skill_mw) = mw
                .as_any()
                .and_then(|any| any.downcast_ref::<HarnessSkillMiddleware>())
            else {
                continue;
            };
            dynamic_count += 1;
            has_tool_only |= skill_mw.tool_only;
        }
        if has_tool_only && dynamic_count > 1 {
            return Err(
                "Tool-only skills require one ordered repository list. Pass it to a single \
                 DynamicSkillMiddleware.toolOnly(...) instance."
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Convenience wrapper of [`Self::validate_prompt_middlewares`] over a whole chain.
    pub fn validate_prompt_chain(chain: &MiddlewareChain) -> std::result::Result<(), String> {
        let participants = chain.participants(ExtensionPoint::OnSystemPrompt);
        Self::validate_prompt_middlewares(&participants)
    }

    /// Per-call preconditions of tool-only mode (Java `validateToolOnlySkills`): the call
    /// must resolve `load_skill_through_path` to the local, ungrouped runtime loader with
    /// no preset `skillId` / `path`. Checked before any repository is read.
    ///
    /// The Java static `SkillHook` check has no Rust counterpart (there is no SkillHook).
    pub fn validate_tool_only_skills(
        &self,
        toolkit: &Toolkit,
        request_config: Option<&ToolRequestConfig>,
    ) -> std::result::Result<(), String> {
        if !self.tool_only {
            return Ok(());
        }
        let loader = Self::LOADER_NAME;
        let runtime_loader = toolkit.get_tool(loader).is_some_and(|tool| {
            tool.as_any()
                .is_some_and(|any| any.is::<LazyLoadSkillTool>())
        });
        if !runtime_loader {
            return Err(format!(
                "Skill repositories require the runtime loader '{loader}'. Remove the static \
                 SkillBox loader or rename the conflicting tool in the Toolkit or Hook."
            ));
        }
        let resolved = toolkit.get_tool_with(loader, request_config);
        let is_local = match (resolved, toolkit.get_tool(loader)) {
            (Some(resolved), Some(registered)) => Arc::ptr_eq(&resolved, &registered),
            _ => false,
        };
        if !is_local {
            return Err(format!(
                "Tool-only skills require the local '{loader}' tool. The request hides it or \
                 overrides it with an external tool."
            ));
        }
        if toolkit.is_external_tool(loader) {
            return Err(format!(
                "Skill repositories require a local '{loader}' tool. The configured loader is \
                 routed externally."
            ));
        }
        if !toolkit.tool_groups_for(loader).is_empty() {
            return Err(format!(
                "Skill repositories require an ungrouped '{loader}' tool so it stays available \
                 after tool group changes."
            ));
        }
        if toolkit.has_tool_preset_parameter(loader, "skillId")
            || toolkit.has_tool_preset_parameter(loader, "path")
        {
            return Err(format!(
                "Remove preset arguments 'skillId' and 'path' from '{loader}' so the model can \
                 select the skill and resource."
            ));
        }
        Ok(())
    }

    /// Tool-only mode: `skillId -> in-memory skill` (the loader's resource source).
    /// Empty outside tool-only mode so callers never fall back to resources by accident.
    pub fn load_resources(&self) -> HashMap<String, AgentSkill> {
        if !self.tool_only {
            return HashMap::new();
        }
        let mut guard = self.cache.lock().unwrap();
        self.revalidate_locked(&mut guard);
        if guard.skills.is_none() || guard.names.is_none() {
            self.scan_index(&mut guard);
        }
        guard.skills.clone().unwrap_or_default()
    }

    /// Returns the current catalog (used by the builder to wire the load tool).
    pub fn catalog(&self) -> SkillCatalog {
        SkillCatalog::of(build_skill_entries(
            &self.repos,
            &self.filter,
            self.visibility.as_ref(),
        ))
    }

    /// Builds the `skillId -> on-disk dir` index for `LoadSkillTool`.
    /// 惰性构建：首次调用时全量扫描并缓存，后续直接返回缓存。
    pub fn load_index(&self) -> HashMap<String, PathBuf> {
        let mut guard = self.cache.lock().unwrap();
        self.revalidate_locked(&mut guard);
        if let Some(index) = &guard.index {
            return index.clone();
        }
        self.scan_index(&mut guard);
        guard.index.clone().unwrap_or_default()
    }

    /// The `skillId -> skill name` map, so the load tool can apply name-based grants
    /// (`CapabilitySurface` speaks skill *names*, one entry covering every copy).
    pub fn load_name_index(&self) -> HashMap<String, String> {
        let mut guard = self.cache.lock().unwrap();
        self.revalidate_locked(&mut guard);
        if guard.names.is_none() {
            self.scan_index(&mut guard);
        }
        guard.names.clone().unwrap_or_default()
    }

    /// Combined cheap freshness stamp over every repository, or `None` when no repository can
    /// summarise itself (caches then never auto-invalidate, as before).
    fn repo_freshness(&self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut any = false;
        for repo in &self.repos {
            if let Some(stamp) = repo.freshness() {
                any = true;
                repo.repo_id().hash(&mut hasher);
                stamp.hash(&mut hasher);
            }
        }
        any.then(|| hasher.finish())
    }

    /// Drops the lazy cache when the repositories' freshness stamp changed.
    ///
    /// `invalidate()` alone only fires for writes made through `skill_manage`; a `SKILL.md`
    /// created or edited by another process would otherwise stay invisible for the whole agent
    /// lifetime (#2419 / #2420). The stamp is one `read_dir` per repository, never a re-read.
    fn revalidate_locked(&self, guard: &mut SkillCache) {
        let stamp = self.repo_freshness();
        if stamp.is_some() && guard.freshness.is_some() && guard.freshness != stamp {
            guard.catalog = None;
            guard.index = None;
            guard.names = None;
            guard.skills = None;
        }
        guard.freshness = stamp;
    }

    /// Scans every repository once and caches the on-disk index (or, in tool-only mode, the
    /// in-memory skills) plus the name map. Tool-only mode never asks a repository for a
    /// directory: `skill_dir` may materialize the skill on disk.
    fn scan_index(&self, guard: &mut SkillCache) {
        let mut index = HashMap::new();
        let mut names = HashMap::new();
        let mut skills = HashMap::new();
        for repo in &self.repos {
            for skill in repo.load() {
                let id = skill.skill_id();
                names.insert(id.clone(), skill.name().to_string());
                if self.tool_only {
                    skills.insert(id, skill);
                } else if let Some(dir) = repo.skill_dir(&skill.name()) {
                    index.insert(id, dir);
                }
            }
        }
        guard.index = Some(index);
        guard.names = Some(names);
        guard.skills = Some(skills);
    }

    /// 惰性构建并缓存渲染目录（首次 on_system_prompt 时才扫描磁盘）。
    pub fn cached_catalog(&self) -> SkillCatalog {
        let mut guard = self.cache.lock().unwrap();
        self.revalidate_locked(&mut guard);
        if let Some(catalog) = &guard.catalog {
            return catalog.clone();
        }
        let catalog = self.build_rendered_catalog();
        guard.catalog = Some(catalog.clone());
        catalog
    }

    /// 使缓存失效（技能写盘/删除后调用），下次访问时重新扫描。
    pub fn invalidate(&self) {
        let mut guard = self.cache.lock().unwrap();
        guard.catalog = None;
        guard.index = None;
        guard.names = None;
        guard.skills = None;
        guard.freshness = None;
    }

    /// Builds the catalog with shell-reachable `filesRoot` resolved per skill.
    fn build_rendered_catalog(&self) -> SkillCatalog {
        let entries = build_skill_entries(&self.repos, &self.filter, self.visibility.as_ref());
        if self.tool_only {
            // Tool-only: no staging, no `files-root` (Java `buildBox(agent, visible, null)`).
            return SkillCatalog::of(entries);
        }
        // No early return on an empty set: staging an empty visible set is what triggers
        // `garbage_collect_orphans`, so `.skills-cache` still drops a skill that was deleted
        // from its repository (#2664).
        let bound: Vec<RepoBound> = entries
            .iter()
            .map(|e| {
                let repo = if e.skill().source().is_empty() {
                    SkillRepo::Workspace
                } else {
                    SkillRepo::External {
                        source: e.skill().source().to_string(),
                    }
                };
                RepoBound::new(e.skill().clone(), repo)
            })
            .collect();
        let kinds: Vec<SkillRepo> = bound.iter().map(|b| b.repo.clone()).collect();
        // `resolve_source_namespaces` numbers *repositories*, so it must see each repository
        // once: handing it one entry per skill gave every skill of one repository its own
        // numbered folder (`user_1`, `user_2`, ...).
        let mut unique: Vec<SkillRepo> = Vec::new();
        for kind in &kinds {
            if !unique.contains(kind) {
                unique.push(kind.clone());
            }
        }
        let repo_ns = stager::resolve_source_namespaces(&unique);
        let ns: Vec<String> = kinds
            .iter()
            .map(|kind| {
                unique
                    .iter()
                    .position(|candidate| candidate == kind)
                    .and_then(|idx| repo_ns.get(idx).cloned())
                    .unwrap_or_default()
            })
            .collect();
        let stage_map =
            stager::stage(self.workspace_root.as_deref(), &bound, &ns).unwrap_or_default();

        let mut out = Vec::new();
        for e in &entries {
            let name = e.skill().name().to_string();
            let stage = stage_map.get(&name).cloned();
            let mut entry = e.clone();
            if let Some(root) = self.shell_policy.resolve(&name, stage.as_ref()) {
                entry = entry.with_files_root(root);
            }
            out.push(entry);
        }
        SkillCatalog::of(out)
    }
}

#[async_trait::async_trait]
impl Middleware for HarnessSkillMiddleware {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    /// Tool-only mode validates the call's loader preconditions before the core runs, i.e.
    /// before any repository or model is touched (Java validates in `onSystemPrompt`).
    fn on_agent(
        &self,
        ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        if !self.tool_only {
            return next(input);
        }
        if let Some(toolkit) = ctx.toolkit.as_ref() {
            let config = ctx.extension::<ToolRequestConfig>(TOOL_REQUEST_CONFIG_CONTEXT_KEY);
            if let Err(message) = self.validate_tool_only_skills(toolkit, config.as_deref()) {
                return Box::pin(futures::stream::once(
                    async move { Err(Error::Agent(message)) },
                ));
            }
        }
        next(input)
    }

    async fn on_system_prompt(&self, ctx: &RuntimeContext, current_prompt: String) -> String {
        if self.repos.is_empty() {
            return current_prompt;
        }
        let catalog = self.cached_catalog();
        if catalog.is_empty() {
            return current_prompt;
        }
        // Capability grant (Java `DynamicSkillMiddleware`): the visible catalog is
        // `SkillFilter` ∩ grant. The grant runs after the configuration intent and can only
        // narrow — a runtime overlay may widen the filter, never the authorization surface.
        let catalog = match agentscope_core::agent::capability_surface_from_context(ctx) {
            Some(surface) if !surface.is_unrestricted() => SkillCatalog::of(
                catalog
                    .all()
                    .iter()
                    .filter(|entry| {
                        surface.grants_skill(
                            entry.skill().name(),
                            Some(entry.skill().skill_id().as_str()),
                        )
                    })
                    .cloned()
                    .collect(),
            ),
            _ => catalog,
        };
        if catalog.is_empty() {
            return current_prompt;
        }
        let block = SkillPromptBuilder::new().render(&catalog, &self.filter);
        if block.is_empty() {
            current_prompt
        } else {
            format!("{current_prompt}\n\n{block}")
        }
    }
}

/// Middleware tracking skill usage, mirroring `SkillUsageMiddleware`.
pub struct SkillUsageMiddleware {
    usage_store: Arc<Mutex<dyn SkillUsageStore>>,
    skill_names: Vec<String>,
}

impl SkillUsageMiddleware {
    pub fn new(usage_store: Arc<Mutex<dyn SkillUsageStore>>, skill_names: Vec<String>) -> Self {
        Self {
            usage_store,
            skill_names,
        }
    }
}

impl Middleware for SkillUsageMiddleware {
    fn on_agent(
        &self,
        _ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        let names = self.skill_names.clone();
        let store = Arc::clone(&self.usage_store);
        let fut = async move {
            let text: String = input
                .messages
                .iter()
                .map(|m| m.text_content())
                .collect::<Vec<_>>()
                .join("\n");
            let mut guard = store.lock().unwrap();
            for n in &names {
                if text.contains(n) {
                    guard.touch_latest_activity(n);
                }
            }
            drop(guard);
            next(input)
        };
        Box::pin(futures::stream::once(fut).flatten())
    }
}

/// Middleware periodically running the background curator, mirroring
/// `SkillCuratorMiddleware`.
pub struct SkillCuratorMiddleware {
    curator: Arc<SkillCurator>,
}

impl SkillCuratorMiddleware {
    pub fn new(curator: Arc<SkillCurator>) -> Self {
        Self { curator }
    }

    pub fn curator(&self) -> &Arc<SkillCurator> {
        &self.curator
    }
}

impl Middleware for SkillCuratorMiddleware {
    fn on_agent(
        &self,
        _ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        let curator = Arc::clone(&self.curator);
        let fut = async move {
            if curator.should_run_now(chrono::Utc::now()).await {
                let _ = curator.run_once(chrono::Utc::now()).await;
            }
            next(input)
        };
        Box::pin(futures::stream::once(fut).flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::skill::repository::FileSystemSkillRepository;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("asr_mw_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_skill(dir: &std::path::Path, name: &str, body: &str) {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), body).unwrap();
    }

    /// 回归：load_index 必须把每个技能解析到磁盘目录（load_skill_through_path 的索引源）。
    /// 此前 FileSystemSkillRepository 未转发 skill_dir，导致索引为空、工具报 Unknown skillId。
    #[test]
    fn load_index_resolves_dirs_from_repos() {
        let root = temp_dir("index");
        write_skill(&root, "data", "# Data skill\n");
        let repo: Arc<dyn SkillRepository> =
            Arc::new(FileSystemSkillRepository::new(&root, "user"));
        let mw = HarnessSkillMiddleware::new(
            vec![repo],
            SkillFilter::all(),
            None,
            ShellPathPolicy::no_shell(),
            Some(root.clone()),
        );
        let index = mw.load_index();
        assert_eq!(index.len(), 1);
        let dir = index.get("data_user").expect("skill_dir must be indexed");
        assert!(dir.join("SKILL.md").is_file());
    }

    fn two_skill_middleware(tag: &str) -> (HarnessSkillMiddleware, std::path::PathBuf) {
        let root = temp_dir(tag);
        write_skill(&root, "pdf", "# PDF\n");
        write_skill(&root, "docx", "# DOCX\n");
        let repo: Arc<dyn SkillRepository> =
            Arc::new(FileSystemSkillRepository::new(&root, "user"));
        let mw = HarnessSkillMiddleware::new(
            vec![repo],
            SkillFilter::all(),
            None,
            ShellPathPolicy::no_shell(),
            Some(root.clone()),
        );
        (mw, root)
    }

    fn ctx_with_skills(names: &[&str]) -> RuntimeContext {
        let mut ctx = RuntimeContext::new().with_user_id("u1");
        ctx.extensions.insert_arc(
            agentscope_core::agent::CAPABILITY_SURFACE_CONTEXT_KEY,
            Arc::new(agentscope_core::agent::CapabilitySurface::new(
                Some(names.iter().map(|n| n.to_string()).collect()),
                None,
                None,
            )),
        );
        ctx
    }

    #[test]
    fn an_external_skill_write_invalidates_the_cached_catalog() {
        let (mw, root) = two_skill_middleware("freshness");
        assert_eq!(mw.cached_catalog().all().len(), 2);

        // Another process adds a skill: no `skill_manage` write callback runs here (#2419).
        write_skill(&root, "xlsx", "# XLSX\n");
        let catalog = mw.cached_catalog();
        assert_eq!(
            catalog.all().len(),
            3,
            "a skill added outside skill_manage must become visible"
        );
        assert!(catalog.all().iter().any(|e| e.skill().name() == "xlsx"));

        // Removing one is seen just as promptly.
        std::fs::remove_dir_all(root.join("xlsx")).unwrap();
        assert_eq!(mw.cached_catalog().all().len(), 2);
    }

    #[test]
    fn deleting_a_skill_collects_its_staged_cache_on_both_entry_paths() {
        let (mw, root) = two_skill_middleware("gc");
        assert_eq!(mw.cached_catalog().all().len(), 2);
        let cache = root.join(crate::agent::skill::stager::CACHE_DIR);
        let staged_pdf = cache.join("user").join("pdf");
        assert!(staged_pdf.join("SKILL.md").is_file());

        // Non-empty entry: the remaining skill's pass drops the orphan.
        std::fs::remove_dir_all(root.join("pdf")).unwrap();
        assert_eq!(mw.cached_catalog().all().len(), 1);
        assert!(
            !staged_pdf.exists(),
            "an orphan staged directory must be collected"
        );

        // Empty entry: deleting the last skill still runs orphan GC (#2664).
        std::fs::remove_dir_all(root.join("docx")).unwrap();
        assert!(mw.cached_catalog().is_empty());
        assert!(
            !cache.join("user").exists(),
            "an empty catalog must still clear the staging cache"
        );
    }

    #[tokio::test]
    async fn the_prompt_catalog_is_trimmed_by_the_capability_grant() {
        let (mw, _root) = two_skill_middleware("grant_prompt");
        // Without a surface both skills are offered.
        let prompt = mw
            .on_system_prompt(&RuntimeContext::new(), "base".to_string())
            .await;
        assert!(
            prompt.contains("pdf") && prompt.contains("docx"),
            "{prompt}"
        );

        // A granted name covers the copy from that source; the other skill disappears.
        let prompt = mw
            .on_system_prompt(&ctx_with_skills(&["pdf"]), "base".to_string())
            .await;
        assert!(prompt.contains("pdf"), "{prompt}");
        assert!(
            !prompt.contains("docx"),
            "an ungranted skill must not reach the prompt: {prompt}"
        );

        // An explicit empty grant keeps only the base prompt.
        let prompt = mw
            .on_system_prompt(&ctx_with_skills(&[]), "base".to_string())
            .await;
        assert_eq!(prompt, "base");
    }

    // ---- tool-only mode (SCHED-27) ------------------------------------------------

    /// In-memory repository whose `skill_dir` panics: tool-only mode must never ask for a
    /// directory (that is what makes the skill materialize on disk).
    struct MemorySkillRepo {
        skills: Vec<AgentSkill>,
    }

    impl SkillRepository for MemorySkillRepo {
        fn repo_id(&self) -> String {
            "mem".to_string()
        }
        fn source(&self) -> String {
            "mem".to_string()
        }
        fn repo_kind(&self) -> SkillRepo {
            SkillRepo::External {
                source: "mem".to_string(),
            }
        }
        fn load(&self) -> Vec<AgentSkill> {
            self.skills.clone()
        }
        fn skill_dir(&self, _name: &str) -> Option<PathBuf> {
            panic!("tool-only skills must not resolve a disk directory")
        }
    }

    fn report_skill() -> AgentSkill {
        AgentSkill::builder()
            .name("report")
            .source("mem")
            .description("Report skill")
            .add_resource("SKILL.md", "# Report instructions\n")
            .add_resource("data.txt", "repository content")
            .add_resource("scripts/run.py", "print(1)\n")
            .build()
    }

    #[tokio::test]
    async fn tool_only_skills_are_not_staged_and_carry_no_files_root() {
        let root = temp_dir("tool_only_prompt");
        write_skill(&root, "pdf", "# PDF\n");
        let repo: Arc<dyn SkillRepository> =
            Arc::new(FileSystemSkillRepository::new(&root, "user"));
        let mw = HarnessSkillMiddleware::tool_only(vec![repo]);
        assert!(mw.is_tool_only());

        let prompt = mw
            .on_system_prompt(&RuntimeContext::new(), "base".to_string())
            .await;
        assert!(prompt.contains("<name>pdf</name>"), "{prompt}");
        assert!(prompt.contains("<skill-id>pdf_user</skill-id>"), "{prompt}");
        assert!(
            !prompt.contains("</files-root>"),
            "tool-only must publish no files-root: {prompt}"
        );
        assert!(
            !prompt.contains("<code_execution>"),
            "tool-only must render no code-execution section: {prompt}"
        );

        let catalog = mw.cached_catalog();
        assert_eq!(catalog.all().len(), 1);
        assert!(catalog.all()[0].files_root().is_none());
        assert!(
            !root.join(crate::agent::skill::stager::CACHE_DIR).exists(),
            "tool-only mode must not materialize skills under .skills-cache"
        );
    }

    #[tokio::test]
    async fn tool_only_middleware_never_queries_skill_dirs() {
        // `MemorySkillRepo::skill_dir` panics: a catalog or index build must not call it.
        let repo: Arc<dyn SkillRepository> = Arc::new(MemorySkillRepo {
            skills: vec![report_skill()],
        });
        let mw = HarnessSkillMiddleware::tool_only(vec![repo]);
        assert_eq!(mw.cached_catalog().all().len(), 1);
        assert!(mw.load_index().is_empty());
        assert_eq!(
            mw.load_name_index().get("report_mem").map(String::as_str),
            Some("report")
        );
        assert_eq!(mw.load_resources().len(), 1);
        assert!(mw
            .load_resources()
            .get("report_mem")
            .unwrap()
            .resources()
            .contains_key("data.txt"));
    }

    #[tokio::test]
    async fn tool_only_load_tool_reads_the_resource_map() {
        use agentscope_core::message::JsonMap;
        use agentscope_core::tool::{Tool, ToolExecutionContext};

        let repo: Arc<dyn SkillRepository> = Arc::new(MemorySkillRepo {
            skills: vec![report_skill()],
        });
        let mw = Arc::new(HarnessSkillMiddleware::tool_only(vec![repo]));
        let tool = LazyLoadSkillTool::new(Arc::clone(&mw));
        let ctx = {
            let mut ctx = ToolExecutionContext::default();
            ctx.runtime
                .insert("agentId".to_string(), serde_json::json!("tool_only"));
            ctx.runtime
                .insert("sessionId".to_string(), serde_json::json!("mem-1"));
            ctx
        };
        let args = |skill_id: &str, path: Option<&str>| {
            let mut map = JsonMap::new();
            map.insert("skillId".to_string(), serde_json::json!(skill_id));
            if let Some(path) = path {
                map.insert("path".to_string(), serde_json::json!(path));
            }
            map
        };
        let text = |block: &agentscope_core::message::ToolResultBlock| {
            block
                .output
                .iter()
                .filter_map(|b| match b {
                    agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ")
        };

        // Default path is SKILL.md; a named resource reads from the map.
        let body = tool
            .call(args("report_mem", None), ctx.clone())
            .await
            .unwrap();
        assert_eq!(text(&body), "# Report instructions\n");
        let data = tool
            .call(args("report_mem", Some("data.txt")), ctx.clone())
            .await
            .unwrap();
        assert_eq!(text(&data), "repository content");
        // Re-reading the same file in the same session gives the short notice.
        let again = tool
            .call(args("report_mem", Some("data.txt")), ctx.clone())
            .await
            .unwrap();
        assert!(text(&again).contains("Already loaded"), "{}", text(&again));

        // A nested prefix lists like a directory; a miss is an error naming the skill.
        let listing = tool
            .call(args("report_mem", Some("scripts")), ctx.clone())
            .await
            .unwrap();
        assert_eq!(text(&listing), "Directory listing of scripts:\nrun.py");
        let missing = tool
            .call(args("report_mem", Some("nope.txt")), ctx.clone())
            .await
            .unwrap();
        assert_eq!(
            text(&missing),
            "Error: No such file: nope.txt in skill 'report_mem'"
        );
        let unknown = tool.call(args("nope", None), ctx.clone()).await.unwrap();
        assert_eq!(
            text(&unknown),
            "Error: Unknown skillId 'nope'. Available skills: report_mem"
        );
        // Path escape is refused before any read, as on the disk path.
        let escaped = tool
            .call(args("report_mem", Some("../secret")), ctx.clone())
            .await
            .unwrap();
        assert!(text(&escaped).contains("path must be a relative path within the skill"));
    }

    fn tool_only_mw() -> Arc<HarnessSkillMiddleware> {
        Arc::new(HarnessSkillMiddleware::tool_only(vec![]))
    }

    fn toolkit_with_runtime_loader(
        mw: &Arc<HarnessSkillMiddleware>,
    ) -> agentscope_core::tool::Toolkit {
        let tk = agentscope_core::tool::Toolkit::new();
        tk.register_tool(Arc::new(LazyLoadSkillTool::new(Arc::clone(mw))));
        tk
    }

    fn noop_middleware() -> Arc<dyn Middleware> {
        struct Noop;
        impl Middleware for Noop {}
        Arc::new(Noop)
    }

    #[test]
    fn a_clean_runtime_loader_passes_tool_only_validation() {
        let mw = tool_only_mw();
        let tk = toolkit_with_runtime_loader(&mw);
        assert_eq!(mw.validate_tool_only_skills(&tk, None), Ok(()));
        // A plain non-tool-only middleware never demands any loader.
        let plain = HarnessSkillMiddleware::new(
            vec![],
            SkillFilter::all(),
            None,
            ShellPathPolicy::no_shell(),
            None,
        );
        assert_eq!(
            plain.validate_tool_only_skills(&agentscope_core::tool::Toolkit::new(), None),
            Ok(())
        );
    }

    #[test]
    fn tool_only_validation_rejects_a_missing_or_conflicting_loader() {
        use agentscope_core::model::ToolSchema;
        use agentscope_core::tool::Toolkit;

        let mw = tool_only_mw();
        // No loader at all.
        let err = mw
            .validate_tool_only_skills(&Toolkit::new(), None)
            .unwrap_err();
        assert!(
            err.contains("runtime loader 'load_skill_through_path'"),
            "{err}"
        );

        // A same-named tool that is not the runtime loader (a schema-only external tool).
        let tk = Toolkit::new();
        tk.register_schema(ToolSchema::new(
            "load_skill_through_path",
            "external loader",
        ));
        let err = mw.validate_tool_only_skills(&tk, None).unwrap_err();
        assert!(
            err.contains("runtime loader 'load_skill_through_path'"),
            "{err}"
        );

        // A static LoadSkillTool instance is not the runtime loader either.
        let tk = Toolkit::new();
        tk.register_tool(Arc::new(LoadSkillTool::new(HashMap::new())));
        let err = mw.validate_tool_only_skills(&tk, None).unwrap_err();
        assert!(err.contains("Remove the static SkillBox loader"), "{err}");
    }

    #[test]
    fn tool_only_validation_rejects_a_hidden_or_overridden_loader() {
        use agentscope_core::model::ToolSchema;
        use agentscope_core::tool::{ToolMergeMode, ToolRequestConfig};

        let mw = tool_only_mw();
        let tk = toolkit_with_runtime_loader(&mw);

        // The call overrides the loader with an external tool.
        let cfg = ToolRequestConfig::from_schemas(
            vec![ToolSchema::new(
                "load_skill_through_path",
                "frontend loader",
            )],
            ToolMergeMode::MergeExternalPriority,
        )
        .unwrap();
        let err = mw.validate_tool_only_skills(&tk, Some(&cfg)).unwrap_err();
        assert!(
            err.contains("hides it or overrides it with an external tool"),
            "{err}"
        );

        // External-only hides the backend entirely.
        let cfg = ToolRequestConfig::from_schemas(vec![], ToolMergeMode::ExternalOnly).unwrap();
        let err = mw.validate_tool_only_skills(&tk, Some(&cfg)).unwrap_err();
        assert!(
            err.contains("hides it or overrides it with an external tool"),
            "{err}"
        );

        // The request config's NONE sentinel keeps the loader visible.
        assert_eq!(
            mw.validate_tool_only_skills(&tk, Some(&ToolRequestConfig::none())),
            Ok(())
        );
    }

    #[test]
    fn tool_only_validation_rejects_routed_grouped_or_preset_loaders() {
        use agentscope_core::message::JsonMap;
        use agentscope_core::tool::ToolGroup;

        let mw = tool_only_mw();

        // Routed externally.
        let tk = toolkit_with_runtime_loader(&mw);
        tk.route_externally("load_skill_through_path").unwrap();
        let err = mw.validate_tool_only_skills(&tk, None).unwrap_err();
        assert!(err.contains("routed externally"), "{err}");

        // Grouped (even when the group is inactive).
        let tk = toolkit_with_runtime_loader(&mw);
        tk.register_tool_group(
            ToolGroup::builder()
                .name("initial")
                .active(false)
                .add_tool("load_skill_through_path")
                .build(),
        );
        let err = mw.validate_tool_only_skills(&tk, None).unwrap_err();
        assert!(
            err.contains("ungrouped 'load_skill_through_path' tool"),
            "{err}"
        );

        // A preset on `skillId` or `path` hides the model's choice.
        for key in ["skillId", "path"] {
            let tk = toolkit_with_runtime_loader(&mw);
            let mut presets = JsonMap::new();
            presets.insert(key.to_string(), serde_json::json!("missing"));
            tk.set_preset_parameters("load_skill_through_path", presets);
            let err = mw.validate_tool_only_skills(&tk, None).unwrap_err();
            assert!(err.contains("Remove preset arguments"), "{key}: {err}");
        }

        // An unrelated preset (`sessionId`) is allowed.
        let tk = toolkit_with_runtime_loader(&mw);
        let mut presets = JsonMap::new();
        presets.insert("sessionId".to_string(), serde_json::json!("scheduled"));
        tk.set_preset_parameters("load_skill_through_path", presets);
        assert_eq!(mw.validate_tool_only_skills(&tk, None), Ok(()));
    }

    #[test]
    fn only_one_tool_only_skill_middleware_may_join_the_prompt_chain() {
        let mut chain = MiddlewareChain::new();
        chain.add_arc(Arc::new(HarnessSkillMiddleware::tool_only(vec![])));
        assert_eq!(
            HarnessSkillMiddleware::validate_prompt_chain(&chain),
            Ok(())
        );

        // A tool-only instance plus another (non-tool-only) skill middleware is refused.
        chain.add_arc(Arc::new(HarnessSkillMiddleware::new(
            vec![],
            SkillFilter::all(),
            None,
            ShellPathPolicy::no_shell(),
            None,
        )));
        let err = HarnessSkillMiddleware::validate_prompt_chain(&chain).unwrap_err();
        assert!(err.contains("one ordered repository list"), "{err}");

        // Two ordinary skill middlewares keep the previous behaviour.
        let mut chain = MiddlewareChain::new();
        for _ in 0..2 {
            chain.add(Box::new(HarnessSkillMiddleware::new(
                vec![],
                SkillFilter::all(),
                None,
                ShellPathPolicy::no_shell(),
                None,
            )));
        }
        assert_eq!(
            HarnessSkillMiddleware::validate_prompt_chain(&chain),
            Ok(())
        );

        // Two tool-only instances are refused as well.
        let mut chain = MiddlewareChain::new();
        chain.add_arc(Arc::new(HarnessSkillMiddleware::tool_only(vec![])));
        chain.add_arc(Arc::new(HarnessSkillMiddleware::tool_only(vec![])));
        assert!(HarnessSkillMiddleware::validate_prompt_chain(&chain).is_err());

        // An unrelated middleware does not count as a skill middleware.
        let mut chain = MiddlewareChain::new();
        chain.add_arc(Arc::new(HarnessSkillMiddleware::tool_only(vec![])));
        chain.add_arc(noop_middleware());
        assert_eq!(
            HarnessSkillMiddleware::validate_prompt_chain(&chain),
            Ok(())
        );
    }

    #[tokio::test]
    async fn tool_only_on_agent_fails_the_run_before_core_runs_on_a_broken_loader() {
        use agentscope_core::tool::ToolGroup;

        let next = || -> Next<AgentInput> {
            Box::new(|_input| {
                Box::pin(futures::stream::empty::<
                    agentscope_core::error::Result<agentscope_core::event::AgentEvent>,
                >())
            })
        };

        let mw = tool_only_mw();
        let tk = toolkit_with_runtime_loader(&mw);
        tk.register_tool_group(
            ToolGroup::builder()
                .name("g")
                .add_tool("load_skill_through_path")
                .build(),
        );
        let mut ctx = RuntimeContext::new();
        ctx.toolkit = Some(tk);
        let mut stream = mw.on_agent(&ctx, AgentInput::new(vec![]), next());
        match stream.next().await {
            Some(Err(Error::Agent(message))) => {
                assert!(message.contains("ungrouped"), "{message}")
            }
            other => panic!("expected an agent error, got {other:?}"),
        }

        // A hidden loader (request config) fails the run the same way.
        let cfg = agentscope_core::tool::ToolRequestConfig::from_schemas(
            vec![agentscope_core::model::ToolSchema::new(
                "load_skill_through_path",
                "frontend loader",
            )],
            agentscope_core::tool::ToolMergeMode::MergeExternalPriority,
        )
        .unwrap();
        let mut ctx = RuntimeContext::new();
        ctx.toolkit = Some(toolkit_with_runtime_loader(&mw));
        ctx.set_extension_arc(TOOL_REQUEST_CONFIG_CONTEXT_KEY, Arc::new(cfg));
        let mut stream = mw.on_agent(&ctx, AgentInput::new(vec![]), next());
        match stream.next().await {
            Some(Err(Error::Agent(message))) => {
                assert!(message.contains("hides it or overrides it"), "{message}")
            }
            other => panic!("expected an agent error, got {other:?}"),
        }

        // A clean loader hands the input through to the core.
        let mut ctx = RuntimeContext::new();
        ctx.toolkit = Some(toolkit_with_runtime_loader(&mw));
        let mut stream = mw.on_agent(&ctx, AgentInput::new(vec![]), next());
        assert!(stream.next().await.is_none());
    }
}
