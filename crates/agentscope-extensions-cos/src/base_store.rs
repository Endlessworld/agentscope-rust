//! Tencent Cloud COS backed [`BaseStore`], mirroring
//! `io.agentscope.extensions.cos.CosBaseStore`.
//!
//! Object key layout:
//!
//! ```text
//! {prefix}{ns0}/{ns1}/.../{key}.json     — item data
//! {prefix}{ns0}/{ns1}/.../{key}.version  — version counter
//! ```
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
    namespace_prefix, normalize_prefix, strip_leading_slashes, DEFAULT_STORE_PREFIX, JSON_SUFFIX,
    VERSION_SUFFIX,
};
use crate::object_store::SharedObjectStore;
use crate::{CosError, Result};

/// Cos-backed `BaseStore` implementing the harness CAS/version contract.
#[derive(Clone)]
pub struct CosStore {
    object_store: SharedObjectStore,
    key_prefix: String,
    write_lock: Arc<AsyncMutex<()>>,
}

impl std::fmt::Debug for CosStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CosStore")
            .field("key_prefix", &self.key_prefix)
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
        format!(
            "{}{}{}",
            namespace_prefix(&self.key_prefix, namespace),
            strip_leading_slashes(key),
            JSON_SUFFIX
        )
    }

    fn version_key(&self, namespace: &[String], key: &str) -> String {
        format!(
            "{}{}{}",
            namespace_prefix(&self.key_prefix, namespace),
            strip_leading_slashes(key),
            VERSION_SUFFIX
        )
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

    pub fn build(self) -> Result<CosStore> {
        let object_store = self
            .object_store
            .ok_or_else(|| CosError::Config("object_store must not be null".to_string()))?;
        Ok(CosStore {
            object_store,
            key_prefix: normalize_prefix(self.key_prefix.as_deref(), DEFAULT_STORE_PREFIX),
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
            self.inner.list_prefix(prefix).await
        }
    }

    #[test]
    fn list_keys_filters_prefix_without_reading_values() {
        let backend = Arc::new(CountingObjectStore {
            inner: InMemoryCosObjectStore::new(),
            gets: std::sync::atomic::AtomicUsize::new(0),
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
}
