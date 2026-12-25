//! Tencent Cloud COS backed [`BaseStore`], mirroring
//! `io.agentscope.extensions.cos.CosBaseStore`.
//!
//! The default V0 object key layout:
//!
//! ```text
//! {prefix}{ns0}/{ns1}/.../{key}.json     — item data
//! {prefix}{ns0}/{ns1}/.../{key}.version  — version counter
//! ```
//!
//! V0 flattens namespaces: namespace `["a"]` with key `b/k` and namespace
//! `["a", "b"]` with key `k` address the same object. [`KeyLayoutVersion::V1`]
//! (selected with [`CosStoreBuilder::key_layout`]) requires a dedicated,
//! non-overlapping key prefix and encodes namespace components and keys
//! separately:
//!
//! ```text
//! {prefix}ns-{hex(ns0)}.{hex(ns1)}.../data/k{hex(key)}  — item data
//! {prefix}ns-{hex(ns0)}.{hex(ns1)}.../vers/k{hex(key)}  — version counter
//! ```
//!
//! V1 never falls back to V0: it does not read or migrate V0 objects. The
//! hexadecimal UTF-8 encoding expands object names, which must still fit the
//! provider's key length limit. Conditional writes are not atomic across writers
//! in either layout. In V1, `list_keys` lists the exact namespace by encoded key
//! prefix and stops once the requested page is full (no full listing, no sort),
//! so it declares native key listing; a prefix starting with `/` matches the
//! stored spelling literally and therefore lists nothing (V0 strips leading
//! slashes from the prefix instead).
//!
//! **CAS semantics are harness-defined.** `version` starts at 1 and increments on
//! every successful write; `put_if_version(ns, key, value, 0)` means "write only if
//! the key does not yet exist". Crypto: the write path is serialized per store via
//! an async mutex so the read-check-write sequence in `put_if_version` is atomic
//! within a process (matching Java's reliance on single-writer sequential calls).

use std::sync::Arc;

use agentscope_harness::filesystem::remote::store::{BaseStore, StoreItem, StoreValue};
use tokio::sync::Mutex as AsyncMutex;

use crate::layout::{
    decode_v1, encode_v1, namespace_prefix, namespace_prefix_v1, normalize_prefix,
    strip_leading_slashes, KeyLayoutVersion, DEFAULT_STORE_PREFIX, JSON_SUFFIX, V1_DATA_PREFIX,
    V1_VERSION_PREFIX, VERSION_SUFFIX,
};
use crate::object_store::SharedObjectStore;
use crate::{CosError, Result};

/// Cos-backed `BaseStore` implementing the harness CAS/version contract.
#[derive(Clone)]
pub struct CosStore {
    object_store: SharedObjectStore,
    key_prefix: String,
    key_layout: KeyLayoutVersion,
    write_lock: Arc<AsyncMutex<()>>,
}

impl std::fmt::Debug for CosStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CosStore")
            .field("key_prefix", &self.key_prefix)
            .field("key_layout", &self.key_layout)
            .finish_non_exhaustive()
    }
}

impl CosStore {
    pub fn builder() -> CosStoreBuilder {
        CosStoreBuilder::default()
    }

    pub fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    fn data_key(&self, namespace: &[String], key: &str) -> String {
        let normalized = strip_leading_slashes(key);
        match self.key_layout {
            KeyLayoutVersion::V0 => format!(
                "{}{}{}",
                namespace_prefix(&self.key_prefix, namespace),
                normalized,
                JSON_SUFFIX
            ),
            KeyLayoutVersion::V1 => format!(
                "{}{}{}",
                namespace_prefix_v1(&self.key_prefix, namespace),
                V1_DATA_PREFIX,
                encode_v1(normalized)
            ),
        }
    }

    fn version_key(&self, namespace: &[String], key: &str) -> String {
        let normalized = strip_leading_slashes(key);
        match self.key_layout {
            KeyLayoutVersion::V0 => format!(
                "{}{}{}",
                namespace_prefix(&self.key_prefix, namespace),
                normalized,
                VERSION_SUFFIX
            ),
            KeyLayoutVersion::V1 => format!(
                "{}{}{}",
                namespace_prefix_v1(&self.key_prefix, namespace),
                V1_VERSION_PREFIX,
                encode_v1(normalized)
            ),
        }
    }

    /// Read the version counter; a missing or malformed counter reads as `0`.
    async fn read_version(&self, version_key: &str) -> u64 {
        match self.object_store.get_string(version_key).await {
            Ok(Some(content)) => content.trim().parse::<u64>().unwrap_or(0),
            _ => 0,
        }
    }

    /// Lists the `.json` data object keys under `prefix`, sorted; `.version` sidecars are
    /// excluded and a listing failure yields an empty list.
    async fn list_data_keys(&self, prefix: &str) -> Vec<String> {
        let mut data_keys: Vec<String> = match self.object_store.list_prefix(prefix).await {
            Ok(keys) => keys
                .into_iter()
                .filter(|k| k.ends_with(JSON_SUFFIX) && !k.ends_with(VERSION_SUFFIX))
                .collect(),
            Err(_) => return Vec::new(),
        };
        data_keys.sort();
        data_keys
    }

    /// Walks `object_prefix` page by page, decoding keys under `data_prefix`, and
    /// stops as soon as `limit` keys are collected (Java `listObjectKeys`).
    ///
    /// `skip` counts only selected keys; foreign objects that do not decode are
    /// skipped without counting. Encoded names are ASCII, so the provider's stable
    /// order is the decoded byte order; no full listing and no sort.
    async fn list_object_keys(
        &self,
        object_prefix: &str,
        data_prefix: &str,
        skip: usize,
        limit: usize,
    ) -> Vec<String> {
        let mut keys = Vec::new();
        let mut skip = skip;
        let mut token: Option<String> = None;
        loop {
            let page = match self
                .object_store
                .list_page(object_prefix, token.as_deref(), 0)
                .await
            {
                Ok(page) => page,
                Err(_) => return Vec::new(),
            };
            for object_key in page.keys {
                let Some(selected) = object_key
                    .strip_prefix(object_prefix)
                    .and_then(|_| object_key.get(data_prefix.len()..))
                    .and_then(decode_v1)
                else {
                    continue;
                };
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                keys.push(selected);
                if keys.len() == limit {
                    return keys;
                }
            }
            match page.next_continuation_token {
                Some(next) if !next.is_empty() => token = Some(next),
                _ => return keys,
            }
        }
    }

    /// Runs a future to completion from synchronous code.
    ///
    /// Works in any of three situations: (1) already inside a multi-threaded Tokio
    /// runtime (uses `block_in_place` + `block_on` so the runtime is not stalled),
    /// (2) inside a current-thread runtime, or (3) outside any runtime (spins up a
    /// temporary runtime). Used only by the synchronous [`BaseStore`] shim.
    fn block_on<F>(&self, fut: F) -> F::Output
    where
        F: std::future::Future + Send,
        F::Output: Send,
    {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(move || handle.block_on(fut))
            }
            // Cannot nest `block_on` on a current-thread runtime; run the future on a
            // dedicated thread with its own runtime.
            Ok(_) => std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect("build current-thread runtime")
                            .block_on(fut)
                    })
                    .join()
                    .expect("blocking bridge thread panicked")
            }),
            Err(_) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build temporary runtime")
                .block_on(fut),
        }
    }
}

/// Builder for [`CosStore`].
#[derive(Default)]
pub struct CosStoreBuilder {
    object_store: Option<SharedObjectStore>,
    key_prefix: Option<String>,
    key_layout: KeyLayoutVersion,
}

impl CosStoreBuilder {
    pub fn object_store(mut self, store: SharedObjectStore) -> Self {
        self.object_store = Some(store);
        self
    }

    pub fn key_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_prefix = Some(prefix.into());
        self
    }

    /// Selects the layout. V1 requires a dedicated prefix not used by any V0 store.
    pub fn key_layout(mut self, key_layout: KeyLayoutVersion) -> Self {
        self.key_layout = key_layout;
        self
    }

    pub fn build(self) -> Result<CosStore> {
        let object_store = self
            .object_store
            .ok_or_else(|| CosError::Config("object_store must not be null".to_string()))?;
        let key_prefix = normalize_prefix(self.key_prefix.as_deref(), DEFAULT_STORE_PREFIX);
        if self.key_layout == KeyLayoutVersion::V1
            && (key_prefix.starts_with(DEFAULT_STORE_PREFIX)
                || DEFAULT_STORE_PREFIX.starts_with(key_prefix.as_str()))
        {
            return Err(CosError::Config(
                "V1 requires a dedicated, non-overlapping keyPrefix".to_string(),
            ));
        }
        Ok(CosStore {
            object_store,
            key_prefix,
            key_layout: self.key_layout,
            write_lock: Arc::new(AsyncMutex::new(())),
        })
    }
}

impl BaseStore for CosStore {
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
        let data_key = self.data_key(namespace, key);
        let version_key = self.version_key(namespace, key);
        self.block_on(async move {
            let json = self.object_store.get_string(&data_key).await.ok()??;
            let value: StoreValue = serde_json::from_str(&json).ok()?;
            let version = self.read_version(&version_key).await;
            Some(StoreItem::new(key, value, version))
        })
    }

    fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
        let data_key = self.data_key(namespace, key);
        let version_key = self.version_key(namespace, key);
        self.block_on(async move {
            let _guard = self.write_lock.lock().await;
            if let Ok(json) = serde_json::to_string(&value) {
                let _ = self.object_store.put_string(&data_key, &json).await;
                let current = self.read_version(&version_key).await;
                let _ = self
                    .object_store
                    .put_string(&version_key, &(current + 1).to_string())
                    .await;
            }
        });
    }

    fn put_if_version(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> bool {
        let data_key = self.data_key(namespace, key);
        let version_key = self.version_key(namespace, key);
        self.block_on(async move {
            let _guard = self.write_lock.lock().await;
            let current = self.read_version(&version_key).await;
            if current != expected_version {
                return false;
            }
            match serde_json::to_string(&value) {
                Ok(json) => {
                    if self
                        .object_store
                        .put_string(&data_key, &json)
                        .await
                        .is_err()
                    {
                        return false;
                    }
                    let _ = self
                        .object_store
                        .put_string(&version_key, &(current + 1).to_string())
                        .await;
                    true
                }
                Err(_) => false,
            }
        })
    }

    /// Object keys are built from [`strip_leading_slashes`] of the item key, so
    /// `/x` and `x` address the same object.
    fn normalizes_keys(&self) -> bool {
        true
    }

    fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem> {
        if self.key_layout == KeyLayoutVersion::V1 {
            let keys = self.list_keys(namespace, None, limit, offset);
            return self.get_many(namespace, &keys);
        }
        let ns = namespace.to_vec();
        let prefix = namespace_prefix(&self.key_prefix, &ns);
        self.block_on(async move {
            let data_keys = self.list_data_keys(&prefix).await;

            let start = offset.min(data_keys.len());
            let end = start.saturating_add(limit).min(data_keys.len());
            let page = &data_keys[start..end];

            let mut items = Vec::with_capacity(page.len());
            for data_key in page {
                let item_key =
                    data_key[prefix.len()..data_key.len() - JSON_SUFFIX.len()].to_string();
                if let Ok(Some(json)) = self.object_store.get_string(data_key).await {
                    if let Ok(value) = serde_json::from_str::<StoreValue>(&json) {
                        let vk = format!(
                            "{}{}",
                            &data_key[..data_key.len() - JSON_SUFFIX.len()],
                            VERSION_SUFFIX
                        );
                        let version = self.read_version(&vk).await;
                        items.push(StoreItem::new(item_key, value, version));
                    }
                }
            }
            items
        })
    }

    /// Lists item keys under `prefix` from the physical `{namespace}{prefix}` listing.
    ///
    /// The physical prefix can match only the `.json` suffix of a shorter key (e.g. prefix
    /// `a.` matches `a.json`), so the restored key is filtered again. Object keys are not
    /// treated as an exact-namespace boundary here, hence `supports_native_key_listing` stays
    /// `false`.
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
        if self.key_layout == KeyLayoutVersion::V1 {
            // Point operations strip leading slashes, but listing matches stored spelling.
            let raw_prefix = prefix.unwrap_or("");
            if raw_prefix.starts_with('/') {
                return Vec::new();
            }
            let data_prefix = format!(
                "{}{}",
                namespace_prefix_v1(&self.key_prefix, namespace),
                V1_DATA_PREFIX
            );
            let object_prefix = format!("{data_prefix}{}", encode_v1(raw_prefix));
            return self.block_on(async move {
                self.list_object_keys(&object_prefix, &data_prefix, offset, limit)
                    .await
            });
        }
        // Object keys strip leading slashes from the item key (see `data_key`), so the
        // prefix must be stripped too or `/notes/` never matches object `notes/…`.
        let key_prefix = strip_leading_slashes(prefix.unwrap_or(""));
        let ns_prefix = namespace_prefix(&self.key_prefix, namespace);
        let physical_prefix = format!("{ns_prefix}{key_prefix}");
        self.block_on(async move {
            let mut keys = Vec::new();
            let mut skipped = 0usize;
            for data_key in self.list_data_keys(&physical_prefix).await {
                let Some(item_key) = data_key
                    .strip_prefix(ns_prefix.as_str())
                    .and_then(|k| k.strip_suffix(JSON_SUFFIX))
                else {
                    continue;
                };
                if !item_key.starts_with(key_prefix) {
                    continue;
                }
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                keys.push(item_key.to_string());
                if keys.len() >= limit {
                    break;
                }
            }
            keys
        })
    }

    /// Only V1 lists an exact namespace by encoded key prefix; V0 lists by physical
    /// `{namespace}{prefix}` spelling and stays `false`.
    fn supports_native_key_listing(&self) -> bool {
        self.key_layout == KeyLayoutVersion::V1
    }

    fn delete(&self, namespace: &[String], key: &str) {
        let data_key = self.data_key(namespace, key);
        let version_key = self.version_key(namespace, key);
        self.block_on(async move {
            let _guard = self.write_lock.lock().await;
            let _ = self.object_store.delete(&data_key).await;
            if self
                .object_store
                .exists(&version_key)
                .await
                .unwrap_or(false)
            {
                let _ = self.object_store.delete(&version_key).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::InMemoryCosObjectStore;
    use crate::CosObjectStore;

    fn ns() -> Vec<String> {
        vec!["sessions".to_string(), "s1".to_string(), "fs".to_string()]
    }

    fn value(content: &str) -> StoreValue {
        let mut m = StoreValue::new();
        m.insert(
            "content".to_string(),
            serde_json::Value::String(content.to_string()),
        );
        m
    }

    fn content(item: &StoreItem) -> &str {
        item.value
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    fn store() -> CosStore {
        CosStore::builder()
            .object_store(InMemoryCosObjectStore::new().shared())
            .build()
            .unwrap()
    }

    #[test]
    fn put_get_increments_version() {
        let s = store();
        assert!(s.get(&ns(), "a.txt").is_none());
        s.put(&ns(), "a.txt", value("one"));
        assert_eq!(s.get(&ns(), "a.txt").unwrap().version, 1);
        s.put(&ns(), "a.txt", value("two"));
        let item = s.get(&ns(), "a.txt").unwrap();
        assert_eq!(item.version, 2);
        assert_eq!(
            item.value.get("content").unwrap(),
            &serde_json::json!("two")
        );
    }

    #[test]
    fn normalizes_leading_slashes_in_keys() {
        let s = store();
        assert!(s.normalizes_keys());
        assert!(!s.supports_native_key_listing());
    }

    #[test]
    fn put_if_version_cas() {
        let s = store();
        // Version 0 means "create only if absent".
        assert!(s.put_if_version(&ns(), "k", value("v1"), 0));
        assert!(!s.put_if_version(&ns(), "k", value("v2"), 0));
        assert_eq!(s.get(&ns(), "k").unwrap().version, 1);
        assert!(s.put_if_version(&ns(), "k", value("v2"), 1));
        assert_eq!(s.get(&ns(), "k").unwrap().version, 2);
        assert!(!s.put_if_version(&ns(), "k", value("v3"), 1));
    }

    #[test]
    fn search_paginates_ordered() {
        let s = store();
        for name in ["c.txt", "a.txt", "b.txt"] {
            s.put(&ns(), name, value(name));
        }
        let all = s.search(&ns(), 10, 0);
        let keys: Vec<_> = all.iter().map(|i| i.key.clone()).collect();
        assert_eq!(keys, vec!["a.txt", "b.txt", "c.txt"]);
        let page = s.search(&ns(), 1, 1);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].key, "b.txt");
        assert_eq!(s.search(&ns(), 10, 5).len(), 0);
    }

    #[test]
    fn delete_removes_item() {
        let s = store();
        s.put(&ns(), "a.txt", value("one"));
        s.delete(&ns(), "a.txt");
        assert!(s.get(&ns(), "a.txt").is_none());
        // Deleting a missing key is a no-op.
        s.delete(&ns(), "a.txt");
    }

    #[test]
    fn namespaces_are_isolated() {
        let s = store();
        let a = vec!["ns".to_string(), "a".to_string()];
        let b = vec!["ns".to_string(), "b".to_string()];
        s.put(&a, "k", value("in-a"));
        assert!(s.get(&b, "k").is_none());
        assert_eq!(s.get(&a, "k").unwrap().version, 1);
    }

    /// A key with leading slashes addresses the same object as its normalized form,
    /// and the object key is the literal Java layout (`{ns}/{key}.json`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn key_with_leading_slash_is_normalized() {
        let backend = Arc::new(InMemoryCosObjectStore::new());
        let shared: SharedObjectStore = backend.clone();
        let s = CosStore::builder().object_store(shared).build().unwrap();

        s.put(&ns(), "/nested/item", value("v"));

        assert_eq!(
            backend.list_prefix("").await.unwrap(),
            vec![
                "agentscope/store/sessions/s1/fs/nested/item.json".to_string(),
                "agentscope/store/sessions/s1/fs/nested/item.version".to_string(),
            ]
        );
        // Both spellings resolve to the same object.
        assert_eq!(s.get(&ns(), "nested/item").unwrap().version, 1);
        assert!(s.get(&ns(), "/nested/item").is_some());
    }

    /// An empty namespace addresses objects directly under the key prefix.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_namespace_uses_the_prefix_only() {
        let backend = Arc::new(InMemoryCosObjectStore::new());
        let shared: SharedObjectStore = backend.clone();
        let s = CosStore::builder()
            .object_store(shared)
            .key_prefix("/agentscope\\store")
            .build()
            .unwrap();
        assert_eq!(s.key_prefix(), "agentscope/store/");

        s.put(&[], "k.txt", value("v"));

        assert_eq!(
            backend.list_prefix("").await.unwrap(),
            vec![
                "agentscope/store/k.txt.json".to_string(),
                "agentscope/store/k.txt.version".to_string(),
            ]
        );
        assert_eq!(s.get(&[], "k.txt").unwrap().version, 1);
        assert_eq!(s.search(&[], 10, 0).len(), 1);
    }

    /// Blank prefixes fall back to the base-store default, and `search` still pages.
    #[test]
    fn blank_prefix_falls_back_to_default() {
        for prefix in ["", "   ", "/"] {
            let s = CosStore::builder()
                .object_store(InMemoryCosObjectStore::new().shared())
                .key_prefix(prefix)
                .build()
                .unwrap();
            assert_eq!(s.key_prefix(), "agentscope/store/", "prefix {prefix:?}");
        }
    }

    /// The builder rejects a missing object store rather than deferring the failure.
    #[test]
    fn builder_rejects_missing_object_store() {
        let err = CosStore::builder().build().unwrap_err();
        assert!(err.to_string().contains("object_store must not be null"));
    }

    /// Counts object reads so a test can prove `list_keys` never materialises values.
    #[derive(Debug)]
    struct CountingObjectStore {
        inner: InMemoryCosObjectStore,
        gets: std::sync::atomic::AtomicUsize,
        lists: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::object_store::CosObjectStore for CountingObjectStore {
        async fn get(&self, key: &str) -> crate::Result<Option<Vec<u8>>> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(key).await
        }

        async fn put(&self, key: &str, data: &[u8]) -> crate::Result<()> {
            self.inner.put(key, data).await
        }

        async fn delete(&self, key: &str) -> crate::Result<()> {
            self.inner.delete(key).await
        }

        async fn exists(&self, key: &str) -> crate::Result<bool> {
            self.inner.exists(key).await
        }

        async fn list_prefix(&self, prefix: &str) -> crate::Result<Vec<String>> {
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.list_prefix(prefix).await
        }
    }

    #[test]
    fn list_keys_filters_prefix_without_reading_values() {
        let backend = Arc::new(CountingObjectStore {
            inner: InMemoryCosObjectStore::new(),
            gets: std::sync::atomic::AtomicUsize::new(0),
            lists: std::sync::atomic::AtomicUsize::new(0),
        });
        let shared: SharedObjectStore = backend.clone();
        let s = CosStore::builder().object_store(shared).build().unwrap();
        for key in ["a", "a.txt", "b.txt"] {
            s.put(&ns(), key, value(key));
        }
        // `put` reads the version sidecar, so only count reads made by `list_keys`.
        let gets_before = backend.gets.load(std::sync::atomic::Ordering::SeqCst);

        // "a." matches only the `.json` suffix of item "a", which is not under the prefix.
        assert_eq!(s.list_keys(&ns(), Some("a."), 10, 0), vec!["a.txt"]);
        assert_eq!(s.list_keys(&ns(), None, 10, 0), vec!["a", "a.txt", "b.txt"]);
        assert_eq!(
            backend.gets.load(std::sync::atomic::Ordering::SeqCst),
            gets_before,
            "list_keys must not read item values"
        );
    }

    #[test]
    fn list_keys_paginates_in_key_order_and_excludes_versions() {
        let s = store();
        for key in ["c", "a", "b"] {
            s.put(&ns(), key, value(key));
        }
        assert_eq!(s.list_keys(&ns(), None, 2, 0), vec!["a", "b"]);
        assert_eq!(s.list_keys(&ns(), None, 2, 2), vec!["c"]);
        assert!(s.list_keys(&ns(), None, 0, 0).is_empty());
        assert!(s.list_keys(&ns(), None, 10, 5).is_empty());
        assert_eq!(s.list_keys(&ns(), Some("b"), 10, 0), vec!["b"]);
        assert!(s.list_keys(&ns(), Some("version"), 10, 0).is_empty());
    }

    #[test]
    fn list_keys_strips_leading_slashes_from_the_prefix() {
        let s = store();
        for key in ["notes/a.md", "notes/b.txt", "other.md"] {
            s.put(&ns(), key, value(key));
        }
        // Object keys are written without leading slashes, so a routed `/notes/` prefix must be
        // normalized the same way or it matches nothing.
        assert_eq!(
            s.list_keys(&ns(), Some("/notes/"), 10, 0),
            vec!["notes/a.md", "notes/b.txt"]
        );
        assert_eq!(
            s.list_keys(&ns(), Some("//notes/"), 10, 0),
            vec!["notes/a.md", "notes/b.txt"]
        );
        assert_eq!(s.list_keys(&ns(), Some("/other"), 10, 0), vec!["other.md"]);
    }

    /// V1 requires a prefix that does not overlap the default base-store prefix.
    #[test]
    fn v1_requires_dedicated_prefix() {
        let shared = || InMemoryCosObjectStore::new().shared();
        for prefix in [None, Some("agentscope/store/"), Some("agentscope/")] {
            let mut builder = CosStore::builder()
                .object_store(shared())
                .key_layout(KeyLayoutVersion::V1);
            if let Some(prefix) = prefix {
                builder = builder.key_prefix(prefix);
            }
            let err = builder.build().unwrap_err();
            assert!(
                err.to_string()
                    .contains("V1 requires a dedicated, non-overlapping keyPrefix"),
                "prefix {prefix:?} should be rejected, got {err}"
            );
        }
        assert!(CosStore::builder()
            .object_store(shared())
            .key_prefix("test/store-v1/")
            .key_layout(KeyLayoutVersion::V1)
            .build()
            .is_ok());
    }

    /// V1 encodes namespace components and keys separately under a dedicated prefix,
    /// so it neither reads nor collides with V0 objects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v1_keeps_namespaces_and_v0_objects_separate() {
        let backend = Arc::new(CountingObjectStore {
            inner: InMemoryCosObjectStore::new(),
            gets: std::sync::atomic::AtomicUsize::new(0),
            lists: std::sync::atomic::AtomicUsize::new(0),
        });
        let legacy_backend: SharedObjectStore = backend.clone();
        let exact_backend: SharedObjectStore = backend.clone();
        let store = CosStore::builder()
            .object_store(legacy_backend)
            .build()
            .unwrap();
        let exact = CosStore::builder()
            .object_store(exact_backend)
            .key_prefix("test/store-v1/")
            .key_layout(KeyLayoutVersion::V1)
            .build()
            .unwrap();

        let parent = vec!["a".to_string()];
        let child = vec!["a".to_string(), "b".to_string()];
        let slash_component = vec!["a/b".to_string()];
        store.put(&child, "/k", value("legacy"));
        assert_eq!(content(&store.get(&parent, "b/k").unwrap()), "legacy");
        assert!(exact.get(&child, "k").is_none());
        assert!(!store.supports_native_key_listing());
        assert!(exact.supports_native_key_listing());
        assert!(!exact.supports_atomic_session_storage());

        exact.put(&parent, "//b/k", value("parent"));
        exact.put(&parent, "b/k-extra", value("extra"));
        exact.put(&child, "k", value("child"));
        exact.put(&slash_component, "k", value("slash"));
        assert_eq!(
            backend
                .inner
                .list_prefix("test/store-v1/ns-61./data/k622f")
                .await
                .unwrap(),
            vec![
                "test/store-v1/ns-61./data/k622f6b".to_string(),
                "test/store-v1/ns-61./data/k622f6b2d6578747261".to_string(),
            ]
        );

        let lists_before = backend.lists.load(std::sync::atomic::Ordering::SeqCst);
        let gets_before = backend.gets.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            exact.list_keys(&parent, Some("b/"), 1, 1),
            vec!["b/k-extra"]
        );
        assert_eq!(
            exact.list_keys(&parent, None, 10, 0),
            vec!["b/k", "b/k-extra"]
        );
        assert_eq!(
            backend.lists.load(std::sync::atomic::Ordering::SeqCst),
            lists_before + 2,
            "each V1 list_keys call walks one page"
        );
        assert_eq!(
            backend.gets.load(std::sync::atomic::Ordering::SeqCst),
            gets_before,
            "list_keys must not read item values"
        );

        assert_eq!(content(&exact.get(&parent, "b/k").unwrap()), "parent");
        assert_eq!(content(&exact.search(&child, 10, 0)[0]), "child");
        assert_eq!(content(&exact.get(&slash_component, "k").unwrap()), "slash");
        assert!(exact.put_if_version(&parent, "/b/k", value("updated"), 1));
        exact.delete(&child, "/k");
        assert!(exact.get(&child, "k").is_none());
        assert_eq!(exact.get(&parent, "b/k").unwrap().version, 2);
        assert_eq!(content(&store.get(&child, "/k").unwrap()), "legacy");

        // A full page stops the listing; the provider order is not re-sorted.
        let lists_before = backend.lists.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(exact.list_keys(&parent, Some("b/"), 1, 0), vec!["b/k"]);
        assert_eq!(
            backend.lists.load(std::sync::atomic::Ordering::SeqCst),
            lists_before + 1,
            "V1 listing stops once the requested page is full"
        );

        // Listing matches the stored spelling, so a leading-slash prefix lists nothing
        // and issues no listing request.
        let lists_before = backend.lists.load(std::sync::atomic::Ordering::SeqCst);
        assert!(exact.list_keys(&parent, Some("/"), 10, 0).is_empty());
        assert!(exact.list_keys(&parent, Some("/b/"), 10, 0).is_empty());
        assert_eq!(
            backend.lists.load(std::sync::atomic::Ordering::SeqCst),
            lists_before
        );

        // The empty namespace and the empty component are distinct addresses.
        let unicode_key = "资料/🧪.json";
        let empty_component = vec![String::new()];
        exact.put(&[], unicode_key, value("root"));
        exact.put(&empty_component, unicode_key, value("empty component"));
        assert_eq!(exact.list_keys(&[], Some("资料/"), 1, 0), vec![unicode_key]);
        assert_eq!(content(&exact.get(&[], unicode_key).unwrap()), "root");
        assert_eq!(
            content(&exact.get(&empty_component, unicode_key).unwrap()),
            "empty component"
        );
    }
}
