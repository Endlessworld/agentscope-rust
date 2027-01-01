//! `AgentConfig` / `RuntimeAgentConfig` / `ModelConfig`, mirroring
//! `io.agentscope.extensions.scheduler.config`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use agentscope_core::middleware::Middleware;
use agentscope_core::model::Model;
use agentscope_core::tool::Toolkit;

/// Configuration contract for a model, mirroring Java `ModelConfig`.
///
/// Implementations convert themselves into an [`agentscope_core::model::Model`]
/// instance ready for agent execution.
pub trait ModelConfig: Send + Sync {
    /// The model name / identifier, for logging and routing.
    fn model_name(&self) -> &str;

    /// Creates the model instance described by this configuration.
    fn create_model(&self) -> Arc<dyn Model>;
}

/// A model config backed by an already-constructed [`Model`] instance.
///
/// In Java this role is filled by provider-specific configs such as
/// `DashScopeModelConfig`. Those providers live in the MODEL extension, which is
/// not yet migrated, so we accept a pre-built `Arc<dyn Model>` instead (see
/// tracker §4.2).
#[derive(Clone)]
pub struct StaticModelConfig {
    name: String,
    model: Arc<dyn Model>,
}

impl StaticModelConfig {
    /// Wraps a pre-built model with an explicit name.
    pub fn new(name: impl Into<String>, model: Arc<dyn Model>) -> Self {
        Self {
            name: name.into(),
            model,
        }
    }
}

impl ModelConfig for StaticModelConfig {
    fn model_name(&self) -> &str {
        &self.name
    }

    fn create_model(&self) -> Arc<dyn Model> {
        self.model.clone()
    }
}

/// Serializable agent metadata for scheduled tasks.
///
/// Mirrors Java `AgentConfig`: only serializable fields (`name`, `sys_prompt`,
/// and the model *name*). Runtime objects live in [`RuntimeAgentConfig`].
///
/// The JSON shape matches Java's Jackson output — `name` / `sysPrompt` /
/// `modelConfig` — so a config exported from the Java side deserializes here
/// (and vice versa); see [`model_name_wire`] for the model part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfig {
    /// The agent name; used as the task identifier and (in xxl-job) the handler name.
    pub name: String,
    /// Optional system prompt.
    #[serde(alias = "sys_prompt")]
    pub sys_prompt: Option<String>,
    /// The model name / identifier (serializable form of the model config).
    ///
    /// Java serializes the whole `ModelConfig` object (`{"modelName": …}`), so
    /// the name is stored inside that object; the bare-string and the older
    /// `model_name` forms are also accepted when reading.
    #[serde(rename = "modelConfig", alias = "model_name", with = "model_name_wire")]
    pub model_name: String,
}

/// Serde adapter for [`AgentConfig::model_name`].
///
/// Writes `{"modelName": <name>}` (Java `ModelConfig` bean shape; provider
/// fields such as `apiKey`/`stream` are not carried by this crate and are
/// ignored when reading) and also accepts a bare string.
mod model_name_wire {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Object {
            #[serde(rename = "modelName")]
            model_name: String,
        },
        Name(String),
    }

    pub fn serialize<S: Serializer>(name: &String, serializer: S) -> Result<S::Ok, S::Error> {
        Wire::Object {
            model_name: name.clone(),
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Object { model_name } => model_name,
            Wire::Name(name) => name,
        })
    }
}

impl AgentConfig {
    /// Creates a new builder.
    pub fn builder() -> AgentConfigBuilder {
        AgentConfigBuilder::default()
    }

    /// The agent name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The system prompt, if any.
    pub fn sys_prompt(&self) -> Option<&str> {
        self.sys_prompt.as_deref()
    }
    /// The model name.
    pub fn model_name(&self) -> &str {
        &self.model_name
    }
}

/// Builder for [`AgentConfig`].
#[derive(Debug, Clone, Default)]
pub struct AgentConfigBuilder {
    name: Option<String>,
    sys_prompt: Option<String>,
    model_name: Option<String>,
}

impl AgentConfigBuilder {
    /// Sets the agent name (required).
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
    /// Sets the system prompt.
    pub fn sys_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.sys_prompt = Some(prompt.into());
        self
    }
    /// Sets the model name (required).
    pub fn model_name(mut self, name: impl Into<String>) -> Self {
        self.model_name = Some(name.into());
        self
    }

    /// Sets the model name from a [`ModelConfig`].
    pub fn model_config(self, cfg: &dyn ModelConfig) -> Self {
        self.model_name(cfg.model_name())
    }

    /// Builds and validates the [`AgentConfig`].
    pub fn build(self) -> Result<AgentConfig, AgentConfigError> {
        let name = self.name.unwrap_or_default();
        if name.trim().is_empty() {
            return Err(AgentConfigError::EmptyName);
        }
        let model_name = self.model_name.unwrap_or_default();
        if model_name.trim().is_empty() {
            return Err(AgentConfigError::MissingModelConfig);
        }
        Ok(AgentConfig {
            name,
            sys_prompt: self.sys_prompt,
            model_name,
        })
    }
}

/// Validation error for [`AgentConfig`] / [`RuntimeAgentConfig`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentConfigError {
    /// Agent name must not be null or empty.
    #[error("Agent name must not be null or empty")]
    EmptyName,
    /// ModelConfig must not be null.
    #[error("ModelConfig must not be null")]
    MissingModelConfig,
    /// Model must not be null when building `RuntimeAgentConfig`.
    ///
    /// Message is byte-identical to Java `BaseScheduleAgentTask#createAgent`
    /// (`throw new IllegalArgumentException("Model cannot be null.")`).
    #[error("Model cannot be null.")]
    MissingModel,
}

/// Runtime agent configuration: serializable metadata plus non-serializable
/// runtime objects (`model`, `toolkit`, `middleware`).
///
/// Mirrors Java `RuntimeAgentConfig extends AgentConfig`; in Rust we **embed**
/// the `AgentConfig` (no class inheritance) and expose delegating accessors.
#[derive(Clone)]
pub struct RuntimeAgentConfig {
    meta: AgentConfig,
    model: Option<Arc<dyn Model>>,
    toolkit: Option<Toolkit>,
    middleware: Vec<Arc<dyn Middleware>>,
    /// Ordered skill repositories (low-to-high priority), read by scheduled runs through
    /// the tool-only `HarnessSkillMiddleware` (Java `RuntimeAgentConfig.skillRepositories`).
    #[cfg(feature = "harness")]
    skill_repositories: Vec<Arc<dyn agentscope_harness::agent::SkillRepository>>,
}

impl RuntimeAgentConfig {
    /// Creates a new builder.
    pub fn builder() -> RuntimeAgentConfigBuilder {
        RuntimeAgentConfigBuilder::default()
    }

    /// The embedded serializable metadata.
    pub fn meta(&self) -> &AgentConfig {
        &self.meta
    }
    /// The agent name.
    pub fn name(&self) -> &str {
        &self.meta.name
    }
    /// The system prompt, if any.
    pub fn sys_prompt(&self) -> Option<&str> {
        self.meta.sys_prompt.as_deref()
    }
    /// The model name.
    pub fn model_name(&self) -> &str {
        &self.meta.model_name
    }
    /// The runtime model, if configured.
    pub fn model(&self) -> Option<&Arc<dyn Model>> {
        self.model.as_ref()
    }
    /// The runtime toolkit, if configured.
    pub fn toolkit(&self) -> Option<&Toolkit> {
        self.toolkit.as_ref()
    }
    /// The runtime middleware chain.
    pub fn middleware(&self) -> &[Arc<dyn Middleware>] {
        &self.middleware
    }
    /// The ordered skill repositories attached to this config (empty unless
    /// [`Self::with_skill_repositories`] was used; mirrors Java `getSkillRepositories`).
    #[cfg(feature = "harness")]
    pub fn skill_repositories(&self) -> &[Arc<dyn agentscope_harness::agent::SkillRepository>] {
        &self.skill_repositories
    }

    /// Returns a copy of this config with `middleware` appended.
    ///
    /// Java exposes hooks as a mutable `CopyOnWriteArrayList` so a backend can
    /// attach one to an existing config (xxl-job appends its `PostReasoningEvent`
    /// log hook in `XxlJobAgentScheduler`). Rust configs are immutable, so the
    /// equivalent is a copy carrying the extra middleware: the caller's config
    /// keeps its original chain.
    pub fn with_middleware(&self, middleware: Arc<dyn Middleware>) -> Self {
        let mut next = self.clone();
        next.middleware.push(middleware);
        next
    }

    /// Returns a copy with the model replaced.
    pub fn with_model(&self, model: Arc<dyn Model>) -> Self {
        let mut next = self.clone();
        next.model = Some(model);
        next
    }

    /// Returns a copy with the skill repository list replaced.
    #[cfg(feature = "harness")]
    pub fn with_skill_repositories(
        &self,
        repositories: impl IntoIterator<Item = Arc<dyn agentscope_harness::agent::SkillRepository>>,
    ) -> Self {
        let mut next = self.clone();
        next.skill_repositories = repositories.into_iter().collect();
        next
    }
}

impl From<AgentConfig> for RuntimeAgentConfig {
    fn from(meta: AgentConfig) -> Self {
        Self {
            meta,
            model: None,
            toolkit: None,
            middleware: Vec::new(),
            #[cfg(feature = "harness")]
            skill_repositories: Vec::new(),
        }
    }
}

/// Builder for [`RuntimeAgentConfig`].
#[derive(Default)]
pub struct RuntimeAgentConfigBuilder {
    meta: Option<AgentConfig>,
    name: Option<String>,
    sys_prompt: Option<String>,
    model_name: Option<String>,
    model: Option<Arc<dyn Model>>,
    toolkit: Option<Toolkit>,
    middleware: Vec<Arc<dyn Middleware>>,
    #[cfg(feature = "harness")]
    skill_repositories: Vec<Arc<dyn agentscope_harness::agent::SkillRepository>>,
}

impl RuntimeAgentConfigBuilder {
    /// Sets the agent name (required).
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
    /// Sets the system prompt.
    pub fn sys_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.sys_prompt = Some(prompt.into());
        self
    }
    /// Sets the model name (required).
    pub fn model_name(mut self, name: impl Into<String>) -> Self {
        self.model_name = Some(name.into());
        self
    }
    /// Seeds metadata from an existing [`AgentConfig`].
    pub fn meta(mut self, meta: AgentConfig) -> Self {
        self.meta = Some(meta);
        self
    }
    /// Sets the runtime model (required in practice for execution).
    pub fn model(mut self, model: Arc<dyn Model>) -> Self {
        self.model = Some(model);
        self
    }
    /// Sets the runtime toolkit.
    pub fn toolkit(mut self, toolkit: Toolkit) -> Self {
        self.toolkit = Some(toolkit);
        self
    }
    /// Adds a middleware to the chain.
    pub fn middleware(mut self, mw: Arc<dyn Middleware>) -> Self {
        self.middleware.push(mw);
        self
    }

    /// Appends one skill repository (Java `RuntimeAgentConfig.Builder.skillRepository`).
    #[cfg(feature = "harness")]
    pub fn skill_repository(
        mut self,
        repository: Arc<dyn agentscope_harness::agent::SkillRepository>,
    ) -> Self {
        self.skill_repositories.push(repository);
        self
    }

    /// Replaces the skill repository list (Java `skillRepositories`, which clears first).
    #[cfg(feature = "harness")]
    pub fn skill_repositories(
        mut self,
        repositories: impl IntoIterator<Item = Arc<dyn agentscope_harness::agent::SkillRepository>>,
    ) -> Self {
        self.skill_repositories = repositories.into_iter().collect();
        self
    }

    /// Builds and validates the [`RuntimeAgentConfig`].
    pub fn build(self) -> Result<RuntimeAgentConfig, AgentConfigError> {
        let meta = match self.meta {
            Some(m) => m,
            None => AgentConfig::builder()
                .name(self.name.clone().unwrap_or_default())
                .model_name(self.model_name.clone().unwrap_or_default())
                .sys_prompt_opt(self.sys_prompt.clone())
                .build()?,
        };
        Ok(RuntimeAgentConfig {
            meta,
            model: self.model,
            toolkit: self.toolkit,
            middleware: self.middleware,
            #[cfg(feature = "harness")]
            skill_repositories: self.skill_repositories,
        })
    }
}

// Internal helper so `RuntimeAgentConfigBuilder` can forward an optional prompt.
impl AgentConfigBuilder {
    fn sys_prompt_opt(mut self, prompt: Option<String>) -> Self {
        self.sys_prompt = prompt;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_config_requires_name_and_model() {
        assert_eq!(
            AgentConfig::builder().build().unwrap_err(),
            AgentConfigError::EmptyName
        );
        assert_eq!(
            AgentConfig::builder().name("A").build().unwrap_err(),
            AgentConfigError::MissingModelConfig
        );
        let cfg = AgentConfig::builder()
            .name("MyAgent")
            .model_name("qwen-max")
            .sys_prompt("be nice")
            .build()
            .unwrap();
        assert_eq!(cfg.name(), "MyAgent");
        assert_eq!(cfg.sys_prompt(), Some("be nice"));
    }

    #[test]
    fn agent_config_serde_roundtrip() {
        let cfg = AgentConfig::builder()
            .name("A")
            .model_name("m")
            .build()
            .unwrap();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AgentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn reads_the_java_agent_config_json() {
        // Jackson bean output of Java `AgentConfig` + `DashScopeModelConfig`
        // (provider-specific fields are not carried by this crate and ignored).
        let json = r#"{"name":"ScheduledAssistant","modelConfig":{"apiKey":"sk","modelName":"qwen-max","stream":true},"sysPrompt":"be nice"}"#;
        let cfg: AgentConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.name(), "ScheduledAssistant");
        assert_eq!(cfg.model_name(), "qwen-max");
        assert_eq!(cfg.sys_prompt(), Some("be nice"));

        // Writing back produces the same Java shape.
        let out = serde_json::to_string(&cfg).unwrap();
        assert!(
            out.contains("\"modelConfig\":{\"modelName\":\"qwen-max\"}"),
            "json was {out}"
        );
        assert!(out.contains("\"sysPrompt\":\"be nice\""), "json was {out}");
    }

    #[test]
    fn runtime_config_embeds_meta() {
        let rt = RuntimeAgentConfig::builder()
            .name("A")
            .model_name("m")
            .sys_prompt("p")
            .build()
            .unwrap();
        assert_eq!(rt.name(), "A");
        assert_eq!(rt.meta().model_name, "m");
        assert!(rt.model().is_none());
    }

    #[test]
    fn runtime_config_from_agent_config() {
        let cfg = AgentConfig::builder()
            .name("A")
            .model_name("m")
            .build()
            .unwrap();
        let rt = RuntimeAgentConfig::from(cfg);
        assert_eq!(rt.name(), "A");
    }

    struct NoopMiddleware;

    impl Middleware for NoopMiddleware {}

    #[test]
    fn with_middleware_returns_a_copy_and_keeps_the_original() {
        let base = RuntimeAgentConfig::builder()
            .name("A")
            .model_name("m")
            .build()
            .unwrap();
        assert!(base.middleware().is_empty());

        let with_mw = base.with_middleware(Arc::new(NoopMiddleware));
        assert_eq!(with_mw.middleware().len(), 1);
        assert!(
            base.middleware().is_empty(),
            "with_middleware must not mutate the original config"
        );
    }

    #[cfg(feature = "harness")]
    #[test]
    fn skill_repositories_follow_the_java_append_and_replace_semantics() {
        use agentscope_harness::agent::skill::{AgentSkill, SkillRepo};
        use agentscope_harness::agent::SkillRepository;

        struct StubRepo(&'static str);

        impl SkillRepository for StubRepo {
            fn repo_id(&self) -> String {
                self.0.to_string()
            }
            fn source(&self) -> String {
                self.0.to_string()
            }
            fn repo_kind(&self) -> SkillRepo {
                SkillRepo::External {
                    source: self.0.to_string(),
                }
            }
            fn load(&self) -> Vec<AgentSkill> {
                Vec::new()
            }
        }

        let a: Arc<dyn SkillRepository> = Arc::new(StubRepo("a"));
        let b: Arc<dyn SkillRepository> = Arc::new(StubRepo("b"));
        let c: Arc<dyn SkillRepository> = Arc::new(StubRepo("c"));

        // A config from metadata carries no repositories.
        let from_meta = RuntimeAgentConfig::from(
            AgentConfig::builder()
                .name("A")
                .model_name("m")
                .build()
                .unwrap(),
        );
        assert!(from_meta.skill_repositories().is_empty());

        // `skill_repository` appends in order, keeping the caller's copy untouched.
        let one = RuntimeAgentConfig::builder()
            .name("A")
            .model_name("m")
            .skill_repository(a.clone())
            .skill_repository(b.clone())
            .build()
            .unwrap();
        let ids = |cfg: &RuntimeAgentConfig| -> Vec<String> {
            cfg.skill_repositories()
                .iter()
                .map(|repo| repo.repo_id())
                .collect()
        };
        assert_eq!(ids(&one), vec!["a", "b"]);

        // `skill_repositories` replaces the list (Java clears first).
        let two = RuntimeAgentConfig::builder()
            .name("A")
            .model_name("m")
            .skill_repository(a.clone())
            .skill_repositories(vec![c.clone(), b.clone()])
            .build()
            .unwrap();
        assert_eq!(ids(&two), vec!["c", "b"]);

        // An empty replacement clears the list.
        let cleared = RuntimeAgentConfig::builder()
            .name("A")
            .model_name("m")
            .skill_repository(a.clone())
            .skill_repositories(Vec::<Arc<dyn SkillRepository>>::new())
            .build()
            .unwrap();
        assert!(cleared.skill_repositories().is_empty());

        // Copy helpers carry the repositories along; `with_skill_repositories` replaces them.
        let with_mw = one.with_middleware(Arc::new(NoopMiddleware));
        assert_eq!(ids(&with_mw), vec!["a", "b"]);
        assert_eq!(ids(&one), vec!["a", "b"], "original config untouched");
        let replaced = with_mw.with_skill_repositories(vec![c.clone()]);
        assert_eq!(ids(&replaced), vec!["c"]);
        assert_eq!(ids(&with_mw), vec!["a", "b"]);
    }
}
