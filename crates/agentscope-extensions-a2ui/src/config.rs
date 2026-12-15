//! Configuration for the A2UI capability, mirroring Java `A2uiConfig`.
//!
//! All fields carry sensible defaults given by [`A2uiConfig::defaults`]; the builder normalizes
//! the component allowlist and the render timeout the same way Java does.

use std::time::Duration;

use crate::catalog::BASIC_CATALOG_RESOURCE;

/// Default upper bound on components per envelope.
pub const DEFAULT_MAX_COMPONENTS: usize = 50;
/// Default ReAct iteration bound of one render sub-agent run.
pub const DEFAULT_RENDER_MAX_ITERS: usize = 6;
/// Default wall-clock budget for one render sub-agent run.
pub const DEFAULT_RENDER_TIMEOUT: Duration = Duration::from_secs(90);

/// Configuration for the A2UI capability (Java `A2uiConfig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A2uiConfig {
    catalog_id: Option<String>,
    catalog_resource: String,
    max_components: usize,
    surface_persist_enabled: bool,
    render_prompt: Option<String>,
    render_max_iters: usize,
    render_timeout: Duration,
    catalog_in_prompt: bool,
    append_preference: Option<String>,
    catalog_components: Option<Vec<String>>,
    ask_user_question_a2ui: bool,
    return_direct: bool,
}

impl Default for A2uiConfig {
    fn default() -> Self {
        Self::defaults()
    }
}

impl A2uiConfig {
    /// All fields at their defaults.
    pub fn defaults() -> Self {
        Self::builder().build()
    }

    /// Starts a builder.
    pub fn builder() -> A2uiConfigBuilder {
        A2uiConfigBuilder::default()
    }

    /// Overrides the catalog document's own `catalogId`; `None` keeps the declared one.
    pub fn catalog_id(&self) -> Option<&str> {
        self.catalog_id.as_deref()
    }

    /// Catalog document source: bundled resource path, `http(s)` URL or local file path.
    pub fn catalog_resource(&self) -> &str {
        &self.catalog_resource
    }

    /// Component names the catalog is narrowed to, or `None` for the whole catalog.
    pub fn catalog_components(&self) -> Option<&[String]> {
        self.catalog_components.as_deref()
    }

    /// Whether the component catalog guide is composed into the render sub-agent's SYSTEM prompt.
    pub fn catalog_in_prompt(&self) -> bool {
        self.catalog_in_prompt
    }

    /// Upper bound on components per envelope.
    pub fn max_components(&self) -> usize {
        self.max_components
    }

    /// Whether the surface registry is persisted across runs via `AgentStateStore`.
    pub fn surface_persist_enabled(&self) -> bool {
        self.surface_persist_enabled
    }

    /// SYSTEM prompt for the render sub-agent; `None` = SDK default prompt.
    pub fn render_prompt(&self) -> Option<&str> {
        self.render_prompt.as_deref()
    }

    /// ReAct iteration bound of one render sub-agent run.
    pub fn render_max_iters(&self) -> usize {
        self.render_max_iters
    }

    /// Wall-clock budget for one render sub-agent run.
    pub fn render_timeout(&self) -> Duration {
        self.render_timeout
    }

    /// User UI preference appended to the hosting agent's and render sub-agent's system prompts.
    pub fn append_preference(&self) -> Option<&str> {
        self.append_preference.as_deref()
    }

    /// Whether `ask_user_question` renders questions as an A2UI form envelope (`true`) or
    /// suspends with the plain `{"questions":[...]}` JSON (`false`, default).
    pub fn ask_user_question_a2ui(&self) -> bool {
        self.ask_user_question_a2ui
    }

    /// Whether `a2ui_render` sets `returnDirect = true` (default `false`).
    pub fn return_direct(&self) -> bool {
        self.return_direct
    }

    /// Renders [`A2uiConfig::append_preference`] as a prompt block, or an empty string when unset.
    pub fn preference_block(&self) -> String {
        let Some(preference) = self.append_preference.as_deref() else {
            return String::new();
        };
        if preference.trim().is_empty() {
            return String::new();
        }
        format!(
            "\n\n## User UI preference\nThe user has stated a standing preference about the UI they see. Honor it in every surface you produce, unless it conflicts with the current request:\n- {}\n",
            preference.trim().replace('\n', "\n- ")
        )
    }
}

/// Builder for [`A2uiConfig`].
#[derive(Debug, Clone)]
pub struct A2uiConfigBuilder {
    catalog_id: Option<String>,
    catalog_resource: String,
    max_components: usize,
    surface_persist_enabled: bool,
    render_prompt: Option<String>,
    render_max_iters: usize,
    render_timeout: Duration,
    catalog_in_prompt: bool,
    append_preference: Option<String>,
    catalog_components: Option<Vec<String>>,
    ask_user_question_a2ui: bool,
    return_direct: bool,
}

impl Default for A2uiConfigBuilder {
    fn default() -> Self {
        Self {
            catalog_id: None,
            catalog_resource: BASIC_CATALOG_RESOURCE.to_string(),
            max_components: DEFAULT_MAX_COMPONENTS,
            surface_persist_enabled: true,
            render_prompt: None,
            render_max_iters: DEFAULT_RENDER_MAX_ITERS,
            render_timeout: DEFAULT_RENDER_TIMEOUT,
            catalog_in_prompt: true,
            append_preference: None,
            catalog_components: None,
            ask_user_question_a2ui: false,
            return_direct: false,
        }
    }
}

impl A2uiConfigBuilder {
    /// Overrides the catalog document's own `catalogId`.
    pub fn catalog_id(mut self, catalog_id: impl Into<String>) -> Self {
        self.catalog_id = Some(catalog_id.into());
        self
    }

    /// Sets the catalog document source.
    pub fn catalog_resource(mut self, catalog_resource: impl Into<String>) -> Self {
        self.catalog_resource = catalog_resource.into();
        self
    }

    /// Narrows the catalog to these component names. Blank names are skipped; an empty result
    /// keeps the whole catalog. Unknown names are rejected by
    /// [`A2uiCatalog::retain_components`](crate::catalog::A2uiCatalog::retain_components).
    pub fn catalog_components<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut kept: Vec<String> = Vec::new();
        for name in names {
            let trimmed = name.as_ref().trim();
            if !trimmed.is_empty() && !kept.iter().any(|existing| existing == trimmed) {
                kept.push(trimmed.to_string());
            }
        }
        self.catalog_components = if kept.is_empty() { None } else { Some(kept) };
        self
    }

    /// Upper bound on components per envelope.
    pub fn max_components(mut self, max_components: usize) -> Self {
        self.max_components = max_components;
        self
    }

    /// Whether the surface registry is persisted across runs.
    pub fn surface_persist_enabled(mut self, enabled: bool) -> Self {
        self.surface_persist_enabled = enabled;
        self
    }

    /// SYSTEM prompt for the render sub-agent.
    pub fn render_prompt(mut self, render_prompt: impl Into<String>) -> Self {
        self.render_prompt = Some(render_prompt.into());
        self
    }

    /// ReAct iteration bound of one render sub-agent run.
    pub fn render_max_iters(mut self, render_max_iters: usize) -> Self {
        self.render_max_iters = render_max_iters;
        self
    }

    /// Wall-clock budget for one render run; a zero duration falls back to 90 seconds.
    pub fn render_timeout(mut self, timeout: Duration) -> Self {
        self.render_timeout = if timeout.is_zero() {
            DEFAULT_RENDER_TIMEOUT
        } else {
            timeout
        };
        self
    }

    /// Whether the catalog guide is composed into the render sub-agent's SYSTEM prompt.
    pub fn catalog_in_prompt(mut self, catalog_in_prompt: bool) -> Self {
        self.catalog_in_prompt = catalog_in_prompt;
        self
    }

    /// User UI preference (free text, may be multi-line).
    ///
    /// Trust boundary: both targets are SYSTEM prompts, so pass host-authored static text resolved
    /// at wiring time — never the user's request content or anything assembled per request.
    pub fn append_preference(mut self, append_preference: impl Into<String>) -> Self {
        self.append_preference = Some(append_preference.into());
        self
    }

    /// Default payload shape of `ask_user_question` (`false` = plain JSON).
    pub fn ask_user_question_a2ui(mut self, ask_user_question_a2ui: bool) -> Self {
        self.ask_user_question_a2ui = ask_user_question_a2ui;
        self
    }

    /// When `true`, `a2ui_render` declares `returnDirect = true`.
    pub fn return_direct(mut self, return_direct: bool) -> Self {
        self.return_direct = return_direct;
        self
    }

    /// Finishes the configuration.
    pub fn build(self) -> A2uiConfig {
        A2uiConfig {
            catalog_id: self.catalog_id,
            catalog_resource: self.catalog_resource,
            max_components: self.max_components,
            surface_persist_enabled: self.surface_persist_enabled,
            render_prompt: self.render_prompt,
            render_max_iters: self.render_max_iters,
            render_timeout: self.render_timeout,
            catalog_in_prompt: self.catalog_in_prompt,
            append_preference: self.append_preference,
            catalog_components: self.catalog_components,
            ask_user_question_a2ui: self.ask_user_question_a2ui,
            return_direct: self.return_direct,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_java_contract() {
        let config = A2uiConfig::defaults();
        assert_eq!(config.catalog_id(), None);
        assert_eq!(config.catalog_resource(), BASIC_CATALOG_RESOURCE);
        assert_eq!(config.max_components(), 50);
        assert!(config.surface_persist_enabled());
        assert_eq!(config.render_prompt(), None);
        assert_eq!(config.render_max_iters(), 6);
        assert_eq!(config.render_timeout(), Duration::from_secs(90));
        assert!(config.catalog_in_prompt());
        assert_eq!(config.append_preference(), None);
        assert_eq!(config.catalog_components(), None);
        assert!(!config.ask_user_question_a2ui());
        assert!(!config.return_direct());
        assert_eq!(config.preference_block(), "");
    }

    #[test]
    fn the_config_allowlist_normalizes_names_and_defaults_to_the_whole_catalog() {
        let config = A2uiConfig::builder()
            .catalog_components(["Card", " Column ", "Text", ""])
            .build();
        let expected = vec!["Card".to_string(), "Column".to_string(), "Text".to_string()];
        assert_eq!(config.catalog_components(), Some(expected.as_slice()));
        assert_eq!(A2uiConfig::defaults().catalog_components(), None);
        assert_eq!(
            A2uiConfig::builder()
                .catalog_components(Vec::<&str>::new())
                .build()
                .catalog_components(),
            None
        );
        assert_eq!(
            A2uiConfig::builder()
                .catalog_components(["  "])
                .build()
                .catalog_components(),
            None
        );
    }

    #[test]
    fn builder_overrides_and_preference_block() {
        let config = A2uiConfig::builder()
            .catalog_id("agentscope.io:a2ui/basic")
            .catalog_resource("file:catalog.json")
            .max_components(12)
            .surface_persist_enabled(false)
            .render_prompt("render prompt")
            .render_max_iters(3)
            .render_timeout(Duration::from_secs(0))
            .catalog_in_prompt(false)
            .append_preference("Use dark mode\nKeep labels short")
            .ask_user_question_a2ui(true)
            .return_direct(true)
            .build();
        assert_eq!(config.catalog_id(), Some("agentscope.io:a2ui/basic"));
        assert_eq!(config.catalog_resource(), "file:catalog.json");
        assert_eq!(config.max_components(), 12);
        assert!(!config.surface_persist_enabled());
        assert_eq!(config.render_prompt(), Some("render prompt"));
        assert_eq!(config.render_max_iters(), 3);
        assert_eq!(config.render_timeout(), Duration::from_secs(90));
        assert!(!config.catalog_in_prompt());
        assert!(config.ask_user_question_a2ui());
        assert!(config.return_direct());
        assert_eq!(
            config.preference_block(),
            "\n\n## User UI preference\nThe user has stated a standing preference about the UI they see. Honor it in every surface you produce, unless it conflicts with the current request:\n- Use dark mode\n- Keep labels short\n"
        );
    }
}
