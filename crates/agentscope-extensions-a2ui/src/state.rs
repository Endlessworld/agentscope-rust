//! Session- and run-scoped A2UI state: the surface registry (spec §7), the per-run holder and
//! the `AgentStateStore`-backed surface persistence, mirroring Java `A2uiSurfaceRegistry`,
//! `A2uiSurfaceState` and `A2uiRunState`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::message::JsonMap;
use agentscope_core::state::AgentStateStore;

use crate::config::A2uiConfig;
use crate::envelope::STATE_STORE_KEY_SURFACES;

/// Session id used when the run carries none (Java `"default"`).
const DEFAULT_SESSION_ID: &str = "default";

/// The scope a run belongs to: `(userId, sessionId)` as the tools and the middleware see it.
///
/// The middleware derives it from [`RuntimeContext`]; a tool derives it from the runtime JSON
/// map handed to its call (`sessionId` / `userId`), so both sides agree on the run-state key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunScope {
    user_id: Option<String>,
    session_id: String,
}

impl RunScope {
    /// Builds a scope, defaulting a missing/blank session id to `"default"`.
    pub fn new(user_id: Option<String>, session_id: Option<String>) -> Self {
        let user_id = user_id
            .map(|user| user.trim().to_string())
            .filter(|user| !user.is_empty());
        let session_id = session_id
            .map(|session| session.trim().to_string())
            .filter(|session| !session.is_empty())
            .unwrap_or_else(|| DEFAULT_SESSION_ID.to_string());
        Self {
            user_id,
            session_id,
        }
    }

    /// The scope of an agent call, read from its [`RuntimeContext`].
    pub fn from_context(ctx: &RuntimeContext) -> Self {
        Self::new(
            ctx.user_id().map(str::to_string),
            ctx.session_id().map(str::to_string),
        )
    }

    /// The scope of a tool call, read from the runtime JSON map (`sessionId` / `userId`).
    pub fn from_runtime(runtime: &JsonMap) -> Self {
        let user_id = runtime
            .get("userId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let session_id = runtime
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        Self::new(user_id, session_id)
    }

    /// The user id, when the run carries one.
    pub fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }

    /// The session id (never empty; `"default"` when absent).
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The map key identifying this scope's run holder.
    ///
    /// The user id is length-prefixed so ids containing `:` cannot collide
    /// (`("a:b", "c")` and `("a", "b:c")` stay distinct).
    pub fn key(&self) -> String {
        let user = self.user_id.as_deref().unwrap_or("");
        format!("{}:{user}:{}", user.len(), self.session_id)
    }
}

/// Mutable A2UI state scoped to one agent run (one user turn, all tool calls inside it).
///
/// Mirrors Java `A2uiRunState`: the holder remembers which surface the run owns and the envelope
/// the run last delivered, which makes "the surface of this turn" and "already delivered this
/// turn" well defined. The middleware installs a fresh holder at the start of every agent call
/// (`on_agent`).
#[derive(Debug, Default)]
pub struct A2uiRunState {
    inner: Mutex<RunStateInner>,
}

#[derive(Debug, Default)]
struct RunStateInner {
    surface_id: Option<String>,
    delivered_envelope: Option<String>,
}

impl A2uiRunState {
    /// Creates an empty holder.
    pub fn new() -> Self {
        Self::default()
    }

    /// The surface this run already owns, or `None` when it created none yet.
    pub fn surface_id(&self) -> Option<String> {
        self.lock().surface_id.clone()
    }

    /// Records the surface id the run owns.
    pub fn set_surface_id(&self, surface_id: &str) {
        self.lock().surface_id = Some(surface_id.to_string());
    }

    /// The envelope JSON this run last delivered, or `None`.
    pub fn delivered_envelope(&self) -> Option<String> {
        self.lock().delivered_envelope.clone()
    }

    /// Records what the run delivered, so a repeated request can be answered without rendering.
    pub fn delivered(&self, surface_id: &str, envelope: &str) {
        let mut inner = self.lock();
        inner.surface_id = Some(surface_id.to_string());
        inner.delivered_envelope = Some(envelope.to_string());
    }

    fn lock(&self) -> MutexGuard<'_, RunStateInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Upper bound on tracked per-run holders; inserting past this evicts the oldest holder.
const MAX_TRACKED_RUNS: usize = 256;

/// Shared registry of per-run holders, keyed by [`RunScope::key`].
///
/// Held by both the middleware and the installed tools (one instance per [`crate::A2uiExtension`]),
/// which is how the tools reach the run the middleware started.
#[derive(Debug, Default, Clone)]
pub struct A2uiRunStates {
    states: Arc<Mutex<RunStatesInner>>,
}

#[derive(Debug, Default)]
struct RunStatesInner {
    states: HashMap<String, Arc<A2uiRunState>>,
    order: VecDeque<String>,
}

impl RunStatesInner {
    fn insert(&mut self, key: String, value: Arc<A2uiRunState>) {
        if !self.states.contains_key(&key) {
            while self.states.len() >= MAX_TRACKED_RUNS {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.states.remove(&oldest);
            }
            self.order.push_back(key.clone());
        }
        self.states.insert(key, value);
    }
}

impl A2uiRunStates {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs a fresh holder for a new run, replacing any holder an earlier run left behind.
    pub fn begin(&self, key: &str) -> Arc<A2uiRunState> {
        let fresh = Arc::new(A2uiRunState::new());
        self.lock().insert(key.to_string(), Arc::clone(&fresh));
        fresh
    }

    /// Returns the run's holder, creating one when the middleware did not install it.
    pub fn install(&self, key: &str) -> Arc<A2uiRunState> {
        let mut inner = self.lock();
        if let Some(existing) = inner.states.get(key) {
            return Arc::clone(existing);
        }
        let fresh = Arc::new(A2uiRunState::new());
        inner.insert(key.to_string(), Arc::clone(&fresh));
        fresh
    }

    /// The run's holder, or `None` when no run was started for that scope.
    pub fn of(&self, key: &str) -> Option<Arc<A2uiRunState>> {
        self.lock().states.get(key).cloned()
    }

    fn lock(&self) -> MutexGuard<'_, RunStatesInner> {
        self.states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Session-level registry of A2UI surface ids, persisted under `AgentStateStore` key
/// [`STATE_STORE_KEY_SURFACES`]. Insertion order defines the surface ordinal used to derive ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct A2uiSurfaceState {
    #[serde(default)]
    surface_ids: Vec<String>,
}

impl A2uiSurfaceState {
    /// An empty registry.
    pub fn empty() -> Self {
        Self::default()
    }

    /// The recorded surface ids, in creation order.
    pub fn surface_ids(&self) -> &[String] {
        &self.surface_ids
    }

    /// A copy with `surface_id` appended; already-present ids keep the state unchanged.
    pub fn with_added(&self, surface_id: &str) -> Self {
        if self.surface_ids.iter().any(|known| known == surface_id) {
            return self.clone();
        }
        let mut next = self.surface_ids.clone();
        next.push(surface_id.to_string());
        Self { surface_ids: next }
    }
}

/// A resolved surface together with the flag telling whether this call created it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceRef {
    surface_id: String,
    newly_created: bool,
}

impl SurfaceRef {
    /// The surface id.
    pub fn surface_id(&self) -> &str {
        &self.surface_id
    }

    /// Whether this call created the surface (as opposed to updating a surface this run already
    /// owned).
    pub fn newly_created(&self) -> bool {
        self.newly_created
    }
}

/// Two-tier surface registry (spec §7): a run-scoped [`A2uiRunState`] holder plus a session-scoped
/// list persisted through [`AgentStateStore`] when one is available and persistence is enabled.
///
/// Surface ids are system-generated (`"s-" + first 8 hex chars of sha1(sessionId + ":" + ordinal)`)
/// and never exposed to the LLM schema.
#[derive(Clone)]
pub struct A2uiSurfaceRegistry {
    persist_enabled: bool,
    state_store: Option<Arc<dyn AgentStateStore>>,
    /// Serializes the load → save → set_surface_id critical section across concurrent runs.
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for A2uiSurfaceRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2uiSurfaceRegistry")
            .field("persist_enabled", &self.persist_enabled)
            .field("has_state_store", &self.state_store.is_some())
            .finish()
    }
}

impl A2uiSurfaceRegistry {
    /// Creates a registry; `state_store` backs the session-scoped surface list.
    pub fn new(config: &A2uiConfig, state_store: Option<Arc<dyn AgentStateStore>>) -> Self {
        Self {
            persist_enabled: config.surface_persist_enabled(),
            state_store,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Resolves the surface for this run, creating (and persisting) a new one when the run does
    /// not own a surface yet.
    pub async fn resolve_or_create(&self, scope: &RunScope, run: &A2uiRunState) -> SurfaceRef {
        if let Some(existing) = run.surface_id() {
            return SurfaceRef {
                surface_id: existing,
                newly_created: false,
            };
        }
        let _guard = self.lock.lock().await;
        if let Some(existing) = run.surface_id() {
            return SurfaceRef {
                surface_id: existing,
                newly_created: false,
            };
        }
        let state = self.load_state(scope).await;
        let surface_id = generate_surface_id(scope.session_id(), state.surface_ids().len());
        self.save_state(scope, &state.with_added(&surface_id)).await;
        run.set_surface_id(&surface_id);
        SurfaceRef {
            surface_id,
            newly_created: true,
        }
    }

    /// Loads the session's persisted surface registry (empty when unavailable or unreadable).
    pub async fn load_state(&self, scope: &RunScope) -> A2uiSurfaceState {
        let Some(store) = self.state_store.as_ref().filter(|_| self.persist_enabled) else {
            return A2uiSurfaceState::empty();
        };
        let value = store
            .get(
                scope.user_id(),
                scope.session_id(),
                STATE_STORE_KEY_SURFACES,
            )
            .await;
        match value {
            None => A2uiSurfaceState::empty(),
            Some(value) => match serde_json::from_value::<A2uiSurfaceState>(value) {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(
                        session = scope.session_id(),
                        %error,
                        "A2UI: unreadable surface state; degrading to empty"
                    );
                    A2uiSurfaceState::empty()
                }
            },
        }
    }

    async fn save_state(&self, scope: &RunScope, state: &A2uiSurfaceState) {
        let Some(store) = self.state_store.as_ref().filter(|_| self.persist_enabled) else {
            return;
        };
        match serde_json::to_value(state) {
            Ok(value) => {
                store
                    .save(
                        scope.user_id(),
                        scope.session_id(),
                        STATE_STORE_KEY_SURFACES,
                        value,
                    )
                    .await;
            }
            Err(error) => {
                tracing::warn!(
                    session = scope.session_id(),
                    %error,
                    "A2UI: failed to serialize surface state"
                );
            }
        }
    }
}

/// Derives the surface id for `ordinal` within `session_id` (Java `generateSurfaceId`).
pub fn generate_surface_id(session_id: &str, ordinal: usize) -> String {
    let digest = sha1_hex(&format!("{session_id}:{ordinal}"));
    format!("s-{}", &digest[..8])
}

/// Lower-case hex SHA-1 digest of `input` (used only for deterministic surface ids).
fn sha1_hex(input: &str) -> String {
    let data = input.as_bytes();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in message.chunks(64) {
        let mut w = [0u32; 80];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            let offset = index * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}",
        h[0], h[1], h[2], h[3], h[4]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::state::InMemoryAgentStateStore;
    use serde_json::json;

    fn scope() -> RunScope {
        RunScope::new(Some("user-1".to_string()), Some("sess-1".to_string()))
    }

    #[test]
    fn sha1_matches_the_standard_test_vector() {
        assert_eq!(sha1_hex("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(generate_surface_id("sess-1", 0).len(), 10);
        assert!(generate_surface_id("sess-1", 0).starts_with("s-"));
        assert_ne!(
            generate_surface_id("sess-1", 0),
            generate_surface_id("sess-1", 1)
        );
    }

    #[test]
    fn the_run_scope_key_agrees_between_the_context_and_the_tool_runtime() {
        let ctx = RuntimeContext::new()
            .with_session_id("sess-1")
            .with_user_id("user-1");
        assert_eq!(RunScope::from_context(&ctx).key(), "6:user-1:sess-1");
        let mut runtime = JsonMap::new();
        runtime.insert("sessionId".to_string(), json!("sess-1"));
        runtime.insert("userId".to_string(), json!("user-1"));
        assert_eq!(RunScope::from_runtime(&runtime).key(), "6:user-1:sess-1");
        assert_eq!(
            RunScope::new(None, None).key(),
            RunScope::from_runtime(&JsonMap::new()).key()
        );
        assert_eq!(RunScope::new(None, None).session_id(), "default");
    }

    #[tokio::test]
    async fn surface_ids_round_trip_through_the_agent_state_store() {
        let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
        let config = A2uiConfig::defaults();
        let registry = A2uiSurfaceRegistry::new(&config, Some(Arc::clone(&store)));
        let scope = scope();

        let first_run = A2uiRunState::new();
        let first = registry.resolve_or_create(&scope, &first_run).await;
        assert!(first.newly_created());
        assert_eq!(first.surface_id(), generate_surface_id("sess-1", 0));

        // Within one run the surface is reused, never re-created.
        let same = registry.resolve_or_create(&scope, &first_run).await;
        assert_eq!(same.surface_id(), first.surface_id());
        assert!(!same.newly_created());

        // A new run continues the session ordinal.
        let second = registry
            .resolve_or_create(&scope, &A2uiRunState::new())
            .await;
        assert!(second.newly_created());
        assert_eq!(second.surface_id(), generate_surface_id("sess-1", 1));

        let persisted = store
            .get(Some("user-1"), "sess-1", STATE_STORE_KEY_SURFACES)
            .await
            .expect("surface state must be persisted");
        assert_eq!(
            persisted,
            json!({"surfaceIds": [first.surface_id(), second.surface_id()]})
        );

        // A fresh registry reading the same store sees the same registry and ordinal.
        let reloaded = A2uiSurfaceRegistry::new(&config, Some(Arc::clone(&store)));
        let loaded = reloaded.load_state(&scope).await;
        assert_eq!(
            loaded.surface_ids(),
            &[
                first.surface_id().to_string(),
                second.surface_id().to_string()
            ]
        );
        let third = reloaded
            .resolve_or_create(&scope, &A2uiRunState::new())
            .await;
        assert_eq!(third.surface_id(), generate_surface_id("sess-1", 2));
    }

    #[tokio::test]
    async fn surface_persistence_can_be_disabled() {
        let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
        let config = A2uiConfig::builder().surface_persist_enabled(false).build();
        let registry = A2uiSurfaceRegistry::new(&config, Some(Arc::clone(&store)));
        let scope = scope();
        let surface = registry
            .resolve_or_create(&scope, &A2uiRunState::new())
            .await;
        assert_eq!(surface.surface_id(), generate_surface_id("sess-1", 0));
        assert!(store
            .get(Some("user-1"), "sess-1", STATE_STORE_KEY_SURFACES)
            .await
            .is_none());
        // Without persistence every new run starts from ordinal zero.
        let next = registry
            .resolve_or_create(&scope, &A2uiRunState::new())
            .await;
        assert_eq!(next.surface_id(), generate_surface_id("sess-1", 0));
    }

    #[test]
    fn a_new_run_gets_a_fresh_holder() {
        let states = A2uiRunStates::new();
        let first = states.begin("u:s");
        first.delivered("s-1", "{}");
        assert_eq!(
            states.install("u:s").delivered_envelope().as_deref(),
            Some("{}")
        );
        let second = states.begin("u:s");
        assert!(second.delivered_envelope().is_none());
        assert!(second.surface_id().is_none());
        assert!(states.of("other").is_none());
    }

    #[test]
    fn scopes_with_colons_do_not_share_a_run_state_key() {
        let left = RunScope::new(Some("a:b".to_string()), Some("c".to_string()));
        let right = RunScope::new(Some("a".to_string()), Some("b:c".to_string()));
        assert_ne!(left.key(), right.key());
    }

    #[test]
    fn the_run_state_registry_evicts_the_oldest_holder_past_its_cap() {
        let states = A2uiRunStates::new();
        for index in 0..MAX_TRACKED_RUNS {
            states.begin(&format!("scope-{index}"));
        }
        assert!(states.of("scope-0").is_some());
        states.begin("scope-new");
        assert!(states.of("scope-0").is_none());
        assert!(states.of("scope-1").is_some());
        assert!(states.of("scope-new").is_some());
    }

    #[test]
    fn repeated_begin_for_the_same_key_keeps_one_holder() {
        let states = A2uiRunStates::new();
        let first = states.begin("scope");
        let second = states.begin("scope");
        assert!(!Arc::ptr_eq(&first, &second));
        for index in 0..(MAX_TRACKED_RUNS - 1) {
            states.begin(&format!("other-{index}"));
        }
        assert!(states.of("scope").is_some());
        assert!(states.of("other-0").is_some());
        states.begin("one-more");
        assert!(states.of("scope").is_none());
    }

    #[tokio::test]
    async fn concurrent_runs_for_one_scope_get_distinct_surfaces() {
        let store: Arc<dyn AgentStateStore> = Arc::new(InMemoryAgentStateStore::new());
        let config = A2uiConfig::defaults();
        let registry = A2uiSurfaceRegistry::new(&config, Some(Arc::clone(&store)));
        let scope = scope();
        let first_run = A2uiRunState::new();
        let second_run = A2uiRunState::new();
        let (first, second) = tokio::join!(
            registry.resolve_or_create(&scope, &first_run),
            registry.resolve_or_create(&scope, &second_run)
        );
        assert_ne!(first.surface_id(), second.surface_id());
        let persisted = store
            .get(Some("user-1"), "sess-1", STATE_STORE_KEY_SURFACES)
            .await
            .expect("surface state must be persisted");
        assert_eq!(
            persisted,
            json!({"surfaceIds": [first.surface_id(), second.surface_id()]})
        );
    }
}
