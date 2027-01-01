//! Model-id resolution against a normalized snapshot.
//!
//! Priority is deliberately conservative: exact id first (provider, then bare, then
//! canonical), and only then normalization/prefix consensus. A `-free` variant may never
//! inherit a large paid window just because the `-free` suffix was stripped.

use std::sync::Arc;

use super::types::{
    CatalogSnapshot, MatchKind, ModelDescriptor, Resolution, DEFAULT_CONTEXT_WINDOW,
};

/// Inputs for one lookup.
#[derive(Debug, Clone, Copy)]
pub struct ResolveRequest<'a> {
    /// Local provider key (`Go`, `Zen`, ...), not necessarily a catalog provider id.
    pub provider_key: Option<&'a str>,
    /// Model id as configured locally; may include a `Provider/` prefix.
    pub model_id: &'a str,
    /// Local provider base URL, used to identify the catalog provider by host.
    pub base_url: Option<&'a str>,
    /// Local model ids for the provider, used to disambiguate shared API hosts.
    pub local_models: &'a [String],
}

impl<'a> ResolveRequest<'a> {
    /// Convenience constructor for callers without a local model list.
    pub fn new(model_id: &'a str) -> Self {
        Self {
            provider_key: None,
            model_id,
            base_url: None,
            local_models: &[],
        }
    }
}

/// Resolves one model id. Never fails: an unresolved id yields a default `Resolution`.
pub fn resolve(snapshot: &CatalogSnapshot, request: &ResolveRequest<'_>) -> Resolution {
    let raw = request.model_id.trim();
    if raw.is_empty() {
        return Resolution::default_resolution();
    }
    let resolution = resolve_steps(snapshot, request);
    if resolution.descriptor.is_some() {
        return resolution;
    }

    // 5.5) OpenRouter variant suffixes (`model:floor`, `model:free:nitro`, ...): the decorated
    //      id is not a catalog entry. Strip the suffixes and retry: routing variants only pick
    //      a provider, so the base model's metadata applies; a catalog variant (`:free`, ...)
    //      keeps its own entry when the catalog lists it and falls back to the base otherwise.
    if let Some(variant) = strip_variant_suffixes(raw) {
        if let Some(catalog_id) = variant.catalog_id {
            let relaxed = ResolveRequest {
                model_id: catalog_id.as_str(),
                ..*request
            };
            let result = resolve(snapshot, &relaxed);
            if result.descriptor.is_some() {
                return result;
            }
        }
        let relaxed = ResolveRequest {
            model_id: variant.base,
            ..*request
        };
        let result = resolve(snapshot, &relaxed);
        if let Some(descriptor) = &result.descriptor {
            if !(variant.stripped_free && descriptor.context_window > DEFAULT_CONTEXT_WINDOW) {
                return result;
            }
        }
    }

    // 6) Unknown gateway namespace: `workbuddy/deepseek-v4.1-flash` names a provider the catalog
    //    does not know, so `strip_namespace` left it on the id and every step above missed. Drop
    //    the unknown leading segment and retry on the tail; only when nothing matches there
    //    either does the caller get the 256k default. A catalog provider prefix is never dropped.
    let mut tail = raw;
    while let Some((prefix, rest)) = tail.split_once('/') {
        if rest.is_empty() || snapshot.has_provider(prefix) {
            break;
        }
        tail = rest;
        let relaxed = ResolveRequest {
            model_id: tail,
            ..*request
        };
        let result = resolve_steps(snapshot, &relaxed);
        if result.descriptor.is_some() {
            return result;
        }
    }
    resolution
}

fn resolve_steps(snapshot: &CatalogSnapshot, request: &ResolveRequest<'_>) -> Resolution {
    let raw = request.model_id.trim();
    let provider_candidates = provider_candidates(snapshot, request);
    let bare = strip_namespace(raw, request.provider_key, snapshot);
    let bare_lower = bare.to_ascii_lowercase();
    let raw_lower = raw.to_ascii_lowercase();

    // 1) provider-exact key.
    for provider in &provider_candidates {
        if let Some(descriptor) = snapshot.get(&format!("{provider}/{bare}")) {
            return found(&descriptor, MatchKind::ExactProvider, 1.0, Some(provider));
        }
        if bare != raw {
            if let Some(descriptor) = snapshot.get(&format!("{provider}/{raw}")) {
                return found(&descriptor, MatchKind::ExactProvider, 1.0, Some(provider));
            }
        }
    }

    // 2) bare exact (only when it is unambiguous).
    let bare_candidates = snapshot.bare_candidates(&bare_lower);
    if bare_candidates.len() == 1 {
        return found(&bare_candidates[0], MatchKind::ExactBare, 0.95, None);
    }
    if let Some(descriptor) = pick_provider(&bare_candidates, &provider_candidates) {
        return found(descriptor, MatchKind::ExactProvider, 0.95, None);
    }
    if let Some(descriptor) = consensus_window(&bare_candidates) {
        return found(&descriptor, MatchKind::BareConsensus, 0.7, None);
    }

    // 3) canonical id (only after exact matches).
    let canonical_candidates = snapshot.canonical_candidates(&raw_lower);
    if canonical_candidates.len() == 1 {
        return found(&canonical_candidates[0], MatchKind::Canonical, 0.9, None);
    }
    if let Some(descriptor) = pick_provider(&canonical_candidates, &provider_candidates) {
        return found(descriptor, MatchKind::Canonical, 0.9, None);
    }

    // 4) normalized id. `-free` is only stripped here, never before exact matching.
    let (normalized, stripped_free) = normalize_for_match(&bare_lower, request.provider_key);
    if !normalized.is_empty() && normalized != bare_lower {
        let candidates = snapshot.bare_candidates(&normalized);
        if let Some(descriptor) = unique_or_provider(&candidates, &provider_candidates) {
            if !(stripped_free && descriptor.context_window > DEFAULT_CONTEXT_WINDOW) {
                return found(descriptor, MatchKind::Normalized, 0.7, None);
            }
        }
        let candidates = snapshot.canonical_candidates(&normalized);
        if let Some(descriptor) = unique_or_provider(&candidates, &provider_candidates) {
            if !(stripped_free && descriptor.context_window > DEFAULT_CONTEXT_WINDOW) {
                return found(descriptor, MatchKind::Normalized, 0.7, None);
            }
        }
    }

    // 5) prefix consensus. Require at least two candidates so a single lookalike
    //    (`m2.5` vs `m2.5-highspeed`) cannot silently redefine a model.
    let candidates = snapshot.prefix_matches(&normalized, &provider_candidates);
    if candidates.len() >= 2 {
        let first = &candidates[0];
        if candidates.iter().all(|candidate| {
            candidate.context_window == first.context_window
                && candidate.max_output == first.max_output
        }) {
            return found(first, MatchKind::PrefixConsensus, 0.55, None);
        }
    }

    Resolution::default_resolution()
}

fn found(
    descriptor: &Arc<ModelDescriptor>,
    kind: MatchKind,
    confidence: f32,
    provider: Option<&str>,
) -> Resolution {
    Resolution {
        descriptor: Some(Arc::clone(descriptor)),
        kind,
        confidence,
        provider: provider.map(ToString::to_string),
    }
}

/// Picks one window when several providers publish the same model id: the largest agreeing
/// subset (same `context_window` and `max_output`) wins; when no window has a unique majority,
/// the widest context window (then the largest output cap) wins.
fn consensus_window(candidates: &[Arc<ModelDescriptor>]) -> Option<Arc<ModelDescriptor>> {
    if candidates.is_empty() {
        return None;
    }
    let mut groups: Vec<((usize, usize), usize)> = Vec::new();
    for candidate in candidates {
        let window = (candidate.context_window, candidate.max_output);
        match groups.iter_mut().find(|(seen, _)| *seen == window) {
            Some((_, count)) => *count += 1,
            None => groups.push((window, 1)),
        }
    }
    let max_count = groups.iter().map(|(_, count)| *count).max().unwrap_or(0);
    let leaders: Vec<(usize, usize)> = groups
        .iter()
        .filter(|(_, count)| *count == max_count)
        .map(|(window, _)| *window)
        .collect();
    if max_count > 1 && leaders.len() == 1 {
        let window = leaders[0];
        return candidates
            .iter()
            .find(|candidate| (candidate.context_window, candidate.max_output) == window)
            .cloned();
    }
    candidates
        .iter()
        .max_by_key(|candidate| (candidate.context_window, candidate.max_output))
        .cloned()
}

fn unique_or_provider<'a>(
    candidates: &'a [Arc<ModelDescriptor>],
    providers: &[String],
) -> Option<&'a Arc<ModelDescriptor>> {
    if candidates.len() == 1 {
        return candidates.first();
    }
    pick_provider(candidates, providers)
}

fn pick_provider<'a>(
    candidates: &'a [Arc<ModelDescriptor>],
    providers: &[String],
) -> Option<&'a Arc<ModelDescriptor>> {
    if providers.is_empty() {
        return None;
    }
    let mut found = None;
    for candidate in candidates {
        if providers.iter().any(|p| p == &candidate.provider) {
            if found.is_some() {
                return None;
            }
            found = Some(candidate);
        }
    }
    found
}

fn prefix_candidates(
    snapshot: &CatalogSnapshot,
    normalized: &str,
    providers: &[String],
) -> Vec<Arc<ModelDescriptor>> {
    snapshot.prefix_matches(normalized, providers)
}

fn provider_candidates(snapshot: &CatalogSnapshot, request: &ResolveRequest<'_>) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(hint) = request.provider_key {
        let hint = hint.trim();
        if !hint.is_empty() && snapshot.has_provider(hint) {
            candidates.push(hint.to_string());
        }
    }

    // A `Provider/model` prefix can name a catalog provider directly.
    if let Some((prefix, _)) = request.model_id.split_once('/') {
        if snapshot.has_provider(prefix) && !candidates.iter().any(|p| p == prefix) {
            candidates.push(prefix.to_string());
        }
    }

    if let Some(base_url) = request.base_url {
        for provider in snapshot.providers_for_host(base_url) {
            if !candidates.iter().any(|candidate| candidate == provider) {
                candidates.push(provider.to_string());
            }
        }
    }
    if candidates.len() > 1 && !request.local_models.is_empty() {
        let mut scored: Vec<((usize, usize), String)> = candidates
            .iter()
            .map(|provider| {
                let overlap = overlap_score(snapshot, provider, request.local_models);
                let path = request
                    .base_url
                    .map(|base_url| path_affinity(snapshot, provider, base_url))
                    .unwrap_or(0);
                ((overlap, path), provider.clone())
            })
            .collect();
        let max = scored
            .iter()
            .map(|(score, _)| *score)
            .max()
            .unwrap_or((0, 0));
        if max > (0, 0) {
            scored.retain(|(score, _)| *score == max);
            scored.sort_by(|a, b| a.1.cmp(&b.1));
            candidates = scored.into_iter().map(|(_, provider)| provider).collect();
        }
    }
    candidates.sort();
    candidates.dedup();
    candidates
}

fn overlap_score(snapshot: &CatalogSnapshot, provider: &str, local_models: &[String]) -> usize {
    let entries = snapshot.provider_models(provider);
    let local: Vec<String> = local_models
        .iter()
        .map(|model| model.trim().to_ascii_lowercase())
        .collect();
    entries
        .iter()
        .filter(|descriptor| {
            let id = descriptor.id.to_ascii_lowercase();
            local.iter().any(|model| model == &id)
        })
        .count()
}

/// Breadcrumb from the URL path. Shared gateways often expose different providers on the
/// same host (`opencode.ai/inference/openai` vs `opencode.ai/inference/go/openai`), so a
/// distinctive path token (`go`) is a much stronger signal than the host alone.
fn path_affinity(snapshot: &CatalogSnapshot, provider: &str, base_url: &str) -> usize {
    let Some(api) = snapshot.provider_api.get(provider) else {
        return 0;
    };
    let local: std::collections::HashSet<String> = path_tokens(base_url).into_iter().collect();
    path_tokens(api)
        .into_iter()
        .filter(|token| local.contains(token))
        .filter(|token| !matches!(token.as_str(), "v1" | "v2" | "api" | "openai"))
        .count()
}

fn path_tokens(url: &str) -> Vec<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    let path = path.split_once('/').map(|(_, path)| path).unwrap_or("");
    path.split(['/', '-', '_', '.'])
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| token.len() > 1)
        .collect()
}

fn strip_provider_prefix<'a>(model_id: &'a str, provider_key: Option<&str>) -> &'a str {
    let Some(provider) = provider_key else {
        return model_id;
    };
    let prefix = format!("{provider}/");
    if model_id.len() > prefix.len()
        && model_id
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    {
        &model_id[prefix.len()..]
    } else {
        model_id
    }
}

/// Strips the local provider key, then a leading segment that names a catalog provider.
///
/// A gateway namespaces the models it resells (`opencode-go/gemini-4-argon`), and that segment is
/// not the local provider key, so the id kept its namespace and never matched an entry. Only a
/// segment the catalog actually knows is stripped here: a private namespace (`workbuddy/kimi-k3`)
/// is retried as a tail by `resolve` only after the full-id pass misses.
fn strip_namespace<'a>(
    model_id: &'a str,
    provider_key: Option<&str>,
    snapshot: &CatalogSnapshot,
) -> &'a str {
    let stripped = strip_provider_prefix(model_id, provider_key);
    if stripped.len() != model_id.len() {
        return stripped;
    }
    match stripped.split_once('/') {
        Some((prefix, rest)) if !rest.is_empty() && snapshot.has_provider(prefix) => rest,
        _ => stripped,
    }
}

/// Returns `(normalized_id, stripped_free)`.
fn normalize_for_match(model_id: &str, provider_key: Option<&str>) -> (String, bool) {
    let mut id = strip_provider_prefix(model_id, provider_key).to_ascii_lowercase();
    let mut stripped_free = false;
    for suffix in ["-free", "-preview", "-exp"] {
        if let Some(stripped) = id.strip_suffix(suffix) {
            if !stripped.is_empty() {
                id = stripped.to_string();
                stripped_free |= suffix == "-free";
            }
        }
    }
    // Strip a trailing YYYY-MM-DD or YYYYMMDD release suffix.
    if let Some((head, tail)) = id.rsplit_once('-') {
        if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) && !head.is_empty() {
            id = head.to_string();
        } else if tail.len() == 10
            && tail.as_bytes().get(4) == Some(&b'-')
            && tail
                .chars()
                .enumerate()
                .all(|(index, c)| index == 4 || c.is_ascii_digit())
            && !head.is_empty()
        {
            id = head.to_string();
        }
    }
    (id, stripped_free)
}

/// OpenRouter appends `:<variant>` suffixes to a model id. Routing variants (`:floor`, `:nitro`,
/// `:exacto`, `:online`) only choose the provider that serves the request: they are never
/// catalog entries and the model's metadata is the base entry's. Catalog variants (`:free`,
/// `:batch`, `:tee`, `:thinking`, `:extended`) are separate catalog entries when models.dev
/// lists them.
const OPENROUTER_ROUTING_VARIANTS: &[&str] = &["nitro", "floor", "exacto", "online"];
const OPENROUTER_CATALOG_VARIANTS: &[&str] = &["free", "batch", "tee", "thinking", "extended"];

/// Undecorated ids an OpenRouter `model:variant` id resolves as.
struct VariantFallback<'a> {
    /// `base:catalog` -- the id that keeps the catalog variant, when routing suffixes were
    /// dropped from around it (`model:free:nitro` -> `model:free`).
    catalog_id: Option<String>,
    /// The id with every variant suffix removed (`model:free:nitro` -> `model`).
    base: &'a str,
    /// Whether a `:free` catalog variant was removed on the way to `base`. A free variant must
    /// not borrow a large paid window (the same rule the `-free` normalization follows).
    stripped_free: bool,
}

/// Splits the OpenRouter variant suffixes (`:floor`, `:free:nitro`, ...) off `model_id`.
///
/// Returns `None` when the id carries no known variant suffix: an unknown `:token` belongs to the
/// model name (Bedrock revisions `:0`, Ollama tags `:8b`, ...). Suffixes are compared
/// case-insensitively, the way OpenRouter lowercases the slugs it accepts.
fn strip_variant_suffixes(model_id: &str) -> Option<VariantFallback<'_>> {
    let mut base = model_id;
    let mut catalog: Option<&str> = None;
    let mut routing_stripped = false;
    while let Some((head, suffix)) = base.rsplit_once(':') {
        if head.is_empty() {
            break;
        }
        let lower = suffix.to_ascii_lowercase();
        if OPENROUTER_ROUTING_VARIANTS.contains(&lower.as_str()) {
            routing_stripped = true;
        } else if OPENROUTER_CATALOG_VARIANTS.contains(&lower.as_str()) {
            // A model id carries at most one catalog variant; the rightmost one is kept.
            catalog.get_or_insert(suffix);
        } else {
            break;
        }
        base = head;
    }
    if base == model_id {
        return None;
    }
    let catalog_id = catalog
        .filter(|_| routing_stripped)
        .map(|suffix| format!("{base}:{}", suffix.to_ascii_lowercase()));
    Some(VariantFallback {
        catalog_id,
        base,
        stripped_free: catalog.is_some_and(|suffix| suffix.eq_ignore_ascii_case("free")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::catalog::source::{merge_descriptors, parse_api_json, parse_models_json};

    fn snapshot_from(flat: &str, api: Option<&str>) -> CatalogSnapshot {
        let flat = parse_models_json(flat.as_bytes()).unwrap();
        let mut entries: std::collections::HashMap<String, ModelDescriptor> = flat
            .entries
            .into_iter()
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        let mut provider_api = std::collections::HashMap::new();
        if let Some(api) = api {
            let parsed = parse_api_json(api.as_bytes()).unwrap();
            provider_api = parsed.provider_api;
            for enhanced in parsed.entries {
                if let Some(base) = entries.remove(&enhanced.key) {
                    entries.insert(enhanced.key.clone(), merge_descriptors(base, enhanced));
                } else {
                    entries.insert(enhanced.key.clone(), enhanced);
                }
            }
        }
        let mut snapshot = CatalogSnapshot::empty();
        snapshot.provider_api = provider_api;
        snippet_insert(&mut snapshot, entries);
        snapshot
    }

    fn snippet_insert(
        snapshot: &mut CatalogSnapshot,
        entries: std::collections::HashMap<String, ModelDescriptor>,
    ) {
        snapshot.entries = entries
            .into_iter()
            .map(|(key, value)| (key, Arc::new(value)))
            .collect();
        snapshot.rebuild_indices();
    }

    #[test]
    fn provider_exact_wins_over_bare_alias() {
        let snapshot = snapshot_from(
            r#"{
                "p/m": {"limit": {"context": 1024}},
                "q/m": {"limit": {"context": 2000}}
            }"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("p"),
            model_id: "m",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::ExactProvider);
        assert_eq!(result.descriptor.unwrap().context_window, 1024);
    }

    #[test]
    fn bare_unique_is_used_when_provider_is_unknown() {
        let snapshot = snapshot_from(r#"{"p/only": {"limit": {"context": 123000}}}"#, None);
        let result = resolve(&snapshot, &ResolveRequest::new("only"));
        assert_eq!(result.kind, MatchKind::ExactBare);
        assert_eq!(result.descriptor.unwrap().context_window, 123_000);
    }

    #[test]
    fn free_exact_is_not_replaced_by_paid_window() {
        let snapshot = snapshot_from(
            r#"{
                "paid/free-model": {"limit": {"context": 1000000}},
                "paid/free-model-free": {"limit": {"context": 200000}}
            }"#,
            None,
        );
        let result = resolve(&snapshot, &ResolveRequest::new("free-model-free"));
        assert_eq!(result.kind, MatchKind::ExactBare);
        assert_eq!(result.descriptor.unwrap().context_window, 200_000);
    }

    #[test]
    fn stripped_free_never_borrows_a_large_window() {
        let snapshot = snapshot_from(r#"{"paid/model": {"limit": {"context": 1000000}}}"#, None);
        let result = resolve(&snapshot, &ResolveRequest::new("model-free"));
        assert_eq!(result.kind, MatchKind::Default);
        assert!(result.descriptor.is_none());
    }

    #[test]
    fn canonical_matches_after_exact_misses() {
        let snapshot = snapshot_from(r#"{"p/m": {"canonical_model_id": "upstream/m"}}"#, None);
        let result = resolve(&snapshot, &ResolveRequest::new("upstream/m"));
        assert_eq!(result.kind, MatchKind::Canonical);
        assert_eq!(result.descriptor.unwrap().key, "p/m");
    }

    #[test]
    fn host_and_local_models_disambiguate_shared_gateway() {
        let snapshot = snapshot_from(
            r#"{
                "opencode-go/deepseek-v4.1-flash": {"limit": {"context": 1000000}},
                "opencode/other": {"limit": {"context": 200000}}
            }"#,
            Some(
                r#"{
                    "opencode-go": {"api": "https://gateway.example/v1", "models": {"deepseek-v4.1-flash": {}}},
                    "opencode": {"api": "https://gateway.example/v1", "models": {"other": {}}}
                }"#,
            ),
        );
        let local = vec!["deepseek-v4.1-flash".to_string()];
        let request = ResolveRequest {
            provider_key: Some("Go"),
            model_id: "deepseek-v4.1-flash",
            base_url: Some("https://gateway.example/v1"),
            local_models: &local,
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::ExactProvider);
        assert_eq!(result.descriptor.unwrap().provider, "opencode-go");
    }

    #[test]
    fn ambiguous_prefix_does_not_guess() {
        let snapshot = snapshot_from(
            r#"{
                "p/minimax-m2.5-highspeed": {"limit": {"context": 128000}},
                "p/minimax-m2.5-air": {"limit": {"context": 64000}}
            }"#,
            None,
        );
        let result = resolve(&snapshot, &ResolveRequest::new("minimax-m2.5"));
        assert_eq!(result.kind, MatchKind::Default);
    }

    #[test]
    fn prefix_consensus_accepts_identical_windows() {
        let snapshot = snapshot_from(
            r#"{
                "p/nemotron-3-ultra-a": {"limit": {"context": 256000, "output": 32000}},
                "p/nemotron-3-ultra-b": {"limit": {"context": 256000, "output": 32000}}
            }"#,
            None,
        );
        let result = resolve(&snapshot, &ResolveRequest::new("nemotron-3-ultra-free"));
        assert_eq!(result.kind, MatchKind::PrefixConsensus);
    }

    #[test]
    fn a_gateway_namespace_resolves_by_model_id() {
        // A gateway namespaces the models it resells; the segment is not the local provider key, so
        // the id kept its namespace and never reached an entry.
        let snapshot = snapshot_from(
            r#"{
                "opencode-go/gemini-4-argon": {
                    "limit": {"context": 1048576},
                    "modalities": {"input": ["text", "image"]}
                }
            }"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("Gateway"),
            model_id: "opencode-go/gemini-4-argon",
            base_url: Some("http://127.0.0.1:3425/v1"),
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::ExactProvider);
        let descriptor = result.descriptor.expect("namespace prefix resolved");
        assert_eq!(descriptor.key, "opencode-go/gemini-4-argon");
        assert!(descriptor.input_modalities.contains("image"));
    }

    /// An index-backed (lazy) snapshot keeps `by_provider` empty: the namespace check must ask
    /// the snapshot, or a gateway-namespaced id reaches the provider-exact step double-prefixed
    /// and silently falls back to the 256k default.
    #[test]
    fn a_lazy_index_snapshot_resolves_a_gateway_namespace() {
        let snapshot = snapshot_from(
            r#"{"opencode-go/gemini-4-argon": {"limit": {"context": 1048576}}}"#,
            None,
        );
        let bytes = crate::model::catalog::index::CatalogIndex::build(&snapshot).unwrap();
        let path =
            std::env::temp_dir().join(format!("agentscope-resolve-index-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, &bytes).unwrap();
        let index = crate::model::catalog::index::CatalogIndex::open(&path).expect("index opens");
        std::fs::remove_file(&path).ok();
        let lazy = CatalogSnapshot::from_index(index);
        let request = ResolveRequest {
            provider_key: Some("Gateway"),
            model_id: "opencode-go/gemini-4-argon",
            base_url: Some("http://127.0.0.1:3425/v1"),
            local_models: &[],
        };
        let result = resolve(&lazy, &request);
        assert_eq!(result.kind, MatchKind::ExactProvider);
        let descriptor = result.descriptor.expect("namespace prefix resolved");
        assert_eq!(descriptor.key, "opencode-go/gemini-4-argon");
        assert_eq!(descriptor.context_window, 1_048_576);
    }

    #[test]
    fn an_unknown_namespace_falls_back_to_the_tail_id() {
        // `workbuddy` is not a catalog provider: the full-id pass misses, then the tail id is
        // tried before giving up with the 256k default.
        let snapshot = snapshot_from(r#"{"p/kimi-k3": {"limit": {"context": 1000}}}"#, None);
        let request = ResolveRequest {
            provider_key: Some("Gateway"),
            model_id: "workbuddy/kimi-k3",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::ExactBare);
        assert_eq!(result.descriptor.expect("tail resolved").key, "p/kimi-k3");
    }

    #[test]
    fn same_id_candidates_agree_on_the_majority_window() {
        let snapshot = snapshot_from(
            r#"{
                "p/x-model": {"limit": {"context": 1000000, "output": 384000}},
                "q/x-model": {"limit": {"context": 1000000, "output": 384000}},
                "r/x-model": {"limit": {"context": 200000, "output": 32000}}
            }"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("Gateway"),
            model_id: "workbuddy/x-model",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::BareConsensus);
        let descriptor = result.descriptor.expect("majority window");
        assert_eq!(descriptor.context_window, 1_000_000);
        assert_eq!(descriptor.max_output, 384_000);
    }

    #[test]
    fn same_id_candidates_without_consensus_take_the_largest_window() {
        let snapshot = snapshot_from(
            r#"{
                "p/x-model": {"limit": {"context": 1000000, "output": 64000}},
                "q/x-model": {"limit": {"context": 200000, "output": 32000}}
            }"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("Gateway"),
            model_id: "workbuddy/x-model",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::BareConsensus);
        let descriptor = result.descriptor.expect("largest window");
        assert_eq!(descriptor.context_window, 1_000_000);
        assert_eq!(descriptor.provider, "p");
    }

    #[test]
    fn an_unknown_namespace_without_any_candidate_falls_back_to_default() {
        let snapshot = snapshot_from(r#"{"p/other": {"limit": {"context": 1000}}}"#, None);
        let request = ResolveRequest {
            provider_key: Some("Gateway"),
            model_id: "workbuddy/never-heard-of-it",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::Default);
        assert!(result.descriptor.is_none());
    }

    #[test]
    fn modalities_by_model_id_is_the_union_of_same_id_entries() {
        let snapshot = snapshot_from(
            r#"{
                "p/vision-model": {
                    "limit": {"context": 1000},
                    "modalities": {"input": ["text", "image"]}
                },
                "q/vision-model": {
                    "limit": {"context": 2000},
                    "modalities": {"input": ["text"]}
                },
                "p/text-model": {
                    "limit": {"context": 3000},
                    "modalities": {"input": ["text"]}
                }
            }"#,
            None,
        );
        // Every provider that sells the id is considered: one of them accepts images.
        let modalities = snapshot
            .modalities_by_model_id("vision-model")
            .expect("known model id");
        assert!(modalities.contains("image"));
        // A gateway namespace is dropped until an id with entries is found.
        assert!(snapshot
            .modalities_by_model_id("workbuddy/vision-model")
            .is_some_and(|modalities| modalities.contains("image")));
        // Models every entry agrees are text-only stay text-only.
        assert!(!snapshot
            .modalities_by_model_id("text-model")
            .expect("known model id")
            .contains("image"));
        // Nothing known is `None`, never "text only".
        assert!(snapshot
            .modalities_by_model_id("workbuddy/never-heard-of-it")
            .is_none());
    }

    #[test]
    fn openrouter_routing_variant_resolves_the_base_model() {
        let snapshot = snapshot_from(
            r#"{
                "anthropic/claude-sonnet-4-5": {"limit": {"context": 200000}},
                "openrouter/anthropic/claude-sonnet-4.5": {
                    "limit": {"context": 1000000, "output": 64000},
                    "reasoning": true,
                    "reasoning_options": [{"type": "toggle"}]
                }
            }"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("openrouter"),
            model_id: "anthropic/claude-sonnet-4.5:floor",
            base_url: Some("https://openrouter.ai/api/v1"),
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        let descriptor = result
            .descriptor
            .expect("routing variant resolves the base model");
        assert_eq!(descriptor.key, "openrouter/anthropic/claude-sonnet-4.5");
        assert_eq!(descriptor.context_window, 1_000_000);
        assert!(descriptor.reasoning);
    }

    #[test]
    fn combined_routing_suffixes_resolve_the_base_model() {
        let snapshot = snapshot_from(
            r#"{"openrouter/openai/gpt-5.2": {"limit": {"context": 400000, "output": 128000}}}"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("openrouter"),
            model_id: "openai/gpt-5.2:nitro:exacto",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        let descriptor = result.descriptor.expect("combined suffixes resolve");
        assert_eq!(descriptor.context_window, 400_000);
    }

    #[test]
    fn openrouter_routing_suffix_keeps_the_catalog_variant_entry() {
        let snapshot = snapshot_from(
            r#"{
                "openrouter/z-ai/glm-5.3": {"limit": {"context": 1048576, "output": 131072}},
                "openrouter/z-ai/glm-5.3:free": {"limit": {"context": 262144, "output": 65536}}
            }"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("openrouter"),
            model_id: "z-ai/glm-5.3:free:nitro",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        let descriptor = result.descriptor.expect("catalog variant resolved");
        assert_eq!(descriptor.key, "openrouter/z-ai/glm-5.3:free");
        assert_eq!(descriptor.context_window, 262_144);
    }

    #[test]
    fn stripped_colon_free_variant_never_borrows_a_large_window() {
        let snapshot = snapshot_from(
            r#"{"openrouter/p/model": {"limit": {"context": 1000000}}}"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("openrouter"),
            model_id: "p/model:free",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::Default);
        assert!(result.descriptor.is_none());
    }

    #[test]
    fn stripped_colon_free_variant_may_borrow_a_small_window() {
        let snapshot = snapshot_from(
            r#"{"openrouter/p/model": {"limit": {"context": 128000}}}"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("openrouter"),
            model_id: "p/model:free",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        let descriptor = result
            .descriptor
            .expect("free variant falls back to the base model");
        assert_eq!(descriptor.context_window, 128_000);
    }

    #[test]
    fn an_unknown_colon_suffix_is_part_of_the_model_id() {
        let snapshot = snapshot_from(
            r#"{"openrouter/p/model": {"limit": {"context": 128000}}}"#,
            None,
        );
        let request = ResolveRequest {
            provider_key: Some("openrouter"),
            model_id: "p/model:latest",
            base_url: None,
            local_models: &[],
        };
        let result = resolve(&snapshot, &request);
        assert_eq!(result.kind, MatchKind::Default);
        assert!(result.descriptor.is_none());
    }

    #[test]
    #[ignore = "reads downloaded models.dev payloads from the OS temp directory"]
    fn resolves_real_opencode_alias_through_host_and_local_models() {
        let temp = std::env::temp_dir();
        let flat = std::fs::read(temp.join("models-all.json")).expect("models-all.json");
        let api = std::fs::read(temp.join("models-api.json")).expect("models-api.json");
        let flat = parse_models_json(&flat).unwrap();
        let detailed = parse_api_json(&api).unwrap();
        let provider_api = detailed.provider_api.clone();
        let mut entries: std::collections::HashMap<String, ModelDescriptor> = flat
            .entries
            .into_iter()
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        for enhanced in detailed.entries {
            if let Some(base) = entries.remove(&enhanced.key) {
                entries.insert(enhanced.key.clone(), merge_descriptors(base, enhanced));
            } else {
                entries.insert(enhanced.key.clone(), enhanced);
            }
        }
        let mut snapshot = CatalogSnapshot::empty();
        snapshot.provider_api = provider_api;
        snippet_insert(&mut snapshot, entries);

        let local = vec!["deepseek-v4.1-flash".to_string()];
        let request = ResolveRequest {
            provider_key: Some("Go"),
            model_id: "deepseek-v4.1-flash",
            base_url: Some("https://opencode.ai/zen/go/v1"),
            local_models: &local,
        };
        let result = resolve(&snapshot, &request);
        let descriptor = result.descriptor.expect("resolved");
        assert_eq!(descriptor.provider, "opencode-go");
        assert_eq!(descriptor.context_window, 1_000_000);
        assert_eq!(descriptor.max_output, 384_000);
    }
}
