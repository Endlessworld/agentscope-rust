//! `JdbcStore` offline integration tests, mirroring the Java `JdbcStoreH2Test`.
//!
//! Backend: in-memory SQLite (`RusqliteExecutor::in_memory()`) with `SqliteDialect` — the Rust
//! analogue of Java's H2 + `H2Dialect` pairing. No external database or network is used.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentscope_extensions_jdbc::dialect::vendor::SqliteDialect;
use agentscope_extensions_jdbc::dialect::{
    AbstractJdbcDialect, BoundSql, DialectKind, SessionStateDialect, SkillDialect,
    SkillResourcesDialect, SnapshotDialect, StoreDialect, TableNameConfigurable, TableNames,
};
use agentscope_extensions_jdbc::{
    BaseStore, JdbcError, JdbcExecutor, JdbcResult, JdbcStore, RusqliteExecutor, StoreValue,
};

fn new_store() -> JdbcStore {
    let executor = Arc::new(RusqliteExecutor::in_memory().unwrap());
    let dialect: Arc<dyn AbstractJdbcDialect> = Arc::new(SqliteDialect::new());
    JdbcStore::with_schema(executor, dialect).unwrap()
}

fn value(pairs: &[(&str, serde_json::Value)]) -> StoreValue {
    let mut map = StoreValue::new();
    for (k, v) in pairs {
        map.insert((*k).to_string(), v.clone());
    }
    map
}

fn ns(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

// ---------------------------------------------------------------------------
//  Java: JdbcStoreH2Test
// ---------------------------------------------------------------------------

#[test]
fn put_and_get_round_trip() {
    // Java: JdbcStoreH2Test.putAndGetRoundTrip
    let store = new_store();
    let namespace = ns(&["agents", "my-agent"]);
    store.put(
        &namespace,
        "item1",
        value(&[
            ("key", serde_json::json!("value")),
            ("count", serde_json::json!(42)),
        ]),
    );

    let result = store.get(&namespace, "item1").expect("item must exist");
    assert_eq!(result.key, "item1");
    assert_eq!(result.value.get("key"), Some(&serde_json::json!("value")));
    assert_eq!(result.value.get("count"), Some(&serde_json::json!(42)));
    assert_eq!(result.version, 1);
}

#[test]
fn get_returns_null_for_missing_key() {
    // Java: JdbcStoreH2Test.getReturnsNullForMissingKey
    let store = new_store();
    assert!(store.get(&ns(&["ns"]), "nonexistent").is_none());
}

#[test]
fn put_updates_version_on_overwrite() {
    // Java: JdbcStoreH2Test.putUpdatesVersion
    let store = new_store();
    let namespace = ns(&["ns"]);
    store.put(&namespace, "k", value(&[("v", serde_json::json!(1))]));
    store.put(&namespace, "k", value(&[("v", serde_json::json!(2))]));

    let result = store.get(&namespace, "k").unwrap();
    assert_eq!(result.version, 2);
    assert_eq!(result.value.get("v"), Some(&serde_json::json!(2)));
}

#[test]
fn put_if_version_create_new() {
    // Java: JdbcStoreH2Test.putIfVersionCreateNew
    let store = new_store();
    assert!(store.put_if_version(&ns(&["ns"]), "k", value(&[("v", serde_json::json!(1))]), 0));
    assert_eq!(store.get(&ns(&["ns"]), "k").unwrap().version, 1);
}

#[test]
fn put_if_version_create_fails_on_existing() {
    // Java: JdbcStoreH2Test.putIfVersionCreateFailsOnExisting
    let store = new_store();
    assert!(store.put_if_version(&ns(&["ns"]), "k", value(&[("v", serde_json::json!(1))]), 0));
    assert!(!store.put_if_version(&ns(&["ns"]), "k", value(&[("v", serde_json::json!(2))]), 0));
}

#[test]
fn put_if_version_matching_succeeds() {
    // Java: JdbcStoreH2Test.putIfVersionMatchingSucceeds
    let store = new_store();
    let namespace = ns(&["ns"]);
    store.put(&namespace, "k", value(&[("v", serde_json::json!(1))]));
    let version = store.get(&namespace, "k").unwrap().version;

    assert!(store.put_if_version(
        &namespace,
        "k",
        value(&[("v", serde_json::json!(2))]),
        version
    ));
    assert_eq!(store.get(&namespace, "k").unwrap().version, 2);
}

#[test]
fn put_if_version_stale_fails() {
    // Java: JdbcStoreH2Test.putIfVersionStaleFails
    let store = new_store();
    let namespace = ns(&["ns"]);
    store.put(&namespace, "k", value(&[("v", serde_json::json!(1))]));
    store.put(&namespace, "k", value(&[("v", serde_json::json!(2))])); // version now 2

    assert!(!store.put_if_version(&namespace, "k", value(&[("v", serde_json::json!(3))]), 1));
}

#[test]
fn delete_removes_item() {
    // Java: JdbcStoreH2Test.deleteRemovesItem
    let store = new_store();
    let namespace = ns(&["ns"]);
    store.put(&namespace, "k", value(&[("v", serde_json::json!(1))]));
    store.delete(&namespace, "k");
    assert!(store.get(&namespace, "k").is_none());
}

#[test]
fn search_returns_items_in_the_exact_namespace_only() {
    // Java: JdbcStoreH2Test.searchReturnsItemsWithPagination — a child namespace is a
    // different container.
    let store = new_store();
    let parent = ns(&["parent"]);
    store.put(&parent, "b", value(&[("v", serde_json::json!(2))]));
    store.put(&parent, "a", value(&[("v", serde_json::json!(1))]));
    store.put(&parent, "c", value(&[("v", serde_json::json!(3))]));
    store.put(
        &ns(&["parent", "child"]),
        "d",
        value(&[("v", serde_json::json!(4))]),
    );

    let results = store.search(&parent, 10, 0);
    assert_eq!(
        results.len(),
        3,
        "a child namespace is a different container"
    );
    assert_eq!(results[0].key, "a", "should be ordered by key");
}

#[test]
fn search_matches_like_metacharacters_in_the_namespace_literally() {
    let store = new_store();
    let namespace = ns(&["shared%_"]);
    store.put(&namespace, "wanted", value(&[]));
    store.put(&ns(&["sharedother"]), "other", value(&[]));

    let results = store.search(&namespace, 10, 0);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].key, "wanted");
}

#[test]
fn search_respects_limit_and_offset() {
    // Java: JdbcStoreH2Test.searchRespectsLimitOffset
    let store = new_store();
    let namespace = ns(&["ns"]);
    for i in 0..5 {
        store.put(
            &namespace,
            &format!("key{i}"),
            value(&[("v", serde_json::json!(i))]),
        );
    }

    let page = store.search(&namespace, 2, 1);
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].key, "key1");
    assert_eq!(page[1].key, "key2");
}

// ---------------------------------------------------------------------------
//  Extra coverage for the CAS three-branch contract and namespace encoding
// ---------------------------------------------------------------------------

#[test]
fn put_if_version_requires_exact_row_count_for_update() {
    // Java: JdbcStore.putIfVersion(update) returns `executeUpdate() == 1`.
    // A single logical key can only match one row, so a correct CAS always reports 1.
    let store = new_store();
    let namespace = ns(&["ns"]);
    store.put(&namespace, "k", value(&[("v", serde_json::json!(1))]));
    assert!(store.put_if_version(&namespace, "k", value(&[("v", serde_json::json!(2))]), 1));
    // The next CAS against version 1 must now fail (row is at version 2).
    assert!(!store.put_if_version(&namespace, "k", value(&[("v", serde_json::json!(3))]), 1));
    assert_eq!(
        store.get(&namespace, "k").unwrap().value.get("v"),
        Some(&serde_json::json!(2))
    );
}

#[test]
fn namespaces_are_isolated_by_unit_separator() {
    // Java: JdbcStore.namespacePath joins with the 0x1F unit separator and appends it to the
    // last segment, so prefix searches do not leak across similarly-named sibling namespaces.
    let store = new_store();
    store.put(
        &ns(&["parent"]),
        "own",
        value(&[("v", serde_json::json!(1))]),
    );
    store.put(
        &ns(&["parent-long"]),
        "other",
        value(&[("v", serde_json::json!(2))]),
    );

    let results = store.search(&ns(&["parent"]), 10, 0);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].key, "own");
}

#[test]
fn blank_key_is_rejected() {
    // Java: JdbcStore.validateKey rejects null/empty keys.
    let store = new_store();
    assert!(store.get(&ns(&["ns"]), "").is_none());
    assert!(!store.put_if_version(&ns(&["ns"]), "", value(&[("v", serde_json::json!(1))]), 0));
}

#[test]
fn search_with_zero_limit_returns_empty() {
    // Java: JdbcStore.search returns List.of() when limit <= 0.
    let store = new_store();
    store.put(&ns(&["ns"]), "k", value(&[("v", serde_json::json!(1))]));
    assert!(store.search(&ns(&["ns"]), 0, 0).is_empty());
}

// ---------------------------------------------------------------------------
//  Native key listing and ordered batch reads (Java 9f5898b5c)
// ---------------------------------------------------------------------------

#[test]
fn supports_native_key_listing() {
    assert!(new_store().supports_native_key_listing());
}

#[test]
fn list_keys_pages_by_prefix_within_the_exact_namespace() {
    // Java: JdbcStoreH2Test.listKeysPagesByPrefix
    let store = new_store();
    let shared = ns(&["shared"]);
    for i in 0..5 {
        store.put(
            &shared,
            &format!("/memory/m{i}.md"),
            value(&[("v", serde_json::json!(i))]),
        );
        store.put(
            &shared,
            &format!("/agents/a{i}/log"),
            value(&[("v", serde_json::json!(i))]),
        );
    }
    // Neither a sibling nor a child namespace leaks into the listing.
    store.put(&ns(&["other"]), "/memory/m0.md", value(&[]));
    store.put(&ns(&["shared", "child"]), "/memory/m9.md", value(&[]));

    assert_eq!(
        store.list_keys(&shared, Some("/memory/"), 4, 0),
        vec![
            "/memory/m0.md",
            "/memory/m1.md",
            "/memory/m2.md",
            "/memory/m3.md",
        ]
    );
    assert_eq!(
        store.list_keys(&shared, Some("/memory/"), 4, 4),
        vec!["/memory/m4.md"]
    );
    assert!(store.list_keys(&shared, Some("/nope/"), 10, 0).is_empty());
    assert!(store.list_keys(&shared, Some("/memory/"), 0, 0).is_empty());
    // A `None` prefix lists the whole namespace in key order.
    let all = store.list_keys(&shared, None, 100, 0);
    assert_eq!(all.len(), 10);
    let mut sorted = all.clone();
    sorted.sort();
    assert_eq!(all, sorted);
}

#[test]
fn list_keys_treats_like_wildcards_in_the_prefix_literally() {
    // Java: JdbcStoreH2Test.listKeysEscapesWildcards
    let store = new_store();
    let shared = ns(&["shared"]);
    store.put(&shared, "/a%b.md", value(&[]));
    store.put(&shared, "/a_b.md", value(&[]));
    store.put(&shared, "/axb.md", value(&[]));

    assert_eq!(
        store.list_keys(&shared, Some("/a%"), 10, 0),
        vec!["/a%b.md"]
    );
    assert_eq!(
        store.list_keys(&shared, Some("/a_"), 10, 0),
        vec!["/a_b.md"]
    );
}

#[test]
fn get_many_keeps_request_order_duplicates_and_skips_missing_keys() {
    // Java: JdbcStoreH2Test.getManyReturnsRequestedOrder
    let store = new_store();
    let shared = ns(&["shared"]);
    store.put(&shared, "b", value(&[("v", serde_json::json!(1))]));
    store.put(&shared, "a", value(&[("v", serde_json::json!(2))]));

    let requested = vec![
        "a".to_string(),
        "missing".to_string(),
        "b".to_string(),
        "a".to_string(),
    ];
    let items = store.get_many(&shared, &requested);
    let keys: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
    assert_eq!(keys, vec!["a", "b", "a"]);
    assert_eq!(items[0].value.get("v"), Some(&serde_json::json!(2)));
    assert_eq!(items[1].value.get("v"), Some(&serde_json::json!(1)));
    assert_eq!(items[2].value.get("v"), Some(&serde_json::json!(2)));

    // Blank keys are skipped like `get`, and an empty request reads nothing.
    let with_blank = vec!["a".to_string(), "   ".to_string()];
    assert_eq!(store.get_many(&shared, &with_blank).len(), 1);
    assert!(store.get_many(&shared, &[]).is_empty());
}

#[test]
fn get_many_stays_inside_the_exact_namespace() {
    let store = new_store();
    store.put(
        &ns(&["a"]),
        "x",
        value(&[("v", serde_json::json!("parent"))]),
    );
    store.put(
        &ns(&["a", "child"]),
        "x",
        value(&[("v", serde_json::json!("child"))]),
    );

    let items = store.get_many(&ns(&["a"]), &["x".to_string()]);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value.get("v"), Some(&serde_json::json!("parent")));
}

#[test]
fn get_many_reads_more_keys_than_one_statement_binds() {
    // Java: JdbcStoreH2Test.getManyReadsBeyondOneStatement
    let store = new_store();
    let shared = ns(&["shared"]);
    let mut keys = Vec::new();
    for i in 0..600 {
        let key = format!("k{i:04}");
        keys.push(key.clone());
        store.put(&shared, &key, value(&[("v", serde_json::json!(i))]));
    }

    let items = store.get_many(&shared, &keys);
    assert_eq!(items.len(), keys.len());
    let returned: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
    assert_eq!(
        returned,
        keys.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(items[499].value.get("v"), Some(&serde_json::json!(499)));
    assert_eq!(
        items[500].value.get("v"),
        Some(&serde_json::json!(500)),
        "first key of the second statement"
    );
}

/// Delegating dialect that overrides only the batch point-read probe, so the store's
/// fallback path can be exercised against real SQLite.
struct ProbeDialect {
    inner: SqliteDialect,
    probe_calls: AtomicUsize,
    probe: fn(usize) -> JdbcResult<bool>,
}

impl TableNameConfigurable for ProbeDialect {
    fn table_names(&self) -> &TableNames {
        self.inner.table_names()
    }
}

impl StoreDialect for ProbeDialect {
    fn store_create_table_ddls(&self) -> Vec<String> {
        self.inner.store_create_table_ddls()
    }

    fn store_upsert(
        &self,
        namespace_path: &str,
        key: &str,
        json: &str,
        timestamp: i64,
    ) -> BoundSql {
        self.inner
            .store_upsert(namespace_path, key, json, timestamp)
    }

    fn store_requires_point_reads_for_batch(
        &self,
        _executor: &dyn JdbcExecutor,
    ) -> JdbcResult<bool> {
        (self.probe)(self.probe_calls.fetch_add(1, Ordering::SeqCst))
    }
}

impl SessionStateDialect for ProbeDialect {
    fn session_state_create_table_ddls(&self) -> Vec<String> {
        self.inner.session_state_create_table_ddls()
    }

    fn session_state_upsert(&self, slot_id: &str, key: &str, index: i32, json: &str) -> BoundSql {
        self.inner.session_state_upsert(slot_id, key, index, json)
    }
}

impl SnapshotDialect for ProbeDialect {
    fn snapshot_create_table_ddls(&self) -> Vec<String> {
        self.inner.snapshot_create_table_ddls()
    }

    fn snapshot_upsert(&self, snapshot_id: &str, data: &[u8]) -> BoundSql {
        self.inner.snapshot_upsert(snapshot_id, data)
    }
}

impl SkillDialect for ProbeDialect {
    fn skill_create_table_ddls(&self) -> Vec<String> {
        self.inner.skill_create_table_ddls()
    }
}

impl SkillResourcesDialect for ProbeDialect {
    fn skill_resources_create_table_ddls(&self) -> Vec<String> {
        self.inner.skill_resources_create_table_ddls()
    }
}

impl AbstractJdbcDialect for ProbeDialect {
    fn kind(&self) -> DialectKind {
        DialectKind::Sqlite
    }

    fn table_columns_query(&self, table_name: &str) -> BoundSql {
        self.inner.table_columns_query(table_name)
    }
}

fn store_with_probe(probe: fn(usize) -> JdbcResult<bool>) -> (JdbcStore, Arc<ProbeDialect>) {
    let dialect = Arc::new(ProbeDialect {
        inner: SqliteDialect::new(),
        probe_calls: AtomicUsize::new(0),
        probe,
    });
    let shared: Arc<dyn AbstractJdbcDialect> = dialect.clone();
    let executor = Arc::new(RusqliteExecutor::in_memory().unwrap());
    (JdbcStore::with_schema(executor, shared).unwrap(), dialect)
}

#[test]
fn get_many_falls_back_to_point_reads_when_the_key_type_requires_it() {
    let (store, dialect) = store_with_probe(|_| Ok(true));
    let shared = ns(&["shared"]);
    store.put(&shared, "b", value(&[("v", serde_json::json!(1))]));
    store.put(&shared, "a", value(&[("v", serde_json::json!(2))]));

    let requested = vec![
        "a".to_string(),
        "missing".to_string(),
        "b".to_string(),
        "a".to_string(),
    ];
    let items = store.get_many(&shared, &requested);
    let keys: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
    assert_eq!(keys, vec!["a", "b", "a"]);
    assert_eq!(items[0].value.get("v"), Some(&serde_json::json!(2)));

    // A successful probe is cached: the next call does not probe again.
    assert_eq!(store.get_many(&shared, &requested).len(), 3);
    assert_eq!(dialect.probe_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn get_many_does_not_cache_a_failed_probe() {
    fn fail_once(call: usize) -> JdbcResult<bool> {
        if call == 0 {
            Err(JdbcError::database("probe unavailable"))
        } else {
            Ok(false)
        }
    }
    let (store, dialect) = store_with_probe(fail_once);
    let shared = ns(&["shared"]);
    store.put(&shared, "k", value(&[("v", serde_json::json!(7))]));
    let requested = vec!["k".to_string(), "k".to_string()];

    // A failed probe falls back to point reads for this call and is not cached.
    assert_eq!(store.get_many(&shared, &requested).len(), 2);
    assert_eq!(dialect.probe_calls.load(Ordering::SeqCst), 1);

    // The next call probes again; its successful answer is cached.
    assert_eq!(store.get_many(&shared, &requested).len(), 2);
    assert_eq!(dialect.probe_calls.load(Ordering::SeqCst), 2);
    assert_eq!(store.get_many(&shared, &requested).len(), 2);
    assert_eq!(dialect.probe_calls.load(Ordering::SeqCst), 2);
}
