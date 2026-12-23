//! Namespace-oriented key-value store backed by JDBC/MySQL, mirroring
//! `io.agentscope.extensions.mysql.store`.
//!
//! The store is deliberately decoupled from any concrete driver: all SQL is issued
//! through the [`SqlBackend`] trait, which transport adapters implement. This keeps
//! `MysqlStore` testable without a live database (an in-memory backend is provided for
//! tests) while preserving the exact CAS / version semantics required by
//! [`agentscope_harness::filesystem::remote::store::BaseStore`].

mod dialect;

pub use dialect::{
    like_prefix_pattern, list_keys_prefix_parameter, namespace_path, validate_key,
    BatchSelectQuery, H2StoreDialect, ListKeysQuery, MysqlStoreDialect, PostgresStoreDialect,
    SqlParam, SqliteStoreDialect, StoreDialect, NS_SEPARATOR,
};

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use agentscope_harness::filesystem::remote::store::{
    key_batches, BaseStore, StoreItem, StoreValue,
};

use crate::error::{MysqlError, MysqlResult};
use crate::identifier::validate_identifier;

/// Low-level SQL execution surface used by [`MysqlStore`].
///
/// Implementations may target MySQL, PostgreSQL, SQLite or H2. Only the primitives the
/// store needs are exposed; statements are pre-rendered by the [`StoreDialect`], so the
/// backend only has to bind parameters and report affected-row counts.
///
/// # CAS contract
/// * [`SqlBackend::insert_create`] must fail with a [`MysqlError`] whose
///   [`MysqlError::is_duplicate_key`] returns `true` when the row already exists.
/// * [`SqlBackend::cas_update`] must return the number of rows affected (`1` on success).
pub trait SqlBackend: Send + Sync {
    /// Executes a DDL statement (schema bootstrap).
    fn execute_ddl(&self, sql: &str) -> MysqlResult<()>;

    /// Unconditional upsert; increments `version` on existing rows (last-write-wins).
    fn upsert(
        &self,
        sql: &str,
        ns_path: &str,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> MysqlResult<()>;

    /// Create-only insert with `version = 1`.
    fn insert_create(
        &self,
        sql: &str,
        ns_path: &str,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> MysqlResult<()>;

    /// Conditional update guarded by `version = expected`; returns rows affected.
    fn cas_update(
        &self,
        sql: &str,
        value_json: &str,
        now_ms: i64,
        ns_path: &str,
        key: &str,
        expected_version: i64,
    ) -> MysqlResult<u64>;

    /// Fetches `(value_json, version)` for a single item.
    fn select(&self, sql: &str, ns_path: &str, key: &str) -> MysqlResult<Option<(String, i64)>>;

    /// Exact-namespace search returning `(item_key, value_json, version)` ordered by key.
    fn search(
        &self,
        sql: &str,
        namespace_path: &str,
        limit: usize,
        offset: usize,
    ) -> MysqlResult<Vec<(String, String, i64)>>;

    /// Runs a keys-only page query, returning the raw key cells in backend order.
    ///
    /// `params` are the query's address parameters; `limit` and `offset` are bound after them.
    fn list_keys(
        &self,
        sql: &str,
        params: &[SqlParam],
        limit: usize,
        offset: usize,
    ) -> MysqlResult<Vec<Vec<u8>>>;

    /// Runs a batch read, returning raw `(item_key, value_json, version)` cells.
    fn batch_rows(
        &self,
        sql: &str,
        params: &[SqlParam],
    ) -> MysqlResult<Vec<(Vec<u8>, Vec<u8>, i64)>>;

    /// Deletes a single item.
    fn delete(&self, sql: &str, ns_path: &str, key: &str) -> MysqlResult<()>;

    /// Reports the current wall-clock time in epoch milliseconds.
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// Default table name, mirroring `JdbcStore.DEFAULT_TABLE_NAME`.
pub const DEFAULT_STORE_TABLE: &str = "agentscope_store";

/// JDBC/MySQL-backed [`BaseStore`], mirroring `JdbcStore`.
///
/// Items are organized by hierarchical namespaces and identified by a key. Every
/// successful write increments the item's `version`, enabling optimistic concurrency
/// control via [`BaseStore::put_if_version`].
pub struct MysqlStore {
    backend: Arc<dyn SqlBackend>,
    dialect: Arc<dyn StoreDialect>,
    table_name: String,
    /// Cached result of the dialect's batch point-read probe (lazy).
    point_reads_for_batch: OnceLock<bool>,
}

impl std::fmt::Debug for MysqlStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlStore")
            .field("dialect", &self.dialect.name())
            .field("table_name", &self.table_name)
            .finish()
    }
}

impl MysqlStore {
    /// Creates a builder over the given SQL backend.
    pub fn builder(backend: Arc<dyn SqlBackend>) -> MysqlStoreBuilder {
        MysqlStoreBuilder {
            backend,
            dialect: Arc::new(MysqlStoreDialect),
            table_name: DEFAULT_STORE_TABLE.to_string(),
            initialize_schema: false,
        }
    }

    /// Constructs a MySQL store with the default dialect and table name.
    pub fn new(backend: Arc<dyn SqlBackend>) -> Self {
        MysqlStore::builder(backend).build()
    }

    /// The table this store reads and writes.
    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    fn select_sql(&self) -> String {
        self.dialect
            .render(self.dialect.select_sql(), &self.table_name)
    }

    fn upsert_sql(&self) -> String {
        self.dialect
            .render(self.dialect.upsert_sql(), &self.table_name)
    }

    fn insert_sql(&self) -> String {
        self.dialect
            .render(self.dialect.insert_sql(), &self.table_name)
    }

    fn cas_update_sql(&self) -> String {
        self.dialect
            .render(self.dialect.cas_update_sql(), &self.table_name)
    }

    fn search_exact_sql(&self) -> String {
        self.dialect
            .render(self.dialect.search_exact_sql(), &self.table_name)
    }

    /// Lazily probes whether the dialect's batch read would lose point-read key semantics.
    fn point_reads_for_batch(&self) -> bool {
        *self.point_reads_for_batch.get_or_init(|| {
            self.dialect
                .requires_point_reads_for_batch(&self.table_name)
        })
    }

    /// Reads one batch of keys and returns the found items in request order, keeping
    /// duplicates and skipping keys absent from the batch result.
    fn read_batch(&self, ns_path: &str, keys: &[String]) -> Vec<StoreItem> {
        let query = self.dialect.batch_select(ns_path, keys);
        let sql = self.dialect.render(&query.sql, &self.table_name);
        let rows = match self.backend.batch_rows(&sql, &query.params) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    table = %self.table_name,
                    key_count = keys.len(),
                    "MysqlStore batch read failed; returning no items"
                );
                return Vec::new();
            }
        };
        let mut found: HashMap<String, StoreItem> = HashMap::with_capacity(rows.len());
        for (raw_key, raw_json, version) in rows {
            let key = self.dialect.listed_key(&raw_key);
            let json = self.dialect.batch_result_json(&raw_json);
            match MysqlStore::deserialize(&json) {
                Ok(value) => {
                    found.insert(
                        key.clone(),
                        StoreItem::new(key, value, version.max(0) as u64),
                    );
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    key = %key,
                    table = %self.table_name,
                    "MysqlStore could not decode a stored value during batch read"
                ),
            }
        }
        keys.iter()
            .filter_map(|key| found.get(key).cloned())
            .collect()
    }

    fn delete_sql(&self) -> String {
        self.dialect
            .render(self.dialect.delete_sql(), &self.table_name)
    }

    fn serialize(value: &StoreValue) -> MysqlResult<String> {
        Ok(serde_json::to_string(value)?)
    }

    fn deserialize(json: &str) -> MysqlResult<StoreValue> {
        if json.is_empty() {
            return Ok(StoreValue::new());
        }
        Ok(serde_json::from_str(json)?)
    }
}

impl BaseStore for MysqlStore {
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
        let ns_path = namespace_path(namespace).ok()?;
        let row = self
            .backend
            .select(&self.select_sql(), &ns_path, key)
            .ok()?;
        let (json, version) = row?;
        let value = MysqlStore::deserialize(&json).ok()?;
        Some(StoreItem::new(key, value, version.max(0) as u64))
    }

    fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
        let _ = self.try_put(namespace, key, value);
    }

    fn put_if_version(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> bool {
        self.try_put_if_version(namespace, key, value, expected_version)
            .unwrap_or(false)
    }

    /// Conditional row update / insert-if-absent: atomic in the database (Java
    /// `supportsAtomicSessionStorage`).
    fn supports_atomic_session_storage(&self) -> bool {
        true
    }

    fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem> {
        if limit == 0 {
            return Vec::new();
        }
        let ns_path = match namespace_path(namespace) {
            Ok(path) => path,
            Err(_) => return Vec::new(),
        };
        let rows = match self
            .backend
            .search(&self.search_exact_sql(), &ns_path, limit, offset)
        {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.into_iter()
            .filter_map(|(key, json, version)| {
                MysqlStore::deserialize(&json)
                    .ok()
                    .map(|value| StoreItem::new(key, value, version.max(0) as u64))
            })
            .collect()
    }

    /// Keys-only listing runs a native dialect query on the exact namespace and literal
    /// key prefix instead of materializing values.
    fn supports_native_key_listing(&self) -> bool {
        true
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
        let ns_path = match namespace_path(namespace) {
            Ok(path) => path,
            Err(_) => return Vec::new(),
        };
        let query = self.dialect.list_keys_query(&ns_path, prefix.unwrap_or(""));
        let sql = self.dialect.render(&query.sql, &self.table_name);
        match self.backend.list_keys(&sql, &query.params, limit, offset) {
            Ok(rows) => rows
                .iter()
                .map(|raw| self.dialect.listed_key(raw))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Reads the requested keys in batches, keeping request order and duplicates and
    /// skipping missing keys. Rows are matched back by the delivered key spelling, so a
    /// case-insensitive legacy column cannot resolve a differently-cased alias the way a
    /// point read can.
    fn get_many(&self, namespace: &[String], keys: &[String]) -> Vec<StoreItem> {
        if keys.is_empty() {
            return Vec::new();
        }
        // Same key validation as `get`: an invalid key never names a stored row.
        let keys: Vec<String> = keys
            .iter()
            .filter(|key| validate_key(key.as_str()).is_ok())
            .cloned()
            .collect();
        if keys.is_empty() {
            return Vec::new();
        }
        if self.point_reads_for_batch() {
            return keys
                .iter()
                .filter_map(|key| self.get(namespace, key))
                .collect();
        }
        let ns_path = match namespace_path(namespace) {
            Ok(path) => path,
            Err(_) => return Vec::new(),
        };
        let mut result = Vec::with_capacity(keys.len());
        for batch in key_batches(&keys) {
            result.extend(self.read_batch(&ns_path, batch));
        }
        result
    }

    fn delete(&self, namespace: &[String], key: &str) {
        if let Ok(ns_path) = namespace_path(namespace) {
            let _ = self.backend.delete(&self.delete_sql(), &ns_path, key);
        }
    }
}

impl MysqlStore {
    /// Result-returning `put`; mirrors `JdbcStore.put`.
    pub fn try_put(&self, namespace: &[String], key: &str, value: StoreValue) -> MysqlResult<()> {
        validate_key(key)?;
        let ns_path = namespace_path(namespace)?;
        let json = MysqlStore::serialize(&value)?;
        let now = self.backend.now_ms();
        self.backend
            .upsert(&self.upsert_sql(), &ns_path, key, &json, now)
    }

    /// Result-returning CAS; mirrors `JdbcStore.putIfVersion`.
    ///
    /// `expected_version == 0` performs a create-if-absent insert and treats a
    /// primary-key conflict as a failed CAS. Otherwise a conditional `UPDATE ... WHERE
    /// version = ?` is executed and a single affected row indicates success.
    pub fn try_put_if_version(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> MysqlResult<bool> {
        validate_key(key)?;
        let ns_path = namespace_path(namespace)?;
        let json = MysqlStore::serialize(&value)?;
        let now = self.backend.now_ms();

        if expected_version == 0 {
            return match self
                .backend
                .insert_create(&self.insert_sql(), &ns_path, key, &json, now)
            {
                Ok(()) => Ok(true),
                Err(e) if e.is_duplicate_key() => {
                    tracing::debug!(
                        table = %self.table_name,
                        key,
                        expected_version,
                        "create-if-absent found the row already present; CAS failed"
                    );
                    Ok(false)
                }
                Err(e) => Err(e),
            };
        }

        let affected = self.backend.cas_update(
            &self.cas_update_sql(),
            &json,
            now,
            &ns_path,
            key,
            expected_version as i64,
        )?;
        if affected == 0 {
            tracing::debug!(
                table = %self.table_name,
                key,
                expected_version,
                "version-guarded update matched no row; CAS failed"
            );
        }
        Ok(affected == 1)
    }

    /// Reloads the given namespace item, unmarshalling into a concrete type.
    pub fn get_typed<T: serde::de::DeserializeOwned>(
        &self,
        namespace: &[String],
        key: &str,
    ) -> Option<T> {
        let item = self.get(namespace, key)?;
        serde_json::from_value(serde_json::Value::Object(item.value)).ok()
    }
}

/// Builder for [`MysqlStore`], mirroring `JdbcStore.Builder`.
pub struct MysqlStoreBuilder {
    backend: Arc<dyn SqlBackend>,
    dialect: Arc<dyn StoreDialect>,
    table_name: String,
    initialize_schema: bool,
}

impl MysqlStoreBuilder {
    /// Overrides the SQL dialect (default: [`MysqlStoreDialect`]).
    pub fn dialect(mut self, dialect: Arc<dyn StoreDialect>) -> Self {
        self.dialect = dialect;
        self
    }

    /// Overrides the table name (default: [`DEFAULT_STORE_TABLE`]).
    ///
    /// The name is spliced into DDL/DML verbatim (MySQL cannot bind identifiers), so it must
    /// match `[A-Za-z_][A-Za-z0-9_]*` and fit within 64 characters. Anything else —
    /// quotes, backticks, `;`, `--`, dots, whitespace — is rejected here rather than
    /// concatenated into SQL. Mirrors Java `JdbcStore.Builder#tableName`.
    pub fn table_name(mut self, table: impl Into<String>) -> MysqlResult<Self> {
        let table: String = table.into();
        self.table_name = validate_identifier(&table, "Table name")?;
        Ok(self)
    }

    /// When `true`, runs the dialect's `CREATE TABLE IF NOT EXISTS` on construction.
    pub fn initialize_schema(mut self, initialize: bool) -> Self {
        self.initialize_schema = initialize;
        self
    }

    /// Builds the store, ignoring schema-bootstrap errors (best-effort).
    pub fn build(self) -> MysqlStore {
        let initialize = self.initialize_schema;
        let backend = self.backend;
        let dialect = self.dialect;
        let table_name = self.table_name;
        if initialize {
            let ddl = dialect.render(dialect.create_table_sql(), &table_name);
            let _ = backend.execute_ddl(&ddl);
        }
        tracing::debug!(
            dialect = dialect.name(),
            table = %table_name,
            "prepared MySQL store statements"
        );
        MysqlStore {
            backend,
            dialect,
            table_name,
            point_reads_for_batch: OnceLock::new(),
        }
    }

    /// Builds the store, surfacing schema-bootstrap failures.
    pub fn try_build(self) -> MysqlResult<MysqlStore> {
        let initialize = self.initialize_schema;
        let backend = self.backend;
        let dialect = self.dialect;
        let table_name = self.table_name;
        if initialize {
            let ddl = dialect.render(dialect.create_table_sql(), &table_name);
            backend.execute_ddl(&ddl)?;
        }
        tracing::debug!(
            dialect = dialect.name(),
            table = %table_name,
            "prepared MySQL store statements"
        );
        Ok(MysqlStore {
            backend,
            dialect,
            table_name,
            point_reads_for_batch: OnceLock::new(),
        })
    }
}

/// Ensures `value` is a JSON object, matching `StoreValue`.
pub fn value_from_json(value: serde_json::Value) -> MysqlResult<StoreValue> {
    match value {
        serde_json::Value::Object(map) => Ok(map),
        other => Err(MysqlError::InvalidArgument(format!(
            "store value must be a JSON object, got: {other}"
        ))),
    }
}

#[cfg(test)]
pub mod testing;

#[cfg(test)]
mod tests {
    use super::testing::InMemorySqlBackend;
    use super::*;
    use serde_json::json;

    fn store() -> MysqlStore {
        MysqlStore::builder(Arc::new(InMemorySqlBackend::default()))
            .initialize_schema(true)
            .build()
    }

    fn ns(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn obj() -> StoreValue {
        let mut m = StoreValue::new();
        m.insert("a".into(), json!(1));
        m
    }

    #[test]
    fn put_then_get_increments_version() {
        let s = store();
        let n = ns(&["filesystem"]);
        s.put(&n, "k", obj());
        assert_eq!(s.get(&n, "k").expect("present").version, 1);
        s.put(&n, "k", obj());
        assert_eq!(s.get(&n, "k").expect("present").version, 2);
    }

    #[test]
    fn put_if_version_zero_creates_once() {
        let s = store();
        let n = ns(&["filesystem"]);
        assert!(s.put_if_version(&n, "k", obj(), 0));
        assert!(!s.put_if_version(&n, "k", obj(), 0));
    }

    #[test]
    fn put_if_version_matches_only_current() {
        let s = store();
        let n = ns(&["filesystem"]);
        s.put(&n, "k", obj());
        assert!(!s.put_if_version(&n, "k", obj(), 99));
        assert!(s.put_if_version(&n, "k", obj(), 1));
        assert_eq!(s.get(&n, "k").expect("present").version, 2);
    }

    #[test]
    fn search_is_exact_to_the_namespace() {
        let s = store();
        s.put(&ns(&["a"]), "k1", obj());
        s.put(&ns(&["a", "b"]), "k2", obj());
        s.put(&ns(&["c"]), "k3", obj());
        let keys: Vec<_> = s
            .search(&ns(&["a"]), 10, 0)
            .iter()
            .map(|i| i.key.clone())
            .collect();
        assert_eq!(keys, vec!["k1".to_string()]);
    }

    #[test]
    fn search_pagination() {
        let s = store();
        let n = ns(&["a"]);
        for i in 0..5 {
            s.put(&n, &format!("k{i}"), obj());
        }
        let page = s.search(&n, 2, 2);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].key, "k2");
    }

    #[test]
    fn list_keys_filters_by_literal_prefix_and_paginates() {
        let s = store();
        let n = ns(&["ws"]);
        for key in [
            "/notes/b",
            "/notes/a",
            "/notes/a_b",
            "/notes/axb",
            "/other/c",
        ] {
            s.put(&n, key, obj());
        }
        s.put(&ns(&["ws", "child"]), "/notes/z", obj());

        assert!(s.supports_native_key_listing());
        assert_eq!(
            s.list_keys(&n, Some("/notes/"), 10, 0),
            vec!["/notes/a", "/notes/a_b", "/notes/axb", "/notes/b"]
        );
        // `_` in a prefix is literal, not a LIKE wildcard.
        assert_eq!(
            s.list_keys(&n, Some("/notes/a_"), 10, 0),
            vec!["/notes/a_b"]
        );
        assert_eq!(
            s.list_keys(&n, None, 10, 0),
            vec![
                "/notes/a",
                "/notes/a_b",
                "/notes/axb",
                "/notes/b",
                "/other/c"
            ]
        );
        assert_eq!(
            s.list_keys(&n, Some(""), 10, 0),
            s.list_keys(&n, None, 10, 0)
        );
        assert_eq!(
            s.list_keys(&n, Some("/notes/"), 2, 1),
            vec!["/notes/a_b", "/notes/axb"]
        );
        assert!(s.list_keys(&n, Some("/notes/"), 0, 0).is_empty());
        assert!(s.list_keys(&n, Some("/notes/"), 10, 10).is_empty());
        // Child namespaces are different containers.
        assert_eq!(
            s.list_keys(&ns(&["ws", "child"]), None, 10, 0),
            vec!["/notes/z"]
        );
        let invalid = vec![format!("bad{}seg", NS_SEPARATOR)];
        assert!(s.list_keys(&invalid, None, 10, 0).is_empty());
    }

    #[test]
    fn get_many_keeps_request_order_duplicates_and_skips_missing() {
        let s = store();
        let n = ns(&["ws"]);
        s.put(&n, "b", obj());
        s.put(&n, "a", obj());
        s.put(&ns(&["ws", "child"]), "missing", obj());

        let keys = ns(&["b", "missing", "a", "b", ""]);
        let items = s.get_many(&n, &keys);
        let found: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(found, vec!["b", "a", "b"]);
        assert!(s.get_many(&n, &[]).is_empty());
        assert!(s.get_many(&n, &ns(&[""])).is_empty());
    }

    #[test]
    fn get_many_splits_large_requests_across_statement_batches() {
        let backend = Arc::new(InMemorySqlBackend::default());
        let s = MysqlStore::builder(backend.clone())
            .initialize_schema(true)
            .build();
        let n = ns(&["ws"]);
        for key in ["a", "b", "c"] {
            s.put(&n, key, obj());
        }
        let requested: Vec<String> = (0..501)
            .map(|i| match i % 4 {
                0 => "missing",
                1 => "c",
                2 => "a",
                _ => "b",
            })
            .map(String::from)
            .collect();

        let items = s.get_many(&n, &requested);
        let keys: Vec<String> = items.into_iter().map(|item| item.key).collect();
        let expected: Vec<String> = requested
            .iter()
            .filter(|key| key.as_str() != "missing")
            .cloned()
            .collect();
        assert_eq!(keys, expected);
        assert_eq!(backend.batch_rows_calls(), 2);
    }

    #[derive(Debug)]
    struct PointReadDialect;

    impl StoreDialect for PointReadDialect {
        fn name(&self) -> &str {
            "point-reads"
        }

        fn create_table_sql(&self) -> &'static str {
            MysqlStoreDialect.create_table_sql()
        }

        fn upsert_sql(&self) -> &'static str {
            MysqlStoreDialect.upsert_sql()
        }

        fn insert_sql(&self) -> &'static str {
            MysqlStoreDialect.insert_sql()
        }

        fn cas_update_sql(&self) -> &'static str {
            MysqlStoreDialect.cas_update_sql()
        }

        fn requires_point_reads_for_batch(&self, _table: &str) -> bool {
            true
        }

        fn batch_select(&self, _namespace: &str, _keys: &[String]) -> BatchSelectQuery {
            panic!("batch read must not run when the dialect requires point reads");
        }
    }

    #[test]
    fn get_many_falls_back_to_point_reads_when_the_dialect_requires_it() {
        let backend = Arc::new(InMemorySqlBackend::default());
        let s = MysqlStore::builder(backend.clone())
            .dialect(Arc::new(PointReadDialect))
            .initialize_schema(true)
            .build();
        let n = ns(&["ws"]);
        s.put(&n, "a", obj());
        s.put(&n, "b", obj());

        let keys = ns(&["b", "missing", "a", "b"]);
        let items = s.get_many(&n, &keys);
        let found: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(found, vec!["b", "a", "b"]);
        assert_eq!(backend.batch_rows_calls(), 0);
    }

    #[test]
    fn delete_removes_item() {
        let s = store();
        let n = ns(&["a"]);
        s.put(&n, "k", obj());
        s.delete(&n, "k");
        assert!(s.get(&n, "k").is_none());
    }

    #[test]
    fn get_typed_roundtrips() {
        #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
        struct Foo {
            a: i64,
        }
        let s = store();
        let n = ns(&["a"]);
        s.put(&n, "k", obj());
        let foo: Foo = s.get_typed(&n, "k").expect("typed");
        assert_eq!(foo, Foo { a: 1 });
    }

    #[test]
    fn invalid_empty_key_is_rejected() {
        let s = store();
        assert!(s.try_put(&ns(&["a"]), "", obj()).is_err());
    }

    // ---- table-name validation (Java `JdbcStore.Builder#tableName`) ---------------

    #[test]
    fn table_name_rejects_injection_payloads() {
        for bad in [
            "agentscope_store; DROP TABLE x",
            "`agentscope_store`",
            "agent.scope",
            "agentscope store",
            "agentscope_store)",
        ] {
            let backend = Arc::new(InMemorySqlBackend::default());
            let err = MysqlStore::builder(backend)
                .table_name(bad)
                .err()
                .unwrap_or_else(|| panic!("expected rejection of {bad:?}"));
            assert!(
                matches!(err, MysqlError::InvalidArgument(_)),
                "unexpected error kind for {bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn table_name_enforces_length_limit() {
        let backend = Arc::new(InMemorySqlBackend::default());
        assert!(MysqlStore::builder(backend)
            .table_name("a".repeat(65))
            .is_err());
    }

    #[test]
    fn table_name_is_trimmed_and_applied() {
        let custom = MysqlStore::builder(Arc::new(InMemorySqlBackend::default()))
            .table_name("  custom_store  ")
            .expect("valid identifier")
            .build();
        assert_eq!(custom.table_name, "custom_store");
        assert!(custom.upsert_sql().contains("custom_store"));
        assert!(!custom.upsert_sql().contains(';'));
    }
}
