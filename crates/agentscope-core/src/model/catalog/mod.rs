//! models.dev-backed model catalog.
//!
//! The catalog is a process-wide, read-mostly snapshot. Requests only read an
//! `Arc<CatalogSnapshot>`; refresh runs in the background and swaps the snapshot after an
//! atomic on-disk write. All lookup APIs are synchronous and never perform I/O.

pub mod config;
pub mod index;
pub mod refresh;
pub mod resolve;
pub mod source;
pub mod store;
pub mod types;
pub mod wrap;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use tokio::sync::{watch, Mutex};

use crate::Result;

pub use config::CatalogConfig;
pub use refresh::{CatalogFetcher, FetchResponse, FetchStatus, HttpFetcher};
pub use resolve::{resolve, ResolveRequest};
pub use store::CatalogStorage;
pub use types::{
    CatalogConfidence, CatalogEvent, CatalogSnapshot, Cost, EntrySummary, MatchKind, ModalitySet,
    ModelDescriptor, ModelKind, ModelStatus, ReasoningOption, Resolution, SourceInfo, UseCaseSet,
    CATALOG_SCHEMA_VERSION, DEFAULT_CONTEXT_WINDOW, DEFAULT_RESERVED_OUTPUT, MAX_SAFETY_MARGIN,
};
pub use wrap::{descriptor_for, CatalogAwareModel};

/// Result of one refresh attempt.
#[derive(Debug, Clone)]
pub enum RefreshOutcome {
    Updated {
        generation: u64,
        changed_keys: Arc<HashSet<String>>,
    },
    Unchanged,
    /// Another refresh is already running.
    Skipped,
    Disabled,
}

impl RefreshOutcome {
    pub fn generation(&self, fallback: u64) -> u64 {
        match self {
            Self::Updated { generation, .. } => *generation,
            _ => fallback,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResolveCacheKey {
    generation: u64,
    provider_key: Option<String>,
    model_id: String,
    base_url: Option<String>,
}

struct CatalogInner {
    config: CatalogConfig,
    storage: CatalogStorage,
    fetcher: Arc<dyn CatalogFetcher>,
    snapshot: RwLock<Arc<CatalogSnapshot>>,
    resolve_cache: RwLock<HashMap<ResolveCacheKey, Resolution>>,
    events: watch::Sender<Arc<CatalogEvent>>,
    refresh_lock: Mutex<()>,
    last_error: RwLock<Option<String>>,
    background_started: std::sync::atomic::AtomicBool,
}

/// Cheap, cloneable catalog handle.
#[derive(Clone)]
pub struct ModelCatalog {
    inner: Arc<CatalogInner>,
}

impl ModelCatalog {
    /// Builds a catalog and loads the cached table, if present.
    pub fn new(config: CatalogConfig) -> Self {
        let storage = CatalogStorage::new(config.cache_dir.clone());
        let snapshot = load_snapshot(&config, &storage);
        let fetcher = Arc::new(HttpFetcher::new(config.timeout));
        Self::build(config, storage, fetcher, snapshot)
    }

    /// Builds a catalog with an injected fetcher (tests, enterprise mirrors, fixtures).
    pub fn with_fetcher(config: CatalogConfig, fetcher: Arc<dyn CatalogFetcher>) -> Self {
        let storage = CatalogStorage::new(config.cache_dir.clone());
        let snapshot = load_snapshot(&config, &storage);
        let fetcher: Arc<dyn CatalogFetcher> = fetcher;
        Self::build(config, storage, fetcher, snapshot)
    }

    /// Builds a catalog from an already-normalized snapshot.
    pub fn from_snapshot(config: CatalogConfig, mut snapshot: CatalogSnapshot) -> Self {
        snapshot.rebuild_indices();
        let storage = CatalogStorage::new(config.cache_dir.clone());
        let fetcher = Arc::new(HttpFetcher::new(config.timeout));
        Self::build(config, storage, fetcher, Some(snapshot))
    }

    fn build(
        config: CatalogConfig,
        storage: CatalogStorage,
        fetcher: Arc<dyn CatalogFetcher>,
        snapshot: Option<CatalogSnapshot>,
    ) -> Self {
        let snapshot = Arc::new(snapshot.unwrap_or_else(CatalogSnapshot::empty));
        let (events, _) = watch::channel(Arc::new(CatalogEvent {
            generation: snapshot.generation,
            changed_keys: Arc::new(HashSet::new()),
        }));
        Self {
            inner: Arc::new(CatalogInner {
                config,
                storage,
                fetcher,
                snapshot: RwLock::new(snapshot),
                resolve_cache: RwLock::new(HashMap::new()),
                events,
                refresh_lock: Mutex::new(()),
                last_error: RwLock::new(None),
                background_started: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Process-wide default catalog.
    pub fn global() -> &'static ModelCatalog {
        Self::global_cell().get_or_init(|| {
            let catalog = ModelCatalog::new(CatalogConfig::from_env());
            // The application owns the async runtime; call
            // `spawn_background_refresh()` from its startup path so tests and
            // library users do not accidentally start network I/O.
            catalog
        })
    }

    /// The catalog only when something has already built it.
    ///
    /// `global()` builds the catalog, and building it parses the on-disk table (~15 MB for ~9k
    /// models). A capability query -- "what media does this model accept" -- must not be what
    /// pays that: an unknown answer is allowed to stay unknown (the media gate treats it as "may
    /// accept"), while the parsed table cannot be taken back from the allocator.
    pub fn global_if_loaded() -> Option<&'static ModelCatalog> {
        Self::global_cell().get()
    }

    fn global_cell() -> &'static OnceLock<ModelCatalog> {
        static GLOBAL: OnceLock<ModelCatalog> = OnceLock::new();
        &GLOBAL
    }

    /// Current immutable snapshot.
    pub fn snapshot(&self) -> Arc<CatalogSnapshot> {
        self.inner.snapshot.read().unwrap().clone()
    }

    /// Whether the full descriptor table is currently materialized.
    ///
    /// A lazy snapshot (see [`CatalogIndex`](super::index::CatalogIndex)) answers the same lookups
    /// from ~0.6 MB and reports `false` here: this answers "is the ~17 MB table resident".
    pub fn is_loaded(&self) -> bool {
        !self.snapshot().entries.is_empty()
    }

    /// Whether any table (materialized or lazy) can answer a lookup.
    pub fn has_table(&self) -> bool {
        self.snapshot().has_table()
    }

    /// Drops the materialized table, keeping a lazy view of the same generation (and the metadata
    /// that keeps the refresh schedule honest).
    ///
    /// A lazy snapshot answers every lookup from the on-disk index (~0.6 MB) instead of the table
    /// (~17 MB): the next listing or resolution reads one descriptor, not the whole file. Returns
    /// whether anything was released.
    pub fn release_snapshot(&self) -> bool {
        let current = self.snapshot();
        if current.entries.is_empty() {
            return false;
        }
        let released = self
            .lazy_view(current.generation)
            .unwrap_or_else(|| CatalogSnapshot {
                schema_version: current.schema_version,
                generation: current.generation,
                sources: current.sources.clone(),
                entries: HashMap::new(),
                by_bare: HashMap::new(),
                by_provider: HashMap::new(),
                by_canonical: HashMap::new(),
                provider_api: current.provider_api.clone(),
                provider_env: current.provider_env.clone(),
                fetched_at: current.fetched_at,
                index: None,
            });
        *self.inner.snapshot.write().unwrap() = Arc::new(released);
        // The cache holds `Resolution`s (and therefore descriptors) of the released table.
        self.inner.resolve_cache.write().unwrap().clear();
        true
    }

    /// A lazy snapshot of `generation`, when an index for exactly that generation is on disk.
    fn lazy_view(&self, generation: u64) -> Option<CatalogSnapshot> {
        if !self.inner.config.index {
            return None;
        }
        let index = self.inner.storage.open_index()?;
        (index.generation() == generation).then(|| CatalogSnapshot::from_index(index))
    }

    /// Loads the on-disk table when it is not resident. Returns whether a table is available.
    ///
    /// A released table is **not** silently substituted by the caller's static fallback: that
    /// would change capability values (context window, modalities) behind the host's back.
    pub fn ensure_loaded(&self) -> bool {
        if self.snapshot().has_table() {
            return true;
        }
        let Some(snapshot) = load_snapshot(&self.inner.config, &self.inner.storage) else {
            return false;
        };
        *self.inner.snapshot.write().unwrap() = Arc::new(snapshot);
        self.inner.resolve_cache.write().unwrap().clear();
        true
    }

    /// Current generation. `0` means no snapshot has ever been loaded.
    pub fn generation(&self) -> u64 {
        self.snapshot().generation
    }

    /// Subscribes to content-change events. The initial value is the current generation
    /// with an empty change set.
    pub fn subscribe(&self) -> watch::Receiver<Arc<CatalogEvent>> {
        self.inner.events.subscribe()
    }

    /// Effective configuration.
    pub fn config(&self) -> &CatalogConfig {
        &self.inner.config
    }

    /// Last refresh error, if any.
    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.read().unwrap().clone()
    }

    /// Whether the snapshot is older than the configured TTL.
    ///
    /// A released table (see [`release_snapshot`](Self::release_snapshot)) is **not** stale: the
    /// next listing re-parses the file, so a network refresh would be pure cost. Only a table that
    /// was never loaded reports stale.
    pub fn is_stale(&self) -> bool {
        let snapshot = self.snapshot();
        if !snapshot.has_table() {
            return snapshot.generation == 0;
        }
        let ttl = self.inner.config.ttl;
        let age = Utc::now()
            .signed_duration_since(snapshot.fetched_at)
            .to_std()
            .unwrap_or_default();
        age >= ttl
    }

    /// Resolves a model id against the current snapshot, using a small generation-scoped
    /// result cache.
    pub fn resolve(&self, request: &ResolveRequest<'_>) -> Resolution {
        // A released table is parsed again here instead of falling back to the caller's static
        // table, which would silently change capability values.
        self.ensure_loaded();
        let snapshot = self.snapshot();
        let key = ResolveCacheKey {
            generation: snapshot.generation,
            provider_key: request.provider_key.map(ToString::to_string),
            model_id: request.model_id.to_string(),
            base_url: request.base_url.map(ToString::to_string),
        };
        if let Some(cached) = self.inner.resolve_cache.read().unwrap().get(&key).cloned() {
            return cached;
        }
        let resolution = resolve::resolve(&snapshot, request);
        tracing::debug!(
            model = request.model_id,
            provider = request.provider_key.unwrap_or(""),
            base_url = request.base_url.unwrap_or(""),
            generation = snapshot.generation,
            kind = ?resolution.kind,
            confidence = resolution.confidence,
            catalog_key = resolution
                .descriptor
                .as_ref()
                .map(|descriptor| descriptor.key.as_str())
                .unwrap_or(""),
            context_window = resolution
                .descriptor
                .as_ref()
                .map(|descriptor| descriptor.context_window)
                .unwrap_or(0),
            "model catalog resolved"
        );
        let mut cache = self.inner.resolve_cache.write().unwrap();
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(key, resolution.clone());
        resolution
    }

    /// Input modalities reported for `model_id` by *any* provider in the catalog.
    ///
    /// The media gate needs one answer to "can this model take an image", and a local gateway
    /// rarely maps onto a catalog provider. `None` means the catalog knows nothing about the id,
    /// which is not the same as "text only". Only a resident table is consulted: a released one is
    /// re-parsed by the next listing, not from a capability question.
    pub fn input_modalities_by_model_id(&self, model_id: &str) -> Option<ModalitySet> {
        let snapshot = self.snapshot();
        if !snapshot.has_table() {
            return None;
        }
        snapshot.modalities_by_model_id(model_id)
    }

    /// Runs one refresh. Concurrent callers are skipped rather than queued.
    pub async fn refresh(&self) -> Result<RefreshOutcome> {
        if !self.inner.config.enabled {
            return Ok(RefreshOutcome::Disabled);
        }
        let _guard = match self.inner.refresh_lock.try_lock() {
            Ok(guard) => guard,
            Err(_) => return Ok(RefreshOutcome::Skipped),
        };
        let previous = self.snapshot();
        // A released table is a lazy snapshot: its `entries` map is empty and lookups go to the
        // index. `refresh` merges the flat source into the previous entries, so handing it the
        // lazy view would drop every entry that only the detailed source knows about. Re-read the
        // table when it is not materialized; that is the one moment the merge base is needed.
        let previous = if previous.entries.is_empty() && previous.has_table() {
            self.inner
                .storage
                .read_snapshot()
                .map(Arc::new)
                .unwrap_or(previous)
        } else {
            previous
        };
        let result = refresh::refresh(
            &self.inner.config,
            &self.inner.storage,
            self.inner.fetcher.as_ref(),
            previous.as_ref(),
        )
        .await;
        match result {
            Ok(result) => {
                let generation = result.snapshot.generation;
                *self.inner.snapshot.write().unwrap() = Arc::clone(&result.snapshot);
                self.inner.resolve_cache.write().unwrap().clear();
                *self.inner.last_error.write().unwrap() = None;
                let changed = !result.changed_keys.is_empty();
                let changed_keys = Arc::new(result.changed_keys);
                let _ = self.inner.events.send_replace(Arc::new(CatalogEvent {
                    generation,
                    changed_keys: Arc::clone(&changed_keys),
                }));
                if changed {
                    Ok(RefreshOutcome::Updated {
                        generation,
                        changed_keys,
                    })
                } else {
                    Ok(RefreshOutcome::Unchanged)
                }
            }
            Err(error) => {
                *self.inner.last_error.write().unwrap() = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Starts the background refresh loop once. Safe to call from any thread.
    pub fn spawn_background_refresh(&self) {
        use std::sync::atomic::Ordering;
        if !self.inner.config.enabled {
            return;
        }
        if self.inner.background_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.inner.background_started.store(false, Ordering::SeqCst);
            return;
        };
        let catalog = self.clone();
        handle.spawn(async move { catalog.refresh_loop().await });
    }

    async fn refresh_loop(&self) {
        if self.is_stale() {
            if let Err(error) = self.refresh().await {
                tracing::warn!(error = %error, "model catalog: initial refresh failed");
            }
        }
        loop {
            let ttl = self.inner.config.ttl;
            let sleep_for = if ttl.is_zero() {
                Duration::from_secs(60 * 60)
            } else {
                ttl + jitter(self.generation())
            };
            tokio::time::sleep(sleep_for).await;
            if let Err(error) = self.refresh().await {
                tracing::warn!(error = %error, "model catalog: scheduled refresh failed");
            }
        }
    }
}

/// Reads the cached table: the index first (a lazy snapshot costs ~0.6 MB instead of ~17 MB), then
/// the JSON. An install that predates the index pays the parse once and gets one written for the
/// next process.
fn load_snapshot(config: &CatalogConfig, storage: &CatalogStorage) -> Option<CatalogSnapshot> {
    if !config.enabled {
        return None;
    }
    if config.index {
        if let Some(index) = storage.open_index() {
            return Some(CatalogSnapshot::from_index(index));
        }
        let snapshot = storage.read_snapshot()?;
        if let Err(error) = storage.write_snapshot(&snapshot) {
            tracing::debug!(error = %error, "model catalog: could not write the index");
        }
        return Some(snapshot);
    }
    storage.read_snapshot()
}

fn jitter(seed: u64) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u64)
        .unwrap_or(0);
    Duration::from_secs(((nanos ^ seed.rotate_left(7)) % 600).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct FixtureFetcher {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl CatalogFetcher for FixtureFetcher {
        async fn fetch(
            &self,
            url: &str,
            _etag: Option<&str>,
            _max_bytes: usize,
        ) -> Result<FetchResponse> {
            self.calls.lock().unwrap().push(url.to_string());
            let body = if url.contains("models") {
                br#"{"p/m": {"limit": {"context": 100000}}}"#.to_vec()
            } else {
                br#"{"p": {"api": "https://example.test/v1", "models": {"m": {"reasoning": true}}}}"#
                    .to_vec()
            };
            Ok(FetchResponse {
                status: FetchStatus::Ok,
                body,
                etag: None,
                last_modified: None,
            })
        }
    }

    /// Fixture whose detailed source can be taken down mid-test.
    struct FailureSwitchFetcher {
        api_down: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl CatalogFetcher for FailureSwitchFetcher {
        async fn fetch(
            &self,
            url: &str,
            _etag: Option<&str>,
            _max_bytes: usize,
        ) -> Result<FetchResponse> {
            if url.contains("api") && self.api_down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::Error::Model("catalog: detailed source down".into()));
            }
            let body = if url.contains("models") {
                br#"{"p/m": {"limit": {"context": 100000}}}"#.to_vec()
            } else {
                br#"{"p": {"api": "https://example.test/v1", "models": {"m": {"reasoning": true}}}}"#
                    .to_vec()
            };
            Ok(FetchResponse {
                status: FetchStatus::Ok,
                body,
                etag: None,
                last_modified: None,
            })
        }
    }

    fn config() -> CatalogConfig {
        CatalogConfig {
            models_url: "mem://models".into(),
            api_url: "mem://api".into(),
            cache_dir: std::env::temp_dir()
                .join(format!("agentscope-catalog-unit-{}", uuid::Uuid::new_v4())),
            ..CatalogConfig::default()
        }
    }

    #[test]
    fn empty_catalog_defaults_to_256k() {
        let catalog = ModelCatalog::with_fetcher(
            config(),
            Arc::new(FixtureFetcher {
                calls: Mutex::new(Vec::new()),
            }),
        );
        let result = catalog.resolve(&ResolveRequest::new("unknown"));
        assert!(result.descriptor.is_none());
        assert_eq!(result.kind, MatchKind::Default);
        assert_eq!(catalog.generation(), 0);
    }

    #[tokio::test]
    async fn refresh_swaps_snapshot_and_bumps_generation() {
        let fetcher = Arc::new(FixtureFetcher {
            calls: Mutex::new(Vec::new()),
        });
        let catalog = ModelCatalog::with_fetcher(config(), fetcher);
        let outcome = catalog.refresh().await.unwrap();
        assert!(matches!(
            outcome,
            RefreshOutcome::Updated { generation: 1, .. }
        ));
        assert_eq!(catalog.generation(), 1);
        let result = catalog.resolve(&ResolveRequest::new("m"));
        assert_eq!(result.kind, MatchKind::ExactBare);
        assert!(result.descriptor.unwrap().reasoning);
    }

    #[tokio::test]
    async fn concurrent_refresh_is_skipped_not_queued() {
        let fetcher = Arc::new(FixtureFetcher {
            calls: Mutex::new(Vec::new()),
        });
        let catalog = ModelCatalog::with_fetcher(config(), fetcher);
        let guard = catalog.inner.refresh_lock.lock().await;
        let outcome = catalog.refresh().await.unwrap();
        assert!(matches!(outcome, RefreshOutcome::Skipped));
        drop(guard);
    }

    #[test]
    fn never_loaded_is_stale_and_nothing_to_release() {
        let catalog = ModelCatalog::with_fetcher(
            config(),
            Arc::new(FixtureFetcher {
                calls: Mutex::new(Vec::new()),
            }),
        );
        // Never loaded: stale, so the refresh path fetches; there is nothing to release.
        assert!(catalog.is_stale());
        assert!(!catalog.release_snapshot());
        assert!(!catalog.is_loaded());
    }

    #[tokio::test]
    async fn release_drops_the_table_and_resolves_from_the_index() {
        let catalog = ModelCatalog::with_fetcher(
            config(),
            Arc::new(FixtureFetcher {
                calls: Mutex::new(Vec::new()),
            }),
        );
        catalog.refresh().await.unwrap();
        assert!(catalog.is_loaded());
        let before = catalog.resolve(&ResolveRequest::new("m"));

        assert!(catalog.release_snapshot());
        assert!(!catalog.is_loaded());
        // Handing the table back leaves a lazy view of the same generation: lookups keep working
        // from the on-disk index instead of re-parsing the file.
        assert!(catalog.has_table());
        // Released on purpose is not stale: the index answers the next listing, while a network
        // refresh would be pure cost.
        assert!(!catalog.is_stale());
        // Metadata that keeps the refresh schedule honest survives.
        assert_eq!(catalog.generation(), 1);
        // Releasing an already released table is a no-op.
        assert!(!catalog.release_snapshot());

        // A released table is answered instead of silently falling back to the static table,
        // which would change capability values -- and without parsing the whole table again.
        let after = catalog.resolve(&ResolveRequest::new("m"));
        assert!(
            !catalog.is_loaded(),
            "a lazy lookup must not materialize the table"
        );
        assert_eq!(after.kind, before.kind);
        assert_eq!(
            serde_json::to_value(after.descriptor.as_deref()).unwrap(),
            serde_json::to_value(before.descriptor.as_deref()).unwrap()
        );
    }

    /// A refresh must not merge into a lazy snapshot: its `entries` map is empty, so every entry
    /// that only the detailed source knows about would quietly vanish from the new table. This is
    /// how a released table (the normal steady state) would shed the detailed rows on a refresh
    /// that cannot reach the detailed source.
    #[tokio::test]
    async fn refresh_after_release_keeps_entries_only_the_detailed_source_knows() {
        let fetcher = Arc::new(FailureSwitchFetcher {
            api_down: std::sync::atomic::AtomicBool::new(false),
        });
        let catalog = ModelCatalog::with_fetcher(config(), fetcher.clone());
        catalog.refresh().await.unwrap();
        let before = catalog.resolve(&ResolveRequest::new("m"));
        assert!(before.descriptor.as_ref().unwrap().reasoning);

        // Handing the table back leaves a lazy view of the same generation.
        assert!(catalog.release_snapshot());
        assert!(!catalog.is_loaded());

        // The detailed source is unreachable and its cached payload is gone, so the refresh falls
        // back to the previous table -- which the lazy snapshot no longer holds.
        catalog.inner.storage.remove_source("api");
        fetcher
            .api_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        catalog.refresh().await.unwrap();

        let after = catalog.resolve(&ResolveRequest::new("m"));
        assert_eq!(after.kind, MatchKind::ExactBare);
        assert!(
            after
                .descriptor
                .as_ref()
                .map(|d| d.reasoning)
                .unwrap_or(false),
            "a refresh against a released table must keep the detailed-only fields"
        );
    }

    /// An install that predates the index: the JSON is there, the index is not. The next process
    /// pays the parse once and leaves an index behind for the one after it.
    #[tokio::test]
    async fn an_install_without_an_index_pays_once_and_writes_one() {
        let config = config();
        let storage = CatalogStorage::new(config.cache_dir.clone());
        let built = ModelCatalog::with_fetcher(
            config.clone(),
            Arc::new(FixtureFetcher {
                calls: Mutex::new(Vec::new()),
            }),
        );
        built.refresh().await.unwrap();
        let index_path = storage.index_path();
        assert!(index_path.exists(), "a refresh writes the index");
        std::fs::remove_file(&index_path).unwrap();

        let reloaded = ModelCatalog::with_fetcher(
            config,
            Arc::new(FixtureFetcher {
                calls: Mutex::new(Vec::new()),
            }),
        );
        assert!(reloaded.is_loaded(), "the fallback parses the JSON");
        assert!(index_path.exists(), "and leaves an index for next time");
        assert_eq!(
            reloaded.resolve(&ResolveRequest::new("m")).kind,
            MatchKind::ExactBare
        );
    }
}
