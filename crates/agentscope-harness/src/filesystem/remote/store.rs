//! Namespace-based key-value store abstractions, mirroring
//! `io.agentscope.harness.agent.filesystem.remote.store.*`.
//!
//! Items are organized by namespaces (hierarchical path-like tuples) and identified
//! by a key within each namespace. A namespace is an exact container, not a prefix:
//! keys are unique inside one namespace and every operation addresses exactly that
//! namespace, so child namespaces are never included in a listing. Every successful
//! write increments the item's version, enabling optimistic concurrency control via
//! [`BaseStore::put_if_version`].

use std::collections::HashMap;
use std::sync::Mutex;

use agentscope_core::agent::RuntimeContext;

/// A single item stored in a [`BaseStore`], stored as a string-keyed map.
pub type StoreValue = serde_json::Map<String, serde_json::Value>;

/// A single item retrieved from a [`BaseStore`].
///
/// `version` starts at 1 and increments on every successful write. A value of `0`
/// means the version is unknown (e.g. items returned by legacy implementations).
#[derive(Debug, Clone, PartialEq)]
pub struct StoreItem {
    pub key: String,
    pub value: StoreValue,
    pub version: u64,
}

impl StoreItem {
    pub fn new(key: impl Into<String>, value: StoreValue, version: u64) -> Self {
        Self {
            key: key.into(),
            value,
            version,
        }
    }
}

/// Abstract interface for a namespace-based key-value store.
pub trait BaseStore: Send + Sync {
    /// Gets a single item by namespace and key.
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem>;

    /// Stores or updates an item (last-write-wins).
    fn put(&self, namespace: &[String], key: &str, value: StoreValue);

    /// Conditional update (compare-and-swap): stores the item only when the current
    /// stored version matches `expected_version`. A value of `0` means "write only if
    /// the key does not yet exist".
    ///
    /// The default implementation always returns `false`; backends supporting
    /// distributed deployments should override it with a proper atomic check.
    fn put_if_version(
        &self,
        _namespace: &[String],
        _key: &str,
        _value: StoreValue,
        _expected_version: u64,
    ) -> bool {
        false
    }

    /// Declares whether [`BaseStore::put_if_version`] is genuinely atomic in this deployment.
    ///
    /// The session journal relies on compare-and-set being atomic across *all* writers
    /// sharing the namespace: a false negative only refuses journal use on this store, while
    /// a false positive would silently break the single-writer guarantee. The default is
    /// therefore `false`, and backends whose conditional write is a real CAS must opt in.
    fn supports_atomic_session_storage(&self) -> bool {
        false
    }

    /// Declares whether [`BaseStore::list_keys`] runs a keys-only query scoped by
    /// namespace and prefix instead of paging [`BaseStore::search`].
    fn supports_native_key_listing(&self) -> bool {
        false
    }

    /// Declares whether this store strips leading `/` characters from keys before
    /// addressing them (object stores write `{namespace}/{key}.json`).
    fn normalizes_keys(&self) -> bool {
        false
    }

    /// Searches for items in this namespace with pagination, ordered by key.
    fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem>;

    /// Lists the keys of this namespace under a prefix in stable backend order.
    ///
    /// `prefix` defaults to `""` (the whole namespace), `offset` counts only keys
    /// that match the prefix, and the result holds at most `limit` keys as stored,
    /// in backend order.
    ///
    /// The default implementation pages [`BaseStore::search`] 100 items at a time
    /// until it returns an empty page and filters on the prefix locally. A store
    /// whose `search` offset counts entries omitted from the response, or that can
    /// scan by key prefix without materializing values, should override this method.
    fn list_keys(
        &self,
        namespace: &[String],
        prefix: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let prefix = prefix.unwrap_or("");
        let mut skip = offset;
        let mut result = Vec::new();
        let mut raw_offset = 0usize;
        const PAGE_SIZE: usize = 100;
        loop {
            let page = self.search(namespace, PAGE_SIZE, raw_offset);
            if page.is_empty() {
                return result;
            }
            for item in &page {
                if !item.key.starts_with(prefix) {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                result.push(item.key.clone());
                if result.len() >= limit {
                    return result;
                }
            }
            raw_offset = match raw_offset.checked_add(page.len()) {
                Some(next) => next,
                None => return result,
            };
        }
    }

    /// Fetches several items in one call, so a caller holding a candidate set from
    /// [`BaseStore::list_keys`] does not pay one round trip per key.
    ///
    /// The result keeps request order and duplicates and skips missing keys. The
    /// default implementation calls [`BaseStore::get`] once per key; stores with a
    /// batch read should override it.
    fn get_many(&self, namespace: &[String], keys: &[String]) -> Vec<StoreItem> {
        if keys.is_empty() {
            return Vec::new();
        }
        keys.iter()
            .filter_map(|key| self.get(namespace, key))
            .collect()
    }

    /// Deletes an item by namespace and key.
    fn delete(&self, namespace: &[String], key: &str);
}

/// Maximum number of keys read per statement by batch-capable stores.
pub const MAX_KEYS_PER_STATEMENT: usize = 500;

/// Contiguous batches of `keys`, in order, each at most [`MAX_KEYS_PER_STATEMENT`].
pub fn key_batches(keys: &[String]) -> impl Iterator<Item = &[String]> {
    keys.chunks(MAX_KEYS_PER_STATEMENT)
}

/// Finds the exclusive upper bound for a UTF-8 bytewise prefix range, if one exists.
///
/// Scans from the right for the first code point that can be incremented, skipping
/// `char::MAX`. An empty prefix, or one made only of `char::MAX`, has no successor
/// and yields `None`.
pub fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut end = prefix.len();
    while end > 0 {
        let ch = prefix[..end].chars().next_back()?;
        end -= ch.len_utf8();
        if ch == char::MAX {
            continue;
        }
        // The next scalar value after U+D7FF skips the UTF-16 surrogate range.
        let successor = char::from_u32(ch as u32 + 1).unwrap_or('\u{E000}');
        return Some(format!("{}{}", &prefix[..end], successor));
    }
    None
}

/// Produces a namespace tuple for [`BaseStore`] operations at call time.
///
/// Unlike a static namespace, a `NamespaceFactory` is invoked on every store
/// operation, allowing the namespace to vary based on the per-call [`RuntimeContext`].
pub trait NamespaceFactory: Send + Sync {
    fn get_namespace(&self, runtime_context: &RuntimeContext) -> Vec<String>;
}

/// A [`NamespaceFactory`] returning a fixed namespace tuple.
#[derive(Debug, Clone)]
pub struct StaticNamespace(pub Vec<String>);

impl NamespaceFactory for StaticNamespace {
    fn get_namespace(&self, _runtime_context: &RuntimeContext) -> Vec<String> {
        self.0.clone()
    }
}

/// A [`NamespaceFactory`] returning the default single-segment `["filesystem"]`.
#[derive(Debug, Clone, Default)]
pub struct DefaultNamespace;

impl NamespaceFactory for DefaultNamespace {
    fn get_namespace(&self, _runtime_context: &RuntimeContext) -> Vec<String> {
        vec!["filesystem".to_string()]
    }
}

/// Thread-safe in-memory implementation of [`BaseStore`].
///
/// Items are keyed by an immutable namespace tuple and item key pair. Namespace
/// components and keys are opaque strings, including empty strings and `'\0'`, and
/// namespaces are compared component by component.
#[derive(Default)]
pub struct InMemoryStore {
    store: Mutex<HashMap<(Vec<String>, String), StoreItem>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of items currently stored.
    pub fn size(&self) -> usize {
        self.store.lock().unwrap().len()
    }

    /// Removes all items from the store.
    pub fn clear(&self) {
        self.store.lock().unwrap().clear();
    }
}

impl BaseStore for InMemoryStore {
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
        self.store
            .lock()
            .unwrap()
            .get(&(namespace.to_vec(), key.to_string()))
            .cloned()
    }

    fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
        let ck = (namespace.to_vec(), key.to_string());
        let mut guard = self.store.lock().unwrap();
        let next_version = guard.get(&ck).map_or(1, |existing| existing.version + 1);
        guard.insert(ck, StoreItem::new(key, value, next_version));
    }

    fn put_if_version(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> bool {
        let ck = (namespace.to_vec(), key.to_string());
        let mut guard = self.store.lock().unwrap();
        let current_version = guard.get(&ck).map_or(0, |existing| existing.version);
        if current_version != expected_version {
            return false;
        }
        guard.insert(ck, StoreItem::new(key, value, current_version + 1));
        true
    }

    /// `put_if_version` compares and swaps under one mutex guard, so it is a real CAS for
    /// every writer that reaches this store instance.
    fn supports_atomic_session_storage(&self) -> bool {
        true
    }

    fn supports_native_key_listing(&self) -> bool {
        true
    }

    fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem> {
        if limit == 0 {
            return Vec::new();
        }
        let guard = self.store.lock().unwrap();
        let mut matches: Vec<StoreItem> = guard
            .iter()
            .filter(|(k, _)| k.0.as_slice() == namespace)
            .map(|(_, item)| item.clone())
            .collect();
        matches.sort_by(|a, b| a.key.cmp(&b.key));
        let start = offset.min(matches.len());
        let end = start.saturating_add(limit).min(matches.len());
        matches[start..end].to_vec()
    }

    fn list_keys(
        &self,
        namespace: &[String],
        prefix: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let prefix = prefix.unwrap_or("");
        let guard = self.store.lock().unwrap();
        let mut matches: Vec<String> = guard
            .iter()
            .filter(|(k, _)| k.0.as_slice() == namespace && k.1.starts_with(prefix))
            .map(|(_, item)| item.key.clone())
            .collect();
        matches.sort();
        let start = offset.min(matches.len());
        let end = start.saturating_add(limit).min(matches.len());
        matches[start..end].to_vec()
    }

    fn delete(&self, namespace: &[String], key: &str) {
        self.store
            .lock()
            .unwrap()
            .remove(&(namespace.to_vec(), key.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns() -> Vec<String> {
        vec![
            "sessions".to_string(),
            "s1".to_string(),
            "filesystem".to_string(),
        ]
    }

    fn value(content: &str) -> StoreValue {
        let mut m = StoreValue::new();
        m.insert(
            "content".to_string(),
            serde_json::Value::String(content.to_string()),
        );
        m
    }

    #[test]
    fn put_assigns_increasing_versions() {
        let store = InMemoryStore::new();
        store.put(&ns(), "a.txt", value("one"));
        assert_eq!(store.get(&ns(), "a.txt").unwrap().version, 1);
        store.put(&ns(), "a.txt", value("two"));
        let item = store.get(&ns(), "a.txt").unwrap();
        assert_eq!(item.version, 2);
        assert_eq!(
            item.value.get("content").unwrap(),
            &serde_json::json!("two")
        );
    }

    #[test]
    fn put_if_version_create_if_absent() {
        let store = InMemoryStore::new();
        assert!(store.put_if_version(&ns(), "a.txt", value("one"), 0));
        assert!(!store.put_if_version(&ns(), "a.txt", value("two"), 0));
        assert_eq!(
            store
                .get(&ns(), "a.txt")
                .unwrap()
                .value
                .get("content")
                .unwrap(),
            &serde_json::json!("one")
        );
        assert!(store.put_if_version(&ns(), "a.txt", value("three"), 1));
        assert_eq!(store.get(&ns(), "a.txt").unwrap().version, 2);
    }

    #[test]
    fn search_is_scoped_paginated_and_sorted() {
        let store = InMemoryStore::new();
        store.put(&ns(), "c.txt", value("c"));
        store.put(&ns(), "a.txt", value("a"));
        store.put(&ns(), "b.txt", value("b"));
        store.put(&vec!["other".to_string()], "x.txt", value("x"));
        let page = store.search(&ns(), 2, 0);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].key, "a.txt");
        assert_eq!(page[1].key, "b.txt");
        let page2 = store.search(&ns(), 2, 2);
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].key, "c.txt");
    }

    #[test]
    fn delete_removes_only_target_key() {
        let store = InMemoryStore::new();
        store.put(&ns(), "a.txt", value("a"));
        store.put(&ns(), "b.txt", value("b"));
        store.delete(&ns(), "a.txt");
        assert!(store.get(&ns(), "a.txt").is_none());
        assert!(store.get(&ns(), "b.txt").is_some());
        assert_eq!(store.size(), 1);
    }

    fn content_of(item: &StoreItem) -> &str {
        item.value
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    }

    #[test]
    fn search_and_list_keys_exclude_child_namespaces() {
        let store = InMemoryStore::new();
        let parent = vec!["a".to_string()];
        let child = vec!["a".to_string(), "b".to_string()];
        let sibling = vec!["ab".to_string()];
        store.put(&parent, "parent", value("p"));
        store.put(&child, "child", value("c"));
        store.put(&sibling, "sib", value("s"));

        let found: Vec<String> = store
            .search(&parent, 100, 0)
            .into_iter()
            .map(|i| i.key)
            .collect();
        assert_eq!(found, vec!["parent"]);
        assert_eq!(store.list_keys(&parent, None, 100, 0), vec!["parent"]);
        assert_eq!(store.list_keys(&parent, Some(""), 100, 0), vec!["parent"]);
        assert_eq!(store.list_keys(&sibling, Some(""), 100, 0), vec!["sib"]);
        assert!(store
            .list_keys(&vec!["missing".to_string()], None, 100, 0)
            .is_empty());
    }

    #[test]
    fn namespace_is_compared_component_by_component() {
        let store = InMemoryStore::new();
        store.put(&[], "k", value("empty"));
        store.put(&vec![String::new()], "k", value("one-empty-segment"));
        store.put(&vec!["a\0b".to_string()], "k", value("nul-segment"));
        store.put(
            &vec!["a".to_string(), "b".to_string()],
            "k",
            value("two-segments"),
        );

        assert_eq!(content_of(&store.get(&[], "k").unwrap()), "empty");
        assert_eq!(
            content_of(&store.get(&vec![String::new()], "k").unwrap()),
            "one-empty-segment"
        );
        assert_eq!(
            content_of(&store.get(&vec!["a\0b".to_string()], "k").unwrap()),
            "nul-segment"
        );
        assert_eq!(
            content_of(
                &store
                    .get(&vec!["a".to_string(), "b".to_string()], "k")
                    .unwrap()
            ),
            "two-segments"
        );
        assert_eq!(
            store.list_keys(&vec!["a\0b".to_string()], None, 10, 0),
            vec!["k"]
        );
    }

    #[test]
    fn empty_keys_and_keys_with_nul_are_stored_as_is() {
        let store = InMemoryStore::new();
        let ns = vec!["ws".to_string()];
        store.put(&ns, "", value("empty-key"));
        store.put(&ns, "a\0b", value("nul-key"));

        assert_eq!(content_of(&store.get(&ns, "").unwrap()), "empty-key");
        assert_eq!(content_of(&store.get(&ns, "a\0b").unwrap()), "nul-key");
        assert_eq!(store.list_keys(&ns, None, 10, 0), vec!["", "a\0b"]);
        assert_eq!(store.get_many(&ns, &[String::from("")]).len(), 1);
    }

    #[test]
    fn in_memory_list_keys_filters_sorts_and_paginates() {
        let store = InMemoryStore::new();
        let ns = vec!["ws".to_string()];
        store.put(&ns, "/memory/b.md", value("b"));
        store.put(&ns, "/memory/a.md", value("a"));
        store.put(&ns, "/other/c.md", value("c"));
        store.put(&ns, "a%b.md", value("pct"));
        store.put(&ns, "a_b.md", value("underscore"));
        store.put(&ns, "axb.md", value("x"));

        assert_eq!(
            store.list_keys(&ns, Some("/memory/"), 100, 0),
            vec!["/memory/a.md", "/memory/b.md"]
        );
        assert_eq!(store.list_keys(&ns, Some("f"), 2, 0), Vec::<String>::new());
        assert_eq!(store.list_keys(&ns, None, 100, 0).len(), 6);
        assert_eq!(
            store.list_keys(&ns, None, 2, 1),
            vec!["/memory/b.md", "/other/c.md"]
        );
        assert!(store.list_keys(&ns, None, 2, 10).is_empty());
        assert!(store.list_keys(&ns, None, 0, 0).is_empty());
        // Prefix matching is literal, not a LIKE pattern.
        assert_eq!(store.list_keys(&ns, Some("a%"), 100, 0), vec!["a%b.md"]);
        assert_eq!(store.list_keys(&ns, Some("a_"), 100, 0), vec!["a_b.md"]);
        assert!(store.supports_native_key_listing());
    }

    #[test]
    fn in_memory_get_many_keeps_order_duplicates_and_skips_missing() {
        let store = InMemoryStore::new();
        let ns = vec!["ws".to_string()];
        store.put(&ns, "b", value("b"));
        store.put(&ns, "a", value("a"));

        let keys: Vec<String> = ["b", "missing", "a", "b"]
            .into_iter()
            .map(String::from)
            .collect();
        let items = store.get_many(&ns, &keys);
        let found: Vec<&str> = items.iter().map(content_of).collect();
        assert_eq!(found, vec!["b", "a", "b"]);
        assert!(store.get_many(&ns, &[]).is_empty());
        assert!(store.get_many(&ns, &[String::from("missing")]).is_empty());
    }

    struct PagedStore {
        pages: Vec<(usize, Vec<StoreItem>)>,
    }

    impl BaseStore for PagedStore {
        fn get(&self, _namespace: &[String], _key: &str) -> Option<StoreItem> {
            None
        }

        fn put(&self, _namespace: &[String], _key: &str, _value: StoreValue) {}

        fn search(&self, _namespace: &[String], _limit: usize, offset: usize) -> Vec<StoreItem> {
            self.pages
                .iter()
                .find(|(page_offset, _)| *page_offset == offset)
                .map(|(_, page)| page.clone())
                .unwrap_or_default()
        }

        fn delete(&self, _namespace: &[String], _key: &str) {}
    }

    fn empty_value() -> StoreValue {
        StoreValue::new()
    }

    #[test]
    fn default_list_keys_pages_after_short_pages_and_counts_only_matches() {
        let store = PagedStore {
            pages: vec![
                (
                    0,
                    vec![
                        StoreItem::new("other", empty_value(), 1),
                        StoreItem::new("notes/a", empty_value(), 1),
                    ],
                ),
                (2, vec![StoreItem::new("notes/b", empty_value(), 1)]),
            ],
        };
        let ns = vec!["ws".to_string()];

        assert!(!store.supports_native_key_listing());
        assert!(!store.normalizes_keys());
        assert_eq!(store.list_keys(&ns, Some("notes/"), 1, 1), vec!["notes/b"]);
        assert_eq!(
            store.list_keys(&ns, Some("notes/"), 10, 0),
            vec!["notes/a", "notes/b"]
        );
        assert!(store.list_keys(&ns, Some("notes/"), 0, 0).is_empty());
    }

    #[test]
    fn key_batches_splits_at_the_statement_limit_and_keeps_order() {
        let keys = |count: usize| -> Vec<String> { (0..count).map(|i| format!("k{i}")).collect() };
        let sizes = |count: usize| -> Vec<usize> {
            let all = keys(count);
            key_batches(&all).map(|batch| batch.len()).collect()
        };

        assert_eq!(sizes(0), Vec::<usize>::new());
        assert_eq!(sizes(1), vec![1]);
        assert_eq!(sizes(500), vec![500]);
        assert_eq!(sizes(501), vec![500, 1]);
        assert_eq!(sizes(1000), vec![500, 500]);
        assert_eq!(sizes(1200), vec![500, 500, 200]);

        let all = keys(1200);
        let flattened: Vec<String> = key_batches(&all).flatten().cloned().collect();
        assert_eq!(flattened, all);
    }

    #[test]
    fn prefix_upper_bound_increments_the_last_code_point() {
        assert_eq!(prefix_upper_bound(""), None);
        assert_eq!(prefix_upper_bound("a").as_deref(), Some("b"));
        assert_eq!(prefix_upper_bound("ab").as_deref(), Some("ac"));
        // DEL (U+007F) still has a successor.
        assert_eq!(prefix_upper_bound("a\u{7E}").as_deref(), Some("a\u{7F}"));
        assert_eq!(prefix_upper_bound("\u{7F}").as_deref(), Some("\u{80}"));
        assert_eq!(
            prefix_upper_bound("a\u{FFFF}").as_deref(),
            Some("a\u{10000}")
        );
        // The successor skips the UTF-16 surrogate range.
        assert_eq!(
            prefix_upper_bound("a\u{D7FF}").as_deref(),
            Some("a\u{E000}")
        );
        assert_eq!(
            prefix_upper_bound("a\u{E000}").as_deref(),
            Some("a\u{E001}")
        );
        assert_eq!(
            prefix_upper_bound("a\u{1F600}").as_deref(),
            Some("a\u{1F601}")
        );
        // A trailing char::MAX has no successor, so the scan moves left.
        assert_eq!(prefix_upper_bound("a\u{10FFFF}").as_deref(), Some("b"));
        assert_eq!(prefix_upper_bound("\u{10FFFF}"), None);
        assert_eq!(prefix_upper_bound("\u{10FFFF}\u{10FFFF}"), None);
    }
}
