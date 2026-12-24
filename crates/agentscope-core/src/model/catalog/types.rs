//! Catalog data model.
//!
//! The catalog is deliberately a set of owned, normalized values: it is built once per
//! refresh and only read afterwards, so request handling never has to parse or merge JSON.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::index::CatalogIndex;

/// Schema version of the on-disk normalized snapshot.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Default context window used when a model cannot be resolved.
pub use crate::model::context_windows::DEFAULT_CONTEXT_WINDOW;

/// Default output reservation used by the context compiler.
pub const DEFAULT_RESERVED_OUTPUT: usize = 8_192;

/// Maximum safety margin used by the context compiler.
pub const MAX_SAFETY_MARGIN: usize = 16_000;

/// Normalized modality set, for example `["text", "image"]`.
pub type ModalitySet = BTreeSet<String>;

/// Derived use-case labels, for example `["coding", "agentic"]`.
pub type UseCaseSet = BTreeSet<String>;

/// How the descriptor was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogConfidence {
    /// Provider-exact, bare-id-exact, or canonical match.
    Catalog,
    /// Normalized id or prefix consensus.
    Normalized,
    /// No match; defaults were used.
    Default,
}

impl Default for CatalogConfidence {
    fn default() -> Self {
        Self::Default
    }
}

/// Lifecycle state published by models.dev.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    /// Stable model.
    #[default]
    Active,
    Beta,
    Alpha,
    Deprecated,
}

/// A reasoning knob advertised by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReasoningOption {
    /// Reasoning can only be switched on/off.
    Toggle,
    /// Reasoning effort values, in catalog order after normalization.
    Effort { values: Vec<String> },
    /// Provider accepts a thinking-token budget.
    BudgetTokens,
}

/// Token pricing in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct Cost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
}

impl Eq for Cost {}

impl Hash for Cost {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.input.to_bits().hash(state);
        self.output.to_bits().hash(state);
        self.cache_read.to_bits().hash(state);
    }
}

/// Broad model category. Only `Chat` models are offered to chat sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModelKind {
    #[default]
    Chat,
    Embedding,
    Image,
    Speech,
    Transcription,
    Reranking,
    Video,
    Realtime,
    Decision,
    /// Unknown `type` value.
    #[serde(other)]
    Other,
}

impl ModelKind {
    /// Parses the optional `type` field from models.dev.
    pub fn from_type(value: Option<&str>) -> Self {
        match value.map(str::trim).filter(|v| !v.is_empty()) {
            None | Some("chat") => Self::Chat,
            Some("embedding") => Self::Embedding,
            Some("image") => Self::Image,
            Some("speech") => Self::Speech,
            Some("transcription") => Self::Transcription,
            Some("reranking") => Self::Reranking,
            Some("video") => Self::Video,
            Some("realtime") => Self::Realtime,
            Some("decision") => Self::Decision,
            Some(_) => Self::Other,
        }
    }
}

/// One normalized model entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDescriptor {
    /// Catalog key: `provider/model_id` (model ids may themselves contain `/`).
    pub key: String,
    /// Catalog provider id, for example `opencode-go`.
    pub provider: String,
    /// Provider-local model id, for example `deepseek-v4.1-flash`.
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub family: Option<String>,
    pub kind: ModelKind,
    /// Context window in tokens. `0` means not applicable/unknown.
    pub context_window: usize,
    /// Maximum output tokens. `0` means unspecified.
    pub max_output: usize,
    pub input_modalities: ModalitySet,
    pub output_modalities: ModalitySet,
    pub attachment: bool,
    pub reasoning: bool,
    pub reasoning_options: Vec<ReasoningOption>,
    /// Field used to pass reasoning content back, for example `reasoning_content`.
    pub interleaved_field: Option<String>,
    pub tool_call: bool,
    pub structured_output: Option<bool>,
    pub temperature: bool,
    pub status: ModelStatus,
    pub open_weights: bool,
    pub cost: Option<Cost>,
    /// Optional upstream canonical id, for example `deepseek/deepseek-v4.1-flash`.
    pub canonical: Option<String>,
    /// Derived labels; recomputed on refresh.
    pub use_cases: UseCaseSet,
    /// Content hash used to compute `CatalogEvent::changed_keys`.
    pub fingerprint: u64,
}

impl ModelDescriptor {
    /// Returns the context window when it is known.
    pub fn effective_context(&self) -> Option<usize> {
        (self.context_window > 0).then_some(self.context_window)
    }

    /// Whether the model can be used in a chat session.
    pub fn is_chat(&self) -> bool {
        self.kind == ModelKind::Chat
    }

    /// Default input allowance for this model.
    ///
    /// This mirrors the context compiler: reserve output tokens first, then apply a
    /// safety margin capped at [`MAX_SAFETY_MARGIN`]. `0` is returned for models
    /// whose window is not applicable.
    pub fn input_limit(&self, reserved_output: usize) -> usize {
        let window = self.context_window;
        if window == 0 {
            return 0;
        }
        let reserved = if self.max_output > 0 {
            reserved_output.min(self.max_output)
        } else {
            reserved_output
        };
        let safety = (window / 50).clamp(1_024, MAX_SAFETY_MARGIN);
        window.saturating_sub(reserved).saturating_sub(safety)
    }

    /// Recomputes the fingerprint from every field that can affect callers.
    pub fn recompute_fingerprint(&mut self) {
        let mut hasher = DefaultHasher::new();
        self.key.hash(&mut hasher);
        self.provider.hash(&mut hasher);
        self.id.hash(&mut hasher);
        self.name.hash(&mut hasher);
        self.description.hash(&mut hasher);
        self.family.hash(&mut hasher);
        self.kind.hash(&mut hasher);
        self.context_window.hash(&mut hasher);
        self.max_output.hash(&mut hasher);
        self.input_modalities.hash(&mut hasher);
        self.output_modalities.hash(&mut hasher);
        self.attachment.hash(&mut hasher);
        self.reasoning.hash(&mut hasher);
        self.reasoning_options.hash(&mut hasher);
        self.interleaved_field.hash(&mut hasher);
        self.tool_call.hash(&mut hasher);
        self.structured_output.hash(&mut hasher);
        self.temperature.hash(&mut hasher);
        self.status.hash(&mut hasher);
        self.open_weights.hash(&mut hasher);
        self.cost.hash(&mut hasher);
        self.canonical.hash(&mut hasher);
        self.use_cases.hash(&mut hasher);
        self.fingerprint = hasher.finish();
    }
}

/// Metadata for one downloaded source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInfo {
    /// Logical name: `models` or `api`.
    pub name: String,
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_at: DateTime<Utc>,
    pub checked_at: DateTime<Utc>,
    pub bytes: u64,
    pub sha256: Option<String>,
}

/// Immutable, normalized catalog snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    pub schema_version: u32,
    /// Incremented only when content changes; a `304` leaves it untouched.
    pub generation: u64,
    #[serde(default)]
    pub sources: Vec<SourceInfo>,
    #[serde(default)]
    pub entries: HashMap<String, Arc<ModelDescriptor>>,
    /// Built in memory after load; not persisted because it duplicates entries.
    #[serde(skip)]
    pub by_bare: HashMap<String, Vec<Arc<ModelDescriptor>>>,
    #[serde(skip)]
    pub by_provider: HashMap<String, Vec<Arc<ModelDescriptor>>>,
    #[serde(skip)]
    pub by_canonical: HashMap<String, Vec<Arc<ModelDescriptor>>>,
    /// Lazy lookup table (`catalog.v1.idx`). When present, `entries` may be empty and descriptors
    /// are read from the index on demand: the materialized table costs ~17 MB, the index ~0.6 MB.
    #[serde(skip)]
    pub index: Option<Arc<CatalogIndex>>,
    #[serde(default)]
    pub provider_api: HashMap<String, String>,
    /// Environment variables that carry a provider's credentials, from models.dev
    /// (`providers.<id>.env`). Used to discover already-configured providers at
    /// startup and to name the variable a `--setup` wizard can fall back to.
    #[serde(default)]
    pub provider_env: HashMap<String, Vec<String>>,
    pub fetched_at: DateTime<Utc>,
}

impl CatalogSnapshot {
    /// Empty snapshot used before the first successful refresh.
    pub fn empty() -> Self {
        Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            generation: 0,
            sources: Vec::new(),
            entries: HashMap::new(),
            by_bare: HashMap::new(),
            by_provider: HashMap::new(),
            by_canonical: HashMap::new(),
            provider_api: HashMap::new(),
            provider_env: HashMap::new(),
            fetched_at: Utc::now(),
            index: None,
        }
    }

    /// Rebuilds the lookup indices. Must be called after construction or deserialization.
    pub fn rebuild_indices(&mut self) {
        self.by_bare.clear();
        self.by_provider.clear();
        self.by_canonical.clear();
        for (key, descriptor) in &self.entries {
            self.by_bare
                .entry(descriptor.id.to_ascii_lowercase())
                .or_default()
                .push(Arc::clone(descriptor));
            self.by_provider
                .entry(descriptor.provider.clone())
                .or_default()
                .push(Arc::clone(descriptor));
            if let Some(canonical) = &descriptor.canonical {
                self.by_canonical
                    .entry(canonical.to_ascii_lowercase())
                    .or_default()
                    .push(Arc::clone(descriptor));
            }
            debug_assert_eq!(key, &descriptor.key);
        }
        for values in self.by_bare.values_mut() {
            values.sort_by(|a, b| a.key.cmp(&b.key));
        }
        for values in self.by_provider.values_mut() {
            values.sort_by(|a, b| a.id.cmp(&b.id));
        }
        for values in self.by_canonical.values_mut() {
            values.sort_by(|a, b| a.key.cmp(&b.key));
        }
    }

    /// Whether any lookup table is available: the materialized map or the lazy index.
    pub fn has_table(&self) -> bool {
        !self.entries.is_empty() || self.index.is_some()
    }

    /// A snapshot backed by the on-disk index: no descriptor is parsed until it is asked for.
    pub fn from_index(index: CatalogIndex) -> Self {
        let (schema_version, generation, sources, provider_api, provider_env, fetched_at) = {
            let meta = index.meta();
            (
                meta.schema_version,
                meta.generation,
                meta.sources.clone(),
                meta.provider_api.clone(),
                meta.provider_env.clone(),
                meta.fetched_at,
            )
        };
        Self {
            schema_version,
            generation,
            sources,
            entries: HashMap::new(),
            by_bare: HashMap::new(),
            by_provider: HashMap::new(),
            by_canonical: HashMap::new(),
            provider_api,
            provider_env,
            fetched_at,
            index: Some(Arc::new(index)),
        }
    }

    /// Returns a descriptor by exact catalog key, from whichever table backs this snapshot.
    pub fn get(&self, key: &str) -> Option<Arc<ModelDescriptor>> {
        match &self.index {
            Some(index) => index.get_key(key),
            None => self.entries.get(key).cloned(),
        }
    }

    /// Entries whose lowercased id matches, in catalog-key order (resolution steps 2 and 4).
    pub fn bare_candidates(&self, id_lower: &str) -> Vec<Arc<ModelDescriptor>> {
        match &self.index {
            Some(index) => index.bare_candidates(id_lower),
            None => self.by_bare.get(id_lower).cloned().unwrap_or_default(),
        }
    }

    /// Entries whose lowercased canonical id matches (resolution step 3).
    pub fn canonical_candidates(&self, canonical_lower: &str) -> Vec<Arc<ModelDescriptor>> {
        match &self.index {
            Some(index) => index
                .canonical_recs(canonical_lower)
                .into_iter()
                .filter_map(|rec| index.descriptor(rec))
                .collect(),
            None => self
                .by_canonical
                .get(canonical_lower)
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// Whether the catalog knows this provider id at all.
    pub fn has_provider(&self, provider: &str) -> bool {
        match &self.index {
            Some(index) => index.has_provider(provider),
            None => self.by_provider.contains_key(provider),
        }
    }

    /// Every entry of one provider, in id order.
    pub fn provider_models(&self, provider: &str) -> Vec<Arc<ModelDescriptor>> {
        match &self.index {
            Some(index) => index.provider_models(provider),
            None => self.by_provider.get(provider).cloned().unwrap_or_default(),
        }
    }

    /// Provider / id / kind / status for every entry, without parsing a descriptor when the index
    /// backs this snapshot -- what a model list or a provider picker needs.
    pub fn entries_summary(&self) -> Vec<EntrySummary<'_>> {
        match &self.index {
            Some(index) => index
                .entries()
                .map(|entry| EntrySummary {
                    provider: entry.provider,
                    id: entry.id,
                    kind: entry.kind,
                    status: entry.status,
                })
                .collect(),
            None => self
                .entries
                .values()
                .map(|descriptor| EntrySummary {
                    provider: &descriptor.provider,
                    id: &descriptor.id,
                    kind: descriptor.kind,
                    status: descriptor.status,
                })
                .collect(),
        }
    }

    /// Entries whose id is prefixed by `normalized`, or is a prefix of it, filtered to `providers`
    /// and ordered by catalog key -- the last resolution step.
    pub fn prefix_matches(
        &self,
        normalized: &str,
        providers: &[String],
    ) -> Vec<Arc<ModelDescriptor>> {
        if normalized.is_empty() {
            return Vec::new();
        }
        let matches = |id: &str, provider: &str| -> bool {
            if !providers.is_empty() && !providers.iter().any(|candidate| candidate == provider) {
                return false;
            }
            let id = id.to_ascii_lowercase();
            id != normalized && (id.starts_with(normalized) || normalized.starts_with(&id))
        };
        let mut candidates: Vec<Arc<ModelDescriptor>> = match &self.index {
            Some(index) => index
                .prefix_scan(normalized)
                .into_iter()
                .filter_map(|rec| {
                    let entry = index.entry_ref(rec);
                    if !matches(entry.id, entry.provider) {
                        return None;
                    }
                    index.descriptor(rec)
                })
                .collect(),
            None => self
                .entries
                .values()
                .filter(|descriptor| matches(&descriptor.id, &descriptor.provider))
                .cloned()
                .collect(),
        };
        candidates.sort_by(|left, right| left.key.cmp(&right.key));
        candidates
    }

    /// Union of `input_modalities` over every entry whose model id matches `model_id`.
    ///
    /// A local gateway namespaces the models it resells (`vendor/model`) and the same id is often
    /// resold by many catalog providers, so a provider-exact lookup can legitimately find nothing
    /// while the id itself is well known. Callers that only need media capabilities use this
    /// instead of reading "no entry" as "text only": leading `/`-separated segments are dropped
    /// in turn and the first id with entries wins. `None` means the catalog knows no entry at all.
    pub fn modalities_by_model_id(&self, model_id: &str) -> Option<ModalitySet> {
        if let Some(index) = &self.index {
            return index.modalities_by_model_id(model_id);
        }
        let mut id = model_id.trim();
        loop {
            if let Some(candidates) = self.by_bare.get(&id.to_ascii_lowercase()) {
                let mut modalities = ModalitySet::new();
                for candidate in candidates {
                    modalities.extend(candidate.input_modalities.iter().cloned());
                }
                if !modalities.is_empty() {
                    return Some(modalities);
                }
            }
            match id.split_once('/') {
                Some((_, rest)) if !rest.is_empty() => id = rest,
                _ => return None,
            }
        }
    }

    /// Returns all providers whose API host matches `base_url`.
    pub fn providers_for_host(&self, base_url: &str) -> Vec<&str> {
        let Some(host) = host_of(base_url) else {
            return Vec::new();
        };
        let mut providers: Vec<&str> = self
            .provider_api
            .iter()
            .filter(|(_, api)| host_of(api).as_deref() == Some(host.as_str()))
            .map(|(provider, _)| provider.as_str())
            .collect();
        providers.sort_unstable();
        providers
    }
}

/// One catalog entry in the shape the listing paths need, borrowed from whichever table backs
/// the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntrySummary<'a> {
    pub provider: &'a str,
    pub id: &'a str,
    pub kind: ModelKind,
    pub status: ModelStatus,
}

/// Content-change event published by the catalog.
#[derive(Debug, Clone)]
pub struct CatalogEvent {
    pub generation: u64,
    /// Keys whose descriptor was added, removed, or changed.
    pub changed_keys: Arc<HashSet<String>>,
}

impl CatalogEvent {
    /// Empty event for generation zero.
    pub fn empty() -> Self {
        Self {
            generation: 0,
            changed_keys: Arc::new(HashSet::new()),
        }
    }
}

/// How a model id was matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    ExactProvider,
    ExactBare,
    Canonical,
    Normalized,
    PrefixConsensus,
    /// Same id from several providers: the largest agreeing window, else the largest window.
    BareConsensus,
    Default,
}

/// Result of a catalog lookup.
#[derive(Debug, Clone)]
pub struct Resolution {
    pub descriptor: Option<Arc<ModelDescriptor>>,
    pub kind: MatchKind,
    /// Internal ranking score; card-facing code maps it to [`CatalogConfidence`].
    pub confidence: f32,
    pub provider: Option<String>,
}

impl Resolution {
    /// Default resolution for an unknown model.
    pub fn default_resolution() -> Self {
        Self {
            descriptor: None,
            kind: MatchKind::Default,
            confidence: 0.0,
            provider: None,
        }
    }

    /// Card-facing confidence.
    pub fn catalog_confidence(&self) -> CatalogConfidence {
        if self.confidence >= 0.9 {
            CatalogConfidence::Catalog
        } else if self.confidence >= 0.5 {
            CatalogConfidence::Normalized
        } else {
            CatalogConfidence::Default
        }
    }
}

/// Extracts a host from a URL without pulling a URL parser into hot paths.
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}
