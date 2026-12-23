//! Store-backed filesystem, mirroring
//! `io.agentscope.harness.agent.filesystem.remote.RemoteFilesystem`.
//!
//! Files are organized via namespaces and persist across threads/sessions. The
//! namespace can be static (fixed at construction time) or dynamic (resolved on
//! every operation via a [`NamespaceFactory`]).

pub mod store;

use std::collections::HashSet;
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::{Error, Result};
use async_trait::async_trait;

use super::local::{build_glob_matcher, GrepGlob, PatternMatcher};
use super::util;
use super::{already_exists_error, validate_path, FileData, FileInfo, Filesystem, GrepMatch};
use store::{
    key_batches, BaseStore, DefaultNamespace, NamespaceFactory, StaticNamespace, StoreItem,
    StoreValue,
};

/// Maximum CAS retry attempts for `edit` under concurrent writers.
const EDIT_MAX_RETRIES: usize = 5;

/// Page size for prefix key listings (Java `RemoteFilesystem.LIST_PAGE_SIZE`).
const LIST_PAGE_SIZE: usize = 1000;

/// Store page size for the `search` fallback when a store has no native key listing.
const SCAN_PAGE_SIZE: usize = 100;

/// [`Filesystem`] backed by a [`BaseStore`] (persistent, cross-thread).
pub struct RemoteFilesystem {
    store: Arc<dyn BaseStore>,
    namespace_factory: Arc<dyn NamespaceFactory>,
}

impl RemoteFilesystem {
    /// Creates a `RemoteFilesystem` whose namespace is resolved per operation.
    pub fn new(store: Arc<dyn BaseStore>, namespace_factory: Arc<dyn NamespaceFactory>) -> Self {
        Self {
            store,
            namespace_factory,
        }
    }

    /// Creates a `RemoteFilesystem` with a fixed namespace tuple.
    pub fn with_namespace(store: Arc<dyn BaseStore>, namespace: Vec<String>) -> Self {
        Self::new(store, Arc::new(StaticNamespace(namespace)))
    }

    /// Creates a `RemoteFilesystem` with the default `["filesystem"]` namespace.
    pub fn with_default_namespace(store: Arc<dyn BaseStore>) -> Self {
        Self::new(store, Arc::new(DefaultNamespace))
    }

    /// Returns the store backing this filesystem.
    pub fn store(&self) -> &Arc<dyn BaseStore> {
        &self.store
    }

    fn namespace(&self, ctx: &RuntimeContext) -> Result<Vec<String>> {
        let ns = self.namespace_factory.get_namespace(ctx);
        if ns.is_empty() {
            return Err(Error::Tool(
                "NamespaceFactory returned an empty namespace".to_string(),
            ));
        }
        Ok(ns)
    }

    /// Resolves an item for a caller path, tolerating both stored key shapes.
    fn get_item(&self, ctx: &RuntimeContext, path: &str) -> Result<Option<StoreItem>> {
        let ns = self.namespace(ctx)?;
        Ok(self.get_file_item(&ns, &self.canonical_key(path)))
    }

    fn normalizing_keys(&self) -> bool {
        self.store.normalizes_keys()
    }

    /// Canonical stored spelling of `path`: a leading `/`, with repeated leading slashes
    /// collapsed on stores that normalize keys.
    fn canonical_key(&self, path: &str) -> String {
        if path.is_empty() {
            return String::new();
        }
        let canonical = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        if self.normalizing_keys() && canonical.len() > 1 && canonical.as_bytes()[1] == b'/' {
            return format!("/{}", canonical.trim_start_matches('/'));
        }
        canonical
    }

    /// Whether `canonical` can also be stored in the historical slashless spelling.
    fn has_legacy_spelling(canonical: &str) -> bool {
        canonical.len() > 1 && canonical.as_bytes()[1] != b'/'
    }

    /// The historical slashless spelling, for stores that keep keys verbatim.
    fn legacy_key(&self, canonical: &str) -> Option<String> {
        if Self::has_legacy_spelling(canonical) && !self.normalizing_keys() {
            Some(canonical[1..].to_string())
        } else {
            None
        }
    }

    /// Query prefixes naming the same directory in every stored key shape. The root scans
    /// the whole namespace once.
    fn prefix_variants(&self, prefix: &str) -> Vec<String> {
        if prefix == "/" {
            return vec![String::new()];
        }
        if self.normalizing_keys() {
            return vec![prefix.strip_prefix('/').unwrap_or(prefix).to_string()];
        }
        match self.legacy_key(prefix) {
            Some(legacy) => vec![prefix.to_string(), legacy],
            None => vec![prefix.to_string()],
        }
    }

    /// Every stored key under `prefix`, paged until an empty page; a short page is not the end.
    fn list_all_keys(&self, ns: &[String], prefix: &str) -> Vec<String> {
        let mut keys = Vec::new();
        if self.store.supports_native_key_listing() {
            let mut offset = 0usize;
            loop {
                let page = self
                    .store
                    .list_keys(ns, Some(prefix), LIST_PAGE_SIZE, offset);
                if page.is_empty() {
                    return keys;
                }
                offset += page.len();
                keys.extend(page);
            }
        }
        let mut offset = 0usize;
        let mut previous_first: Option<String> = None;
        loop {
            let page = self.store.search(ns, SCAN_PAGE_SIZE, offset);
            if page.is_empty() {
                return keys;
            }
            // A backend that ignores an out-of-range offset keeps returning its last page;
            // stop instead of spinning on it forever.
            let first = page.first().map(|item| item.key.clone());
            if first.is_some() && first == previous_first {
                return keys;
            }
            previous_first = first;
            offset += page.len();
            keys.extend(
                page.into_iter()
                    .map(|item| item.key)
                    .filter(|key| key.starts_with(prefix)),
            );
        }
    }

    /// Stored keys under a directory in every key shape, sorted. On a verbatim store a
    /// legacy alias is dropped when its canonical key is also present.
    fn list_directory_keys(&self, ns: &[String], normalized_path: &str) -> Vec<String> {
        let prefix = if normalized_path == "/" {
            "/".to_string()
        } else {
            format!("{normalized_path}/")
        };
        let mut keys: Vec<String> = Vec::new();
        for variant in self.prefix_variants(&prefix) {
            for key in self.list_all_keys(ns, &variant) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        if !self.normalizing_keys() {
            let present: HashSet<String> = keys.iter().cloned().collect();
            keys.retain(|key| {
                key.is_empty()
                    || key.starts_with('/')
                    || !present.contains(&self.canonical_key(key))
            });
        }
        keys.sort();
        keys
    }

    /// Reads the items for `keys` in bounded batches, skipping missing keys.
    fn get_items(&self, ns: &[String], keys: &[String]) -> Vec<StoreItem> {
        let mut items = Vec::new();
        for batch in key_batches(keys) {
            items.extend(self.store.get_many(ns, batch));
        }
        items
    }

    /// Reads the stored item for a canonical key, falling back to its legacy alias.
    fn get_file_item(&self, ns: &[String], canonical: &str) -> Option<StoreItem> {
        if let Some(item) = self.store.get(ns, canonical) {
            return Some(item);
        }
        let legacy = self.legacy_key(canonical)?;
        self.store.get(ns, &legacy)
    }

    /// The stored key when a file lives exactly at `normalized_path`.
    fn existing_key_at(&self, ns: &[String], normalized_path: &str) -> Option<String> {
        if normalized_path == "/" {
            return None;
        }
        self.get_file_item(ns, normalized_path).map(|item| item.key)
    }

    /// Path of `key` relative to a directory, accepting both stored key shapes.
    fn relative_to(&self, key: &str, normalized_path: &str) -> Option<String> {
        if normalized_path == "/" {
            return Some(key.strip_prefix('/').unwrap_or(key).to_string());
        }
        if let Some(rest) = key.strip_prefix(&format!("{normalized_path}/")) {
            return Some(rest.to_string());
        }
        if Self::has_legacy_spelling(normalized_path) {
            let legacy = &normalized_path[1..];
            if let Some(rest) = key.strip_prefix(&format!("{legacy}/")) {
                return Some(rest.to_string());
            }
        }
        None
    }

    /// Whether `key` names `normalized_path` or anything beneath it.
    fn matches_path_prefix(&self, key: &str, normalized_path: &str) -> bool {
        if key == normalized_path {
            return true;
        }
        if Self::has_legacy_spelling(normalized_path) && key == &normalized_path[1..] {
            return true;
        }
        self.relative_to(key, normalized_path).is_some()
    }

    /// Both stored key shapes for a child of `parent`.
    fn child_path(parent: &str, name: &str) -> String {
        if parent == "/" {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        }
    }

    /// Normalizes a caller path: root spellings become `/`, the rest is canonical and has no
    /// trailing slash.
    fn normalize_path(&self, path: &str) -> String {
        // `.` is how a caller names the root of the logical tree (`CompositeFilesystem` routes a
        // root-equivalent path to its default backend as `.`).
        if path.trim().is_empty() || path.trim() == "." {
            return "/".to_string();
        }
        let mut normalized = self.canonical_key(path);
        if normalized != "/" && normalized.ends_with('/') {
            normalized.pop();
        }
        normalized
    }

    /// Keys naming `normalized_path` itself or anything beneath it, in both stored key
    /// shapes. The root is only deleted as a file: removing `/` never removes the namespace.
    fn keys_at_or_under(&self, ns: &[String], normalized_path: &str) -> Vec<String> {
        let root_key = if self.normalizing_keys() {
            normalized_path
                .strip_prefix('/')
                .unwrap_or(normalized_path)
                .to_string()
        } else {
            normalized_path.to_string()
        };
        let mut keys = vec![root_key];
        if normalized_path == "/" {
            return keys;
        }
        if let Some(legacy) = self.legacy_key(normalized_path) {
            if !keys.contains(&legacy) {
                keys.push(legacy);
            }
        }
        for variant in self.prefix_variants(&format!("{normalized_path}/")) {
            for key in self.list_all_keys(ns, &variant) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        keys
    }

    /// Canonical keys whose stored legacy alias exists while the canonical key does not.
    fn legacy_only_keys(&self, ns: &[String], canonical_keys: &[String]) -> HashSet<String> {
        let mut legacy_only = HashSet::new();
        if self.normalizing_keys() {
            return legacy_only;
        }
        let mut legacy_candidates: Vec<String> = Vec::new();
        for key in canonical_keys {
            if !Self::has_legacy_spelling(key) {
                continue;
            }
            let legacy = key[1..].to_string();
            if !legacy_candidates.contains(&legacy) {
                legacy_candidates.push(legacy);
            }
        }
        for batch in key_batches(&legacy_candidates) {
            for item in self.store.get_many(ns, batch) {
                legacy_only.insert(self.canonical_key(&item.key));
            }
        }
        let canonical_present: Vec<String> = legacy_only.iter().cloned().collect();
        for batch in key_batches(&canonical_present) {
            for item in self.store.get_many(ns, batch) {
                legacy_only.remove(&item.key);
            }
        }
        legacy_only
    }
}

/// Moving a subtree to the root must not join into `//child`.
fn move_target(directory: &str, suffix: &str) -> String {
    if directory == "/" && !suffix.is_empty() {
        suffix.to_string()
    } else {
        format!("{directory}{suffix}")
    }
}

fn convert_item_to_file_data(item: &StoreItem) -> Option<FileData> {
    let content_obj = item.value.get("content")?;
    let content = match content_obj {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(list) => {
            let mut parts = Vec::with_capacity(list.len());
            for v in list {
                parts.push(match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
            }
            parts.join("\n")
        }
        _ => return None,
    };
    let encoding = item
        .value
        .get("encoding")
        .and_then(|v| v.as_str())
        .unwrap_or("utf-8")
        .to_string();
    Some(FileData { content, encoding })
}

fn file_data_to_store_value(fd: &FileData) -> StoreValue {
    let mut result = StoreValue::new();
    result.insert(
        "content".to_string(),
        serde_json::Value::String(fd.content.clone()),
    );
    result.insert(
        "encoding".to_string(),
        serde_json::Value::String(fd.encoding.clone()),
    );
    // Recorded so `ls` can report a real mtime: an empty timestamp reads as "modified" to the
    // memory consolidator's watermark, which re-fed every file to the model on each run (#2692).
    result.insert(
        "modifiedAt".to_string(),
        serde_json::Value::String(chrono::Utc::now().to_rfc3339()),
    );
    result
}

/// Timestamp stored with the item, if the store value carries one.
fn store_modified_at(item: &StoreItem) -> String {
    item.value
        .get("modifiedAt")
        .or_else(|| item.value.get("modified_at"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string()
}

#[async_trait]
impl Filesystem for RemoteFilesystem {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn kind(&self) -> crate::filesystem::FilesystemKind {
        crate::filesystem::FilesystemKind::Remote
    }

    async fn ls(&self, ctx: &RuntimeContext, path: &str) -> Result<Vec<FileInfo>> {
        let ns = self.namespace(ctx)?;
        let normalized_path = self.normalize_path(path);
        let mut subdirs: Vec<String> = Vec::new();
        let mut file_keys: Vec<String> = Vec::new();
        for key in self.list_directory_keys(&ns, &normalized_path) {
            if !self.matches_path_prefix(&key, &normalized_path) {
                continue;
            }
            let Some(relative) = self.relative_to(&key, &normalized_path) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            if let Some(idx) = relative.find('/') {
                let subdir = format!("{}/", Self::child_path(&normalized_path, &relative[..idx]));
                if !subdirs.contains(&subdir) {
                    subdirs.push(subdir);
                }
            } else {
                file_keys.push(key);
            }
        }
        let mut infos = Vec::new();
        for item in self.get_items(&ns, &file_keys) {
            let Some(fd) = convert_item_to_file_data(&item) else {
                continue;
            };
            let modified_at = store_modified_at(&item);
            infos.push(FileInfo {
                path: self.canonical_key(&item.key),
                is_directory: false,
                size: fd.content.chars().count() as u64,
                modified_at,
            });
        }
        for subdir in subdirs {
            infos.push(FileInfo::dir(subdir));
        }
        infos.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(infos)
    }

    async fn read(
        &self,
        ctx: &RuntimeContext,
        path: &str,
        offset: usize,
        limit: usize,
    ) -> Result<FileData> {
        let Some(item) = self.get_item(ctx, path)? else {
            return Err(Error::Tool(format!("File '{path}' not found")));
        };
        let Some(file_data) = convert_item_to_file_data(&item) else {
            return Err(Error::Tool(format!("Invalid file data for '{path}'")));
        };
        if util::get_file_type(path) != "text" {
            return Ok(file_data);
        }
        if file_data.content.trim().is_empty() {
            return Ok(file_data);
        }
        let lines: Vec<&str> = file_data.content.split('\n').collect();
        // Out-of-range pagination is clamped, not rejected: an offset at or past the
        // end yields an empty slice, which callers read as "no more lines".
        let start = offset.min(lines.len());
        let end = if limit > 0 {
            start.saturating_add(limit).min(lines.len())
        } else {
            lines.len()
        };
        Ok(FileData {
            content: lines[start..end].join("\n"),
            encoding: file_data.encoding,
        })
    }

    async fn write(&self, ctx: &RuntimeContext, path: &str, content: &str) -> Result<()> {
        let ns = self.namespace(ctx)?;
        let fd = FileData::text(content);
        let key = self.canonical_key(path);
        if let Some(legacy) = self.legacy_key(&key) {
            if self.store.get(&ns, &legacy).is_some() {
                return Err(already_exists_error(path));
            }
        }
        // CAS create-if-absent: atomic under concurrent writers across nodes.
        let written = self
            .store
            .put_if_version(&ns, &key, file_data_to_store_value(&fd), 0);
        if !written {
            return Err(already_exists_error(path));
        }
        Ok(())
    }

    async fn edit(
        &self,
        ctx: &RuntimeContext,
        path: &str,
        old: &str,
        new: &str,
        replace_all: bool,
    ) -> Result<usize> {
        let ns = self.namespace(ctx)?;
        for _ in 0..EDIT_MAX_RETRIES {
            let Some(item) = self.get_item(ctx, path)? else {
                return Err(Error::Tool(format!("Error: File '{path}' not found")));
            };
            let Some(file_data) = convert_item_to_file_data(&item) else {
                return Err(Error::Tool("Error: Invalid file data".to_string()));
            };
            let (new_content, occurrences) =
                util::perform_string_replacement(&file_data.content, old, new, replace_all)
                    .map_err(Error::Tool)?;
            let updated = FileData {
                content: new_content,
                encoding: file_data.encoding,
            };
            let stored_key = item.key.clone();
            if self.store.put_if_version(
                &ns,
                &stored_key,
                file_data_to_store_value(&updated),
                item.version,
            ) {
                return Ok(occurrences);
            }
            // Version mismatch — another writer raced us. Re-read and retry.
        }
        Err(Error::Tool(format!(
            "Edit conflict on '{path}' after {EDIT_MAX_RETRIES} retries. \
             Another writer is concurrently modifying this file."
        )))
    }

    async fn grep(
        &self,
        ctx: &RuntimeContext,
        pattern: &str,
        path: Option<&str>,
        glob: Option<&str>,
    ) -> Result<Vec<GrepMatch>> {
        let ns = self.namespace(ctx)?;
        let normalized_path = self.normalize_path(path.unwrap_or("/"));
        let glob = glob
            .filter(|g| !g.trim().is_empty())
            .and_then(GrepGlob::build);
        let matcher = PatternMatcher::new(pattern);

        // A path may name a file, a directory, or both; the exact key is a candidate even when
        // the prefix listing already found children.
        let mut keys = self.list_directory_keys(&ns, &normalized_path);
        if let Some(exact) = self.existing_key_at(&ns, &normalized_path) {
            if !keys.contains(&exact) {
                keys.push(exact);
            }
        }
        let mut candidates: Vec<String> = Vec::new();
        for key in keys {
            if !self.matches_path_prefix(&key, &normalized_path) {
                continue;
            }
            if let Some(gm) = &glob {
                let file_name = match key.rfind('/') {
                    Some(i) => &key[i + 1..],
                    None => key.as_str(),
                };
                let relative = self
                    .relative_to(&key, &normalized_path)
                    .unwrap_or_else(|| key.clone());
                if !gm.matches(&relative, file_name) {
                    continue;
                }
            }
            candidates.push(key);
        }

        let mut matches = Vec::new();
        for item in self.get_items(&ns, &candidates) {
            let Some(fd) = convert_item_to_file_data(&item) else {
                continue;
            };
            let lines: Vec<&str> = fd.content.split('\n').collect();
            for (i, line) in lines.iter().enumerate() {
                if matcher.is_match(line) {
                    matches.push(GrepMatch {
                        path: self.canonical_key(&item.key),
                        line: i + 1,
                        text: (*line).to_string(),
                    });
                }
            }
        }
        Ok(matches)
    }

    async fn glob(&self, ctx: &RuntimeContext, pattern: &str, path: &str) -> Result<Vec<FileInfo>> {
        let ns = self.namespace(ctx)?;
        let normalized_path = self.normalize_path(path);
        let effective_pattern = pattern.strip_prefix('/').unwrap_or(pattern);
        let recursive_pattern = if effective_pattern.starts_with("**") {
            effective_pattern.to_string()
        } else {
            format!("**/{effective_pattern}")
        };
        let matcher = build_glob_matcher(&recursive_pattern);
        let direct_pattern = if let Some(rest) = effective_pattern.strip_prefix("**/") {
            rest.to_string()
        } else if effective_pattern == "**" {
            "*".to_string()
        } else {
            effective_pattern.to_string()
        };
        let direct_matcher = build_glob_matcher(&direct_pattern);

        let mut matched: Vec<String> = Vec::new();
        for key in self.list_directory_keys(&ns, &normalized_path) {
            if !self.matches_path_prefix(&key, &normalized_path) {
                continue;
            }
            let Some(relative) = self.relative_to(&key, &normalized_path) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let rel_path = std::path::Path::new(&relative);
            let hit = matcher.as_ref().is_some_and(|m| m.is_match(rel_path))
                || direct_matcher
                    .as_ref()
                    .is_some_and(|m| m.is_match(rel_path));
            if hit {
                matched.push(key);
            }
        }
        let mut results = Vec::new();
        for item in self.get_items(&ns, &matched) {
            let size = convert_item_to_file_data(&item)
                .map(|fd| fd.content.chars().count() as u64)
                .unwrap_or(0);
            results.push(FileInfo::file(self.canonical_key(&item.key), size));
        }
        results.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(results)
    }

    async fn delete(&self, ctx: &RuntimeContext, path: &str) -> Result<()> {
        validate_path(path)?;
        let ns = self.namespace(ctx)?;
        let normalized_path = self.normalize_path(path);
        for key in self.keys_at_or_under(&ns, &normalized_path) {
            self.store.delete(&ns, &key);
        }
        // Idempotent — not found is still success.
        Ok(())
    }

    async fn move_path(&self, ctx: &RuntimeContext, from: &str, to: &str) -> Result<()> {
        validate_path(from)?;
        validate_path(to)?;
        let ns = self.namespace(ctx)?;
        let norm_from = self.normalize_path(from);
        let norm_to = self.normalize_path(to);
        let keys = self.keys_at_or_under(&ns, &norm_from);
        let items = self.get_items(&ns, &keys);
        if items.is_empty() {
            return Err(Error::Tool(format!("Source does not exist: {from}")));
        }
        if norm_from == norm_to {
            return Ok(());
        }
        // One canonical source per stored path; the canonical spelling beats its legacy alias.
        let mut sources: Vec<(String, StoreItem)> = Vec::new();
        for item in &items {
            let canonical = self.canonical_key(&item.key);
            let prefer = canonical == item.key;
            match sources.iter().position(|(source, _)| *source == canonical) {
                Some(index) => {
                    if prefer {
                        sources[index].1 = item.clone();
                    }
                }
                None => sources.push((canonical, item.clone())),
            }
        }
        let destinations: Vec<String> = sources
            .iter()
            .map(|(source, _)| {
                let suffix = if norm_from == "/" {
                    source.clone()
                } else {
                    source
                        .strip_prefix(norm_from.as_str())
                        .unwrap_or(source.as_str())
                        .to_string()
                };
                self.canonical_key(&move_target(&norm_to, &suffix))
            })
            .collect();
        let legacy_only = self.legacy_only_keys(&ns, &destinations);
        let mut targets: Vec<String> = Vec::new();
        for ((_, item), destination) in sources.iter().zip(destinations.iter()) {
            // A destination that only exists in the legacy shape is overwritten in place.
            let target_key = if legacy_only.contains(destination) {
                destination[1..].to_string()
            } else {
                destination.clone()
            };
            self.store.put(&ns, &target_key, item.value.clone());
            if !targets.contains(&target_key) {
                targets.push(target_key);
            }
        }
        // Remove both source aliases, but keep any keys the destination now occupies.
        for item in &items {
            let source_key = if self.normalizing_keys() {
                self.canonical_key(&item.key)
            } else {
                item.key.clone()
            };
            if !targets.contains(&source_key) {
                self.store.delete(&ns, &item.key);
            }
        }
        Ok(())
    }

    async fn exists(&self, ctx: &RuntimeContext, path: &str) -> Result<bool> {
        if path.trim().is_empty() {
            return Ok(false);
        }
        let ns = self.namespace(ctx)?;
        let normalized = self.normalize_path(path);
        if self.get_file_item(&ns, &normalized).is_some() {
            return Ok(true);
        }
        // Directory-like: any key under this prefix makes the path exist. One key is enough.
        // The root has no parent, so its prefix is the empty one, which covers both key shapes.
        let directory_prefix = if normalized == "/" {
            "/".to_string()
        } else {
            format!("{normalized}/")
        };
        for variant in self.prefix_variants(&directory_prefix) {
            if !self.store.list_keys(&ns, Some(&variant), 1, 0).is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use store::InMemoryStore;

    fn fs() -> RemoteFilesystem {
        RemoteFilesystem::with_default_namespace(Arc::new(InMemoryStore::new()))
    }

    #[tokio::test]
    async fn write_then_read_roundtrip() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/notes/a.md", "line1\nline2\nline3")
            .await
            .unwrap();
        let data = fs.read(&ctx, "/notes/a.md", 0, 0).await.unwrap();
        assert_eq!(data.content, "line1\nline2\nline3");
        // offset/limit slice
        let sliced = fs.read(&ctx, "/notes/a.md", 1, 1).await.unwrap();
        assert_eq!(sliced.content, "line2");
    }

    #[tokio::test]
    async fn read_clamps_offset_past_eof() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/a.md", "one\ntwo").await.unwrap();
        assert_eq!(fs.read(&ctx, "/a.md", 99, 10).await.unwrap().content, "");
        assert_eq!(
            fs.read(&ctx, "/a.md", 1, usize::MAX).await.unwrap().content,
            "two"
        );
    }

    #[tokio::test]
    async fn write_is_create_if_absent() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/a.md", "one").await.unwrap();
        assert!(fs.write(&ctx, "/a.md", "two").await.is_err());
    }

    #[tokio::test]
    async fn edit_uses_cas_and_counts_occurrences() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/a.md", "foo bar foo").await.unwrap();
        let n = fs.edit(&ctx, "/a.md", "foo", "baz", true).await.unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            fs.read(&ctx, "/a.md", 0, 0).await.unwrap().content,
            "baz bar baz"
        );
    }

    #[tokio::test]
    async fn ls_reports_files_and_subdirs() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "a").await.unwrap();
        fs.write(&ctx, "/root/sub/b.md", "b").await.unwrap();
        let entries = fs.ls(&ctx, "/root").await.unwrap();
        let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(paths.contains(&"/root/a.md".to_string()));
        assert!(paths.contains(&"/root/sub/".to_string()));
        assert!(entries
            .iter()
            .any(|e| e.is_directory && e.path == "/root/sub/"));
    }

    #[tokio::test]
    async fn glob_matches_nested_and_root_level() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "a").await.unwrap();
        fs.write(&ctx, "/root/deep/b.md", "b").await.unwrap();
        fs.write(&ctx, "/root/c.txt", "c").await.unwrap();
        let mut matches: Vec<String> = fs
            .glob(&ctx, "**/*.md", "/root")
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        matches.sort();
        assert_eq!(
            matches,
            vec!["/root/a.md".to_string(), "/root/deep/b.md".to_string()]
        );
    }

    #[tokio::test]
    async fn grep_finds_matching_lines() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "alpha\nbeta\nalpha2")
            .await
            .unwrap();
        let matches = fs.grep(&ctx, "alpha", Some("/root"), None).await.unwrap();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].line, 1);
        assert_eq!(matches[1].line, 3);
    }

    #[tokio::test]
    async fn exists_detects_files_and_directories() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/deep/a.md", "a").await.unwrap();
        assert!(fs.exists(&ctx, "/root/deep/a.md").await.unwrap());
        assert!(fs.exists(&ctx, "/root/deep").await.unwrap());
        assert!(!fs.exists(&ctx, "/root/nope").await.unwrap());
    }

    #[tokio::test]
    async fn delete_removes_subtree() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "a").await.unwrap();
        fs.write(&ctx, "/root/sub/b.md", "b").await.unwrap();
        fs.delete(&ctx, "/root").await.unwrap();
        assert!(!fs.exists(&ctx, "/root/a.md").await.unwrap());
        assert!(!fs.exists(&ctx, "/root/sub/b.md").await.unwrap());
    }

    #[tokio::test]
    async fn move_renames_subtree() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/old/a.md", "a").await.unwrap();
        fs.write(&ctx, "/old/sub/b.md", "b").await.unwrap();
        fs.move_path(&ctx, "/old", "/new").await.unwrap();
        assert!(fs.exists(&ctx, "/new/a.md").await.unwrap());
        assert!(fs.exists(&ctx, "/new/sub/b.md").await.unwrap());
        assert!(!fs.exists(&ctx, "/old/a.md").await.unwrap());
    }

    #[tokio::test]
    async fn move_missing_source_errors() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        assert!(fs.move_path(&ctx, "/nope", "/dst").await.is_err());
    }

    #[tokio::test]
    async fn namespaces_are_isolated_by_runtime_context() {
        use std::sync::Arc as StdArc;
        let store: StdArc<dyn BaseStore> = StdArc::new(InMemoryStore::new());
        struct UserNs;
        impl NamespaceFactory for UserNs {
            fn get_namespace(&self, ctx: &RuntimeContext) -> Vec<String> {
                vec![
                    "users".to_string(),
                    ctx.user_id().unwrap_or("anon").to_string(),
                    "files".to_string(),
                ]
            }
        }
        let fs = RemoteFilesystem::new(store, StdArc::new(UserNs));
        let ctx_a = RuntimeContext::new().with_user_id("alice");
        let ctx_b = RuntimeContext::new().with_user_id("bob");
        fs.write(&ctx_a, "/a.md", "alice-data").await.unwrap();
        fs.write(&ctx_b, "/a.md", "bob-data").await.unwrap();
        assert_eq!(
            fs.read(&ctx_a, "/a.md", 0, 0).await.unwrap().content,
            "alice-data"
        );
        assert_eq!(
            fs.read(&ctx_b, "/a.md", 0, 0).await.unwrap().content,
            "bob-data"
        );
    }

    #[tokio::test]
    async fn ls_reports_the_stored_timestamp_and_accepts_a_dot_root() {
        let fs = fs();
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "a").await.unwrap();
        let entries = fs.ls(&ctx, "/root").await.unwrap();
        let file = entries.iter().find(|e| e.path == "/root/a.md").unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(&file.modified_at).is_ok(),
            "remote ls must report the stored mtime, got {:?}",
            file.modified_at
        );

        // `.` names the same root as `/`: a composite routes its root to the backend as `.`.
        let dotted = fs.ls(&ctx, ".").await.unwrap();
        assert!(dotted.iter().any(|e| e.path == "/root/"));
        assert_eq!(dotted.len(), fs.ls(&ctx, "/").await.unwrap().len());
    }

    fn default_ns() -> Vec<String> {
        vec!["filesystem".to_string()]
    }

    fn store_value(content: &str) -> StoreValue {
        let mut value = StoreValue::new();
        value.insert(
            "content".to_string(),
            serde_json::Value::String(content.to_string()),
        );
        value.insert(
            "encoding".to_string(),
            serde_json::Value::String("utf-8".to_string()),
        );
        value
    }

    /// A store that records queries and can mimic a normalizing or short-paging backend.
    struct RecordingStore {
        inner: InMemoryStore,
        native_listing: bool,
        normalizing: bool,
        page_cap: Option<usize>,
        search_calls: AtomicUsize,
        list_keys_calls: AtomicUsize,
        get_many_calls: AtomicUsize,
        max_batch: AtomicUsize,
        prefixes: Mutex<Vec<String>>,
    }

    impl RecordingStore {
        fn new(native_listing: bool) -> Self {
            Self {
                inner: InMemoryStore::new(),
                native_listing,
                normalizing: false,
                page_cap: None,
                search_calls: AtomicUsize::new(0),
                list_keys_calls: AtomicUsize::new(0),
                get_many_calls: AtomicUsize::new(0),
                max_batch: AtomicUsize::new(0),
                prefixes: Mutex::new(Vec::new()),
            }
        }

        fn normalizing(mut self) -> Self {
            self.normalizing = true;
            self
        }

        fn with_page_cap(mut self, cap: usize) -> Self {
            self.page_cap = Some(cap);
            self
        }

        fn reset(&self) {
            self.search_calls.store(0, Ordering::Relaxed);
            self.list_keys_calls.store(0, Ordering::Relaxed);
            self.get_many_calls.store(0, Ordering::Relaxed);
            self.max_batch.store(0, Ordering::Relaxed);
            self.prefixes.lock().unwrap().clear();
        }

        fn key(&self, key: &str) -> String {
            if self.normalizing {
                key.trim_start_matches('/').to_string()
            } else {
                key.to_string()
            }
        }
    }

    impl BaseStore for RecordingStore {
        fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
            self.inner.get(namespace, &self.key(key))
        }

        fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
            self.inner.put(namespace, &self.key(key), value)
        }

        fn put_if_version(
            &self,
            namespace: &[String],
            key: &str,
            value: StoreValue,
            expected_version: u64,
        ) -> bool {
            self.inner
                .put_if_version(namespace, &self.key(key), value, expected_version)
        }

        fn supports_atomic_session_storage(&self) -> bool {
            true
        }

        fn supports_native_key_listing(&self) -> bool {
            self.native_listing
        }

        fn normalizes_keys(&self) -> bool {
            self.normalizing
        }

        fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem> {
            self.search_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.search(namespace, limit, offset)
        }

        fn list_keys(
            &self,
            namespace: &[String],
            prefix: Option<&str>,
            limit: usize,
            offset: usize,
        ) -> Vec<String> {
            self.list_keys_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(prefix) = prefix {
                self.prefixes.lock().unwrap().push(prefix.to_string());
            }
            let limit = self.page_cap.map_or(limit, |cap| limit.min(cap));
            self.inner.list_keys(namespace, prefix, limit, offset)
        }

        fn get_many(&self, namespace: &[String], keys: &[String]) -> Vec<StoreItem> {
            self.get_many_calls.fetch_add(1, Ordering::Relaxed);
            self.max_batch.fetch_max(keys.len(), Ordering::Relaxed);
            let normalized: Vec<String> = keys.iter().map(|key| self.key(key)).collect();
            self.inner.get_many(namespace, &normalized)
        }

        fn delete(&self, namespace: &[String], key: &str) {
            self.inner.delete(namespace, &self.key(key))
        }
    }

    #[tokio::test]
    async fn lookups_use_prefix_listing_and_bounded_batches_without_full_scans() {
        let store = Arc::new(RecordingStore::new(true));
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "alpha\nbeta").await.unwrap();
        fs.write(&ctx, "/root/sub/b.md", "alpha").await.unwrap();
        store.reset();

        assert_eq!(fs.ls(&ctx, "/root").await.unwrap().len(), 2);
        assert!(store.list_keys_calls.load(Ordering::Relaxed) > 0);
        assert!(store.get_many_calls.load(Ordering::Relaxed) > 0);
        assert_eq!(store.search_calls.load(Ordering::Relaxed), 0);

        store.reset();
        assert_eq!(fs.glob(&ctx, "**/*.md", "/root").await.unwrap().len(), 2);
        assert!(store.list_keys_calls.load(Ordering::Relaxed) > 0);
        assert_eq!(store.search_calls.load(Ordering::Relaxed), 0);

        store.reset();
        assert_eq!(
            fs.grep(&ctx, "alpha", Some("/root"), None)
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(store.list_keys_calls.load(Ordering::Relaxed) > 0);
        assert_eq!(store.search_calls.load(Ordering::Relaxed), 0);

        store.reset();
        assert!(fs.exists(&ctx, "/root/sub/b.md").await.unwrap());
        assert!(fs.exists(&ctx, "/root/sub").await.unwrap());
        assert_eq!(store.search_calls.load(Ordering::Relaxed), 0);

        store.reset();
        fs.move_path(&ctx, "/root/a.md", "/root/moved.md")
            .await
            .unwrap();
        assert!(store.get_many_calls.load(Ordering::Relaxed) > 0);
        assert_eq!(store.search_calls.load(Ordering::Relaxed), 0);

        store.reset();
        fs.delete(&ctx, "/root").await.unwrap();
        assert_eq!(store.search_calls.load(Ordering::Relaxed), 0);
        assert!(!fs.exists(&ctx, "/root/sub/b.md").await.unwrap());
    }

    #[tokio::test]
    async fn stores_without_native_listing_fall_back_to_search() {
        let store = Arc::new(RecordingStore::new(false));
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "a").await.unwrap();
        fs.write(&ctx, "/root/sub/b.md", "b").await.unwrap();
        store.reset();

        assert_eq!(fs.ls(&ctx, "/root").await.unwrap().len(), 2);
        assert!(store.search_calls.load(Ordering::Relaxed) > 0);
        assert_eq!(store.list_keys_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn short_listing_pages_do_not_end_the_scan() {
        let store = Arc::new(RecordingStore::new(true).with_page_cap(2));
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        for index in 0..5 {
            fs.write(&ctx, &format!("/dir/f{index}.md"), "x")
                .await
                .unwrap();
        }
        store.reset();

        let mut paths: Vec<String> = fs
            .ls(&ctx, "/dir")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "/dir/f0.md",
                "/dir/f1.md",
                "/dir/f2.md",
                "/dir/f3.md",
                "/dir/f4.md"
            ]
        );
        // Keys served two at a time need pages at 0, 2, 4 and the final empty page at 5.
        let pages = store
            .prefixes
            .lock()
            .unwrap()
            .iter()
            .filter(|prefix| prefix.as_str() == "/dir/")
            .count();
        assert_eq!(pages, 4);
    }

    #[tokio::test]
    async fn values_are_read_in_batches_of_at_most_five_hundred_keys() {
        let store = Arc::new(RecordingStore::new(true));
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        for index in 0..501 {
            store.inner.put(
                &default_ns(),
                &format!("/many/f{index:04}.md"),
                store_value("x"),
            );
        }
        store.reset();

        assert_eq!(fs.ls(&ctx, "/many").await.unwrap().len(), 501);
        assert_eq!(store.get_many_calls.load(Ordering::Relaxed), 2);
        assert!(
            store.max_batch.load(Ordering::Relaxed) <= 500,
            "each read must stay within the batch cap"
        );
    }

    #[tokio::test]
    async fn normalizing_store_queries_strip_the_leading_slash() {
        let store = Arc::new(RecordingStore::new(true).normalizing());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/root/a.md", "alpha").await.unwrap();
        fs.write(&ctx, "/root/sub/b.md", "beta").await.unwrap();
        assert!(store.inner.get(&default_ns(), "root/a.md").is_some());
        assert!(store.inner.get(&default_ns(), "/root/a.md").is_none());
        store.reset();

        assert!(fs.exists(&ctx, "/root/sub").await.unwrap());
        assert_eq!(
            fs.read(&ctx, "/root/a.md", 0, 0).await.unwrap().content,
            "alpha"
        );
        fs.delete(&ctx, "/root").await.unwrap();
        assert!(!fs.exists(&ctx, "/root/a.md").await.unwrap());
        let prefixes = store.prefixes.lock().unwrap().clone();
        assert!(!prefixes.is_empty());
        for prefix in prefixes {
            assert!(
                !prefix.starts_with('/'),
                "prefix {prefix:?} must drop the leading slash"
            );
        }
    }

    #[tokio::test]
    async fn write_stores_only_the_canonical_key() {
        let store = Arc::new(InMemoryStore::new());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "relative/a.md", "canonical").await.unwrap();
        let ns = default_ns();
        assert!(store.get(&ns, "/relative/a.md").is_some());
        assert!(store.get(&ns, "relative/a.md").is_none());
    }

    #[tokio::test]
    async fn legacy_and_canonical_aliases_are_read_and_deleted_together() {
        let store = Arc::new(InMemoryStore::new());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        let ns = default_ns();

        // A key stored in the historical slashless shape is readable under both spellings,
        // and keeps write create-if-absent.
        store.put(&ns, "notes/legacy.md", store_value("legacy"));
        assert_eq!(
            fs.read(&ctx, "/notes/legacy.md", 0, 0)
                .await
                .unwrap()
                .content,
            "legacy"
        );
        assert_eq!(
            fs.read(&ctx, "notes/legacy.md", 0, 0)
                .await
                .unwrap()
                .content,
            "legacy"
        );
        assert!(fs.exists(&ctx, "/notes/legacy.md").await.unwrap());
        assert!(
            fs.write(&ctx, "/notes/legacy.md", "new").await.is_err(),
            "an existing legacy alias must keep write create-if-absent"
        );
        fs.delete(&ctx, "/notes/legacy.md").await.unwrap();
        assert!(store.get(&ns, "notes/legacy.md").is_none());
        assert!(!fs.exists(&ctx, "/notes/legacy.md").await.unwrap());

        // When both shapes exist the canonical key wins and a subtree delete removes both.
        store.put(&ns, "/both/a.md", store_value("canonical"));
        store.put(&ns, "both/a.md", store_value("legacy"));
        assert_eq!(
            fs.read(&ctx, "/both/a.md", 0, 0).await.unwrap().content,
            "canonical"
        );
        let listed: Vec<String> = fs
            .ls(&ctx, "/both")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(listed, vec!["/both/a.md".to_string()]);
        fs.delete(&ctx, "/both").await.unwrap();
        assert!(store.get(&ns, "/both/a.md").is_none());
        assert!(store.get(&ns, "both/a.md").is_none());
    }

    #[tokio::test]
    async fn moving_a_path_onto_itself_is_a_no_op() {
        let store = Arc::new(InMemoryStore::new());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/keep/a.md", "body").await.unwrap();
        fs.move_path(&ctx, "/keep", "/keep").await.unwrap();
        fs.move_path(&ctx, "/keep", "/keep/").await.unwrap();
        fs.move_path(&ctx, "/keep/a.md", "keep/a.md").await.unwrap();
        assert_eq!(
            fs.read(&ctx, "/keep/a.md", 0, 0).await.unwrap().content,
            "body"
        );
        assert!(store.get(&default_ns(), "/keep/a.md").is_some());
    }

    #[tokio::test]
    async fn moving_a_legacy_keyed_subtree_removes_the_legacy_source() {
        let store = Arc::new(InMemoryStore::new());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        let ns = default_ns();
        store.put(&ns, "old/a.md", store_value("legacy"));

        fs.move_path(&ctx, "/old", "/new").await.unwrap();
        assert!(store.get(&ns, "old/a.md").is_none());
        assert_eq!(
            fs.read(&ctx, "/new/a.md", 0, 0).await.unwrap().content,
            "legacy"
        );
    }

    #[tokio::test]
    async fn move_overwrites_a_destination_that_exists_only_as_a_legacy_alias() {
        let store = Arc::new(InMemoryStore::new());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        let ns = default_ns();
        fs.write(&ctx, "/src/a.md", "source").await.unwrap();
        store.put(&ns, "dst/a.md", store_value("legacy-destination"));

        fs.move_path(&ctx, "/src/a.md", "/dst/a.md").await.unwrap();
        assert!(
            store.get(&ns, "/dst/a.md").is_none(),
            "the existing legacy destination must be reused, not duplicated"
        );
        let destination = store.get(&ns, "dst/a.md").unwrap();
        assert_eq!(
            destination.value.get("content").unwrap(),
            &serde_json::json!("source")
        );
        assert!(store.get(&ns, "/src/a.md").is_none());
    }

    #[tokio::test]
    async fn legacy_keys_are_listed_searched_and_globbed_under_their_canonical_paths() {
        let store = Arc::new(InMemoryStore::new());
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        let ns = default_ns();
        // A key stored in the historical slashless shape must be reported with the canonical
        // leading-slash path by every listing surface, not with the stored spelling.
        store.put(&ns, "notes/legacy.md", store_value("needle legacy"));

        let listed: Vec<String> = fs
            .ls(&ctx, "/notes")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(listed, vec!["/notes/legacy.md".to_string()]);

        let matches = fs.grep(&ctx, "needle", Some("/notes"), None).await.unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "/notes/legacy.md");

        let globbed: Vec<String> = fs
            .glob(&ctx, "**/*.md", "/notes")
            .await
            .unwrap()
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(globbed, vec!["/notes/legacy.md".to_string()]);
    }

    /// A store that ignores `offset` and repeats its first page forever, like a backend that
    /// does not honour pagination past the end of the namespace.
    struct StuckSearchStore {
        inner: InMemoryStore,
        search_calls: AtomicUsize,
    }

    impl BaseStore for StuckSearchStore {
        fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
            self.inner.get(namespace, key)
        }

        fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
            self.inner.put(namespace, key, value)
        }

        fn put_if_version(
            &self,
            namespace: &[String],
            key: &str,
            value: StoreValue,
            expected_version: u64,
        ) -> bool {
            self.inner
                .put_if_version(namespace, key, value, expected_version)
        }

        fn search(&self, namespace: &[String], _limit: usize, _offset: usize) -> Vec<StoreItem> {
            self.search_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.search(namespace, 1, 0)
        }

        fn delete(&self, namespace: &[String], key: &str) {
            self.inner.delete(namespace, key)
        }
    }

    #[tokio::test]
    async fn a_store_that_repeats_its_search_page_ends_the_scan() {
        let store = Arc::new(StuckSearchStore {
            inner: InMemoryStore::new(),
            search_calls: AtomicUsize::new(0),
        });
        let fs = RemoteFilesystem::with_default_namespace(store.clone());
        let ctx = RuntimeContext::new();
        fs.write(&ctx, "/stuck/a.md", "a").await.unwrap();
        store.search_calls.store(0, Ordering::Relaxed);

        let listed: Vec<String> = fs
            .ls(&ctx, "/stuck")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(listed, vec!["/stuck/a.md".to_string()]);
        assert!(
            store.search_calls.load(Ordering::Relaxed) <= 4,
            "the repeated first page must end the scan, saw {} calls",
            store.search_calls.load(Ordering::Relaxed)
        );
    }
}
