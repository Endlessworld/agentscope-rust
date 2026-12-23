//! PostgreSQL-backed [`BaseStore`] implementation.
//!
//! Mirrors the Java `PostgresBaseStore`: a namespace-based KV table with optimistic
//! concurrency (`put_if_version`), exact-namespace search, native key-prefix listing,
//! ordered batch reads, and the ASCII unit-separator namespace encoding (see
//! [`crate::sql`]).

use std::collections::HashMap;
use std::sync::Arc;

use agentscope_harness::filesystem::remote::store::{key_batches, prefix_upper_bound};
use agentscope_harness::filesystem::{BaseStore, StoreItem, StoreValue};

use crate::client::{Cell, PostgresClient, QueryOutcome, SqlValue};
use crate::error::{PgResult, PostgresError};
use crate::sql::{
    like_key_pattern, namespace_path, qualified_table, store_ddl, validate_identifier,
};

/// Default table name, matching the Java `DEFAULT_TABLE_NAME`.
pub const DEFAULT_TABLE_NAME: &str = "agentscope_store";

/// Builder for [`PostgresStore`].
#[derive(Debug, Clone)]
pub struct PostgresStoreBuilder {
    client: Arc<dyn PostgresClient>,
    schema: Option<String>,
    table: String,
    initialize_schema: bool,
}

impl PostgresStoreBuilder {
    /// Creates a builder over a SQL client.
    pub fn new(client: Arc<dyn PostgresClient>) -> Self {
        Self {
            client,
            schema: None,
            table: DEFAULT_TABLE_NAME.to_string(),
            initialize_schema: false,
        }
    }

    /// Sets a PostgreSQL schema name. When unset the table name is unqualified.
    pub fn schema(mut self, schema: impl Into<String>) -> PgResult<Self> {
        self.schema = Some(validate_identifier(&schema.into(), "schemaName")?);
        Ok(self)
    }

    /// Overrides the table name.
    pub fn table(mut self, table: impl Into<String>) -> PgResult<Self> {
        self.table = validate_identifier(&table.into(), "tableName")?;
        Ok(self)
    }

    /// When `true`, runs `CREATE SCHEMA/TABLE IF NOT EXISTS` on build.
    pub fn initialize_schema(mut self, initialize: bool) -> Self {
        self.initialize_schema = initialize;
        self
    }

    /// Builds the store, initializing the schema when requested.
    pub fn build(self) -> PgResult<PostgresStore> {
        let full_table = qualified_table(self.schema.as_deref(), &self.table);
        if self.initialize_schema {
            let mut ddl = String::new();
            if let Some(s) = &self.schema {
                ddl.push_str(&format!("CREATE SCHEMA IF NOT EXISTS \"{s}\";\n"));
            }
            ddl.push_str(&store_ddl(&full_table));
            self.client.execute_batch(&ddl)?;
        }
        // Java: `PostgresBaseStore.java:440` — `LOG.debug("PostgresBaseStore built: table={}")`.
        tracing::debug!(table = %full_table, "PostgresBaseStore built");
        Ok(PostgresStore {
            client: self.client,
            schema: self.schema,
            table: self.table,
            full_table,
        })
    }
}

/// PostgreSQL-backed [`BaseStore`].
#[derive(Debug, Clone)]
pub struct PostgresStore {
    client: Arc<dyn PostgresClient>,
    schema: Option<String>,
    table: String,
    full_table: String,
}

impl PostgresStore {
    /// Creates a builder over the given client.
    pub fn builder(client: Arc<dyn PostgresClient>) -> PostgresStoreBuilder {
        PostgresStoreBuilder::new(client)
    }

    /// Creates a store with schema initialization enabled (mirrors
    /// `PostgresBaseStore.builder(ds).initializeSchema(true).build()`).
    pub fn with_schema_init(client: Arc<dyn PostgresClient>) -> PgResult<Self> {
        PostgresStore::builder(client)
            .initialize_schema(true)
            .build()
    }

    pub fn schema_name(&self) -> Option<&str> {
        self.schema.as_deref()
    }

    pub fn table_name(&self) -> &str {
        &self.table
    }

    fn serialize(value: &StoreValue) -> PgResult<String> {
        serde_json::to_string(value)
            .map_err(|e| PostgresError::Encode(format!("Failed to JSON-encode store value: {e}")))
    }

    fn deserialize(json: &str) -> PgResult<StoreValue> {
        if json.is_empty() {
            return Ok(StoreValue::new());
        }
        serde_json::from_str(json)
            .map_err(|e| PostgresError::Decode(format!("Failed to JSON-decode store value: {e}")))
    }

    fn validate_key(key: &str) -> PgResult<()> {
        if key.is_empty() {
            return Err(PostgresError::InvalidIdentifier(
                "key must not be null or empty".into(),
            ));
        }
        Ok(())
    }
}

impl BaseStore for PostgresStore {
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
        let ns_path = namespace_path(namespace).ok()?;
        let sql = format!(
            "SELECT value_json, version FROM {} WHERE namespace_path = $1 AND item_key = $2",
            self.full_table
        );
        let params = [SqlValue::text(ns_path), SqlValue::text(key)];
        let outcome = match self.client.query(&sql, &params) {
            Ok(outcome) => outcome,
            Err(e) => {
                // Java throws; `BaseStore::get` has no error channel, so a failed read would
                // otherwise be indistinguishable from a missing key (PG-08).
                tracing::warn!(error = %e, key, table = %self.full_table, "PostgresStore get failed");
                return None;
            }
        };
        let QueryOutcome::Rows(rows) = outcome else {
            tracing::warn!(key, table = %self.full_table, "PostgresStore get returned no row set");
            return None;
        };
        let row = rows.first()?;
        let Some(json) = row.first().and_then(Cell::as_str) else {
            tracing::warn!(key, table = %self.full_table, "PostgresStore get returned no value column");
            return None;
        };
        let version = row.get(1).and_then(Cell::as_i64).unwrap_or(0) as u64;
        match Self::deserialize(json) {
            Ok(value) => Some(StoreItem::new(key, value, version)),
            Err(e) => {
                // A bad payload is not a missing item: report it (PG-08).
                tracing::warn!(
                    error = %e,
                    key,
                    table = %self.full_table,
                    "PostgresStore get could not decode the stored value"
                );
                None
            }
        }
    }

    fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
        if Self::validate_key(key).is_err() {
            return;
        }
        let Ok(ns_path) = namespace_path(namespace) else {
            return;
        };
        let Ok(json) = Self::serialize(&value) else {
            return;
        };
        let sql = format!(
            "INSERT INTO {} (namespace_path, item_key, value_json, version, updated_at) \
             VALUES ($1, $2, $3, 1, $4) \
             ON CONFLICT (namespace_path, item_key) DO UPDATE SET \
                 value_json = EXCLUDED.value_json, \
                 version    = {}.version + 1, \
                 updated_at = EXCLUDED.updated_at",
            self.full_table, self.full_table
        );
        let now = chrono::Utc::now().timestamp_millis();
        let params = [
            SqlValue::text(ns_path),
            SqlValue::text(key),
            SqlValue::text(json),
            SqlValue::BigInt(now),
        ];
        if let Err(e) = self.client.query(&sql, &params) {
            // Java throws; a swallowed write error would look like a successful put (PG-08).
            tracing::warn!(error = %e, key, table = %self.full_table, "PostgresStore put failed");
        }
    }

    fn put_if_version(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> bool {
        if Self::validate_key(key).is_err() {
            return false;
        }
        let Ok(ns_path) = namespace_path(namespace) else {
            return false;
        };
        let Ok(json) = Self::serialize(&value) else {
            return false;
        };
        let now = chrono::Utc::now().timestamp_millis();

        if expected_version == 0 {
            // INSERT, treat duplicate-key as a failed CAS.
            let sql = format!(
                "INSERT INTO {} (namespace_path, item_key, value_json, version, updated_at) \
                 VALUES ($1, $2, $3, 1, $4)",
                self.full_table
            );
            let params = [
                SqlValue::text(ns_path),
                SqlValue::text(key),
                SqlValue::text(json),
                SqlValue::BigInt(now),
            ];
            return match self.client.query(&sql, &params) {
                Ok(QueryOutcome::Affected(n)) => n == 1,
                // The `INSERT ... ON CONFLICT` path also matches an upsert row count.
                Ok(QueryOutcome::Rows(_)) => false,
                // A duplicate key means the key already existed: CAS correctly fails.
                Err(e) if is_duplicate_key(&e) => false,
                // Any other error must NOT be reported as a successful CAS.
                Err(e) => {
                    tracing::warn!("PostgresStore put_if_version(insert) failed: {e}");
                    false
                }
            };
        }

        let sql = format!(
            "UPDATE {} SET value_json = $1, version = version + 1, updated_at = $2 \
             WHERE namespace_path = $3 AND item_key = $4 AND version = $5",
            self.full_table
        );
        let params = [
            SqlValue::text(json),
            SqlValue::BigInt(now),
            SqlValue::text(ns_path),
            SqlValue::text(key),
            SqlValue::BigInt(expected_version as i64),
        ];
        match self.client.query(&sql, &params) {
            Ok(QueryOutcome::Affected(1)) => true,
            // Zero affected rows is a genuine CAS mismatch, not an error.
            Ok(_) => false,
            Err(e) => {
                // Java throws; `BaseStore::put_if_version` returns `bool`, so never report a
                // failed statement as a mere version conflict without saying so (PG-08).
                tracing::warn!(
                    error = %e,
                    key,
                    expected_version,
                    table = %self.full_table,
                    "PostgresStore put_if_version(update) failed"
                );
                false
            }
        }
    }

    /// Conditional row update / insert-if-absent: atomic in the database (Java
    /// `supportsAtomicSessionStorage`).
    fn supports_atomic_session_storage(&self) -> bool {
        true
    }

    /// Keys-only listing scoped by namespace and key prefix (Java
    /// `supportsNativeKeyListing`).
    fn supports_native_key_listing(&self) -> bool {
        true
    }

    fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem> {
        if limit == 0 {
            return Vec::new();
        }
        let Ok(ns_path) = namespace_path(namespace) else {
            return Vec::new();
        };
        let sql = format!(
            "SELECT item_key, value_json, version FROM {} \
             WHERE namespace_path = $1 \
             ORDER BY item_key LIMIT $2 OFFSET $3",
            self.full_table
        );
        let params = [
            SqlValue::text(ns_path),
            SqlValue::BigInt(limit as i64),
            SqlValue::BigInt(offset as i64),
        ];
        match self.client.query(&sql, &params) {
            Ok(QueryOutcome::Rows(rows)) => rows
                .into_iter()
                .filter_map(|row| {
                    let key = row.first().and_then(Cell::as_str)?.to_string();
                    let json = row.get(1).and_then(Cell::as_str)?;
                    let version = row.get(2).and_then(Cell::as_i64).unwrap_or(0) as u64;
                    match Self::deserialize(json) {
                        Ok(value) => Some(StoreItem::new(key, value, version)),
                        Err(e) => {
                            // Skip the item but never silently (PG-08).
                            tracing::warn!(
                                error = %e,
                                key = %key,
                                table = %self.full_table,
                                "PostgresStore search could not decode one item"
                            );
                            None
                        }
                    }
                })
                .collect(),
            Ok(_) => {
                tracing::warn!(table = %self.full_table, "PostgresStore search returned no row set");
                Vec::new()
            }
            Err(e) => {
                tracing::warn!(error = %e, table = %self.full_table, "PostgresStore search failed");
                Vec::new()
            }
        }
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
        let Ok(ns_path) = namespace_path(namespace) else {
            return Vec::new();
        };
        let prefix = prefix.unwrap_or("");
        let (sql, params) = if prefix.is_empty() {
            (
                format!(
                    "SELECT item_key FROM {} WHERE namespace_path = $1 \
                     ORDER BY item_key LIMIT $2 OFFSET $3",
                    self.full_table
                ),
                vec![
                    SqlValue::text(ns_path),
                    SqlValue::BigInt(limit as i64),
                    SqlValue::BigInt(offset as i64),
                ],
            )
        } else if let Some(upper) = prefix_upper_bound(prefix) {
            // Bytewise prefix range under the C collation (PG-23 simplification: no
            // server/client encoding probe; the shipped `item_key` column is VARCHAR).
            // `ORDER BY item_key` keeps the column's own collation, matching Java's SQL;
            // the in-memory `memory.rs` double sorts bytewise, so a database whose
            // default collation is not C can order ties differently than the double.
            (
                format!(
                    "SELECT item_key FROM {} WHERE namespace_path = $1 \
                     AND item_key::text COLLATE pg_catalog.\"C\" >= $2 \
                     AND item_key::text COLLATE pg_catalog.\"C\" < $3 \
                     ORDER BY item_key LIMIT $4 OFFSET $5",
                    self.full_table
                ),
                vec![
                    SqlValue::text(ns_path),
                    SqlValue::text(prefix),
                    SqlValue::text(upper),
                    SqlValue::BigInt(limit as i64),
                    SqlValue::BigInt(offset as i64),
                ],
            )
        } else {
            // No bytewise successor for the prefix: fall back to LIKE, keeping the
            // column's own ordering.
            (
                format!(
                    "SELECT item_key FROM {} WHERE namespace_path = $1 \
                     AND item_key LIKE $2 ESCAPE '!' \
                     ORDER BY item_key LIMIT $3 OFFSET $4",
                    self.full_table
                ),
                vec![
                    SqlValue::text(ns_path),
                    SqlValue::text(like_key_pattern(prefix)),
                    SqlValue::BigInt(limit as i64),
                    SqlValue::BigInt(offset as i64),
                ],
            )
        };
        match self.client.query(&sql, &params) {
            Ok(QueryOutcome::Rows(rows)) => rows
                .into_iter()
                .filter_map(|row| row.first().and_then(Cell::as_str).map(str::to_string))
                .collect(),
            Ok(_) => {
                tracing::warn!(table = %self.full_table, "PostgresStore list_keys returned no row set");
                Vec::new()
            }
            Err(e) => {
                tracing::warn!(error = %e, table = %self.full_table, "PostgresStore list_keys failed");
                Vec::new()
            }
        }
    }

    fn get_many(&self, namespace: &[String], keys: &[String]) -> Vec<StoreItem> {
        if keys.is_empty() {
            return Vec::new();
        }
        // Keys failing the point-read validation are skipped (mirroring `get`, which has
        // no error channel); the request order and duplicates are kept below.
        let requested: Vec<String> = keys
            .iter()
            .filter(|key| Self::validate_key(key).is_ok())
            .cloned()
            .collect();
        if requested.is_empty() {
            return Vec::new();
        }
        let Ok(ns_path) = namespace_path(namespace) else {
            return Vec::new();
        };
        let mut found: HashMap<String, StoreItem> = HashMap::new();
        for batch in key_batches(&requested) {
            let placeholders = (2..batch.len() + 2)
                .map(|i| format!("${i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT item_key, value_json, version FROM {} \
                 WHERE namespace_path = $1 AND item_key IN ({placeholders})",
                self.full_table
            );
            let mut params = Vec::with_capacity(batch.len() + 1);
            params.push(SqlValue::text(ns_path.clone()));
            params.extend(batch.iter().map(|key| SqlValue::text(key.clone())));
            match self.client.query(&sql, &params) {
                Ok(QueryOutcome::Rows(rows)) => {
                    for row in rows {
                        let Some(key) = row.first().and_then(Cell::as_str) else {
                            continue;
                        };
                        let Some(json) = row.get(1).and_then(Cell::as_str) else {
                            continue;
                        };
                        let version = row.get(2).and_then(Cell::as_i64).unwrap_or(0) as u64;
                        match Self::deserialize(json) {
                            Ok(value) => {
                                found.insert(key.to_string(), StoreItem::new(key, value, version));
                            }
                            Err(e) => {
                                // Skip the item but never silently (PG-08).
                                tracing::warn!(
                                    error = %e,
                                    key = %key,
                                    table = %self.full_table,
                                    "PostgresStore get_many could not decode one item"
                                );
                            }
                        }
                    }
                }
                Ok(_) => {
                    tracing::warn!(table = %self.full_table, "PostgresStore get_many returned no row set");
                }
                Err(e) => {
                    tracing::warn!(error = %e, table = %self.full_table, "PostgresStore get_many failed");
                }
            }
        }
        requested
            .iter()
            .filter_map(|key| found.get(key).cloned())
            .collect()
    }

    fn delete(&self, namespace: &[String], key: &str) {
        if Self::validate_key(key).is_err() {
            return;
        }
        let Ok(ns_path) = namespace_path(namespace) else {
            return;
        };
        let sql = format!(
            "DELETE FROM {} WHERE namespace_path = $1 AND item_key = $2",
            self.full_table
        );
        let params = [SqlValue::text(ns_path), SqlValue::text(key)];
        if let Err(e) = self.client.query(&sql, &params) {
            // Java throws; the row may still be there (PG-08).
            tracing::warn!(error = %e, key, table = %self.full_table, "PostgresStore delete failed");
        }
    }
}

/// Duplicate-key detection (mirrors the Java `PostgresBaseStore#isDuplicateKey`).
///
/// Java reads `SQLException#getSQLState()` and accepts any class-23 code (`startsWith("23")` =
/// integrity constraint violation), which is locale-independent. The driver now reports the
/// code structurally ([`PostgresError::Sql`]), so classification no longer depends on the
/// server's `lc_messages`; the message substring check only remains for clients that cannot
/// expose a SQLSTATE (e.g. a test double sending a bare message).
fn is_duplicate_key(e: &PostgresError) -> bool {
    if let PostgresError::Sql {
        code: Some(code), ..
    } = e
    {
        // A reported code is authoritative: do not re-interpret the message.
        return code.starts_with("23");
    }
    let msg = e.to_string().to_lowercase();
    msg.contains("duplicate key") || msg.contains("23505") || msg.contains("unique constraint")
}

#[cfg(test)]
mod tests {
    //! Offline unit tests mirroring `PostgresBaseStoreTest` (JUnit5 + Mockito + H2 on the
    //! Java side). [`MemoryClient`] replaces H2 here: it understands the exact statement
    //! shapes emitted above, including `ON CONFLICT` upserts, conditional CAS updates,
    //! exact-namespace search, prefix key listing and batch reads.
    //!
    //! Java cases with **no** Rust equivalent by design (see tracker §4.3.1 PG-D01/PG-D05/PG-X05):
    //! `putIfVersionRejectsNegativeExpectedVersion` (`expected_version: u64` cannot be
    //! negative), `namespaceSegmentCannotBeNull` (`&str`/`&[String]` cannot be null),
    //! `customObjectMapperRoundTrip` (PG-D01: `serde_json` is not pluggable),
    //! `serializeFailureThrows` (`StoreValue` is a JSON object; encoding cannot fail),
    //! `putIfVersionInsertDuplicateByNullSqlStateThrows` (Java throws on an unclassifiable
    //! duplicate, Rust reports a CAS conflict — PG-X05), `getPropagatesResultSetCloseFailure`
    //! (JDBC `ResultSet#close`, PG-D06).

    use super::*;
    use crate::memory::MemoryClient;
    use crate::sql::{like_prefix_pattern, NS_SEPARATOR};
    use serde_json::json;

    fn client() -> Arc<MemoryClient> {
        Arc::new(MemoryClient::new())
    }

    fn store(client: &Arc<MemoryClient>) -> PostgresStore {
        PostgresStore::with_schema_init(client.clone()).unwrap()
    }

    fn ns(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn val(v: serde_json::Value) -> StoreValue {
        v.as_object().expect("test value must be an object").clone()
    }

    // ---- builder ------------------------------------------------------------

    // Java: PostgresBaseStoreTest#builderWithDefaultsCreatesStore
    #[test]
    fn builder_defaults_unqualified_default_table() {
        let c = client();
        let s = PostgresStore::builder(c).build().unwrap();
        assert_eq!(s.table_name(), DEFAULT_TABLE_NAME);
        assert!(s.schema_name().is_none());
    }

    // Java: PostgresBaseStoreTest#builderWithCustomTableName,
    //       #builderWithCustomSchemaNameUsesQualifiedTableName
    #[test]
    fn builder_custom_schema_and_table_qualified() {
        let c = client();
        let s = PostgresStore::builder(c.clone())
            .schema("custom")
            .unwrap()
            .table("custom_kv")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(s.schema_name(), Some("custom"));
        assert_eq!(s.table_name(), "custom_kv");
        assert_eq!(s.full_table, "\"custom\".\"custom_kv\"");
        // initialize_schema is off by default: nothing provisioned yet.
        assert!(!c.has_table("custom_kv"));
    }

    // Java: PostgresBaseStoreTest#builderRejectsInvalidTableName, #builderRejectsInvalidSchemaName
    #[test]
    fn builder_rejects_invalid_names() {
        let c = client();
        assert!(PostgresStore::builder(c.clone()).table("bad name").is_err());
        assert!(PostgresStore::builder(c.clone()).table("1bad").is_err());
        assert!(PostgresStore::builder(c).schema("bad-name").is_err());
    }

    // Java: PostgresBaseStoreTest#initializeSchemaDefaultDoesNotCreateTable,
    //       #initializeSchemaTrueCreatesTable, #initializeSchemaTrueCreatesCustomSchemaAndTable
    #[test]
    fn initialize_schema_creates_schema_and_table() {
        let c = client();
        let _ = PostgresStore::builder(c.clone()).build().unwrap();
        assert!(!c.has_table(DEFAULT_TABLE_NAME));

        let c2 = client();
        let _ = PostgresStore::with_schema_init(c2.clone()).unwrap();
        assert!(c2.has_table(DEFAULT_TABLE_NAME));
        assert!(c2
            .ddl_statements()
            .iter()
            .any(|s| s.contains("CREATE TABLE IF NOT EXISTS")));

        let c3 = client();
        let _ = PostgresStore::builder(c3.clone())
            .schema("custom")
            .unwrap()
            .table("kv")
            .unwrap()
            .initialize_schema(true)
            .build()
            .unwrap();
        assert!(c3.has_schema("custom"));
        assert!(c3.has_table("kv"));
    }

    // ---- get / put ----------------------------------------------------------

    // Java: PostgresBaseStoreTest#getReturnsItem
    #[test]
    fn get_returns_item_with_version() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "key1", val(json!({"a": 1})));
        let item = s.get(&n, "key1").expect("item present");
        assert_eq!(item.key, "key1");
        assert_eq!(item.version, 1);
        assert_eq!(item.value.get("a"), Some(&json!(1)));
    }

    // Java: PostgresBaseStoreTest#getReturnsNullWhenNotFound
    #[test]
    fn get_returns_none_when_missing() {
        let c = client();
        let s = store(&c);
        assert!(s.get(&ns(&["filesystem"]), "nope").is_none());
    }

    // Java: PostgresBaseStoreTest#putWritesItem (version increments per write)
    #[test]
    fn put_upserts_and_increments_version() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "k", val(json!({"v": 1})));
        assert_eq!(s.get(&n, "k").unwrap().version, 1);
        s.put(&n, "k", val(json!({"v": 2})));
        let item = s.get(&n, "k").unwrap();
        assert_eq!(item.version, 2);
        assert_eq!(item.value.get("v"), Some(&json!(2)));
        assert_eq!(c.store_row_count(), 1);
    }

    // Java: PostgresBaseStoreTest#deserializeHandlesNullAndEmpty, #serializeNullValueAsEmptyMap
    #[test]
    fn get_decodes_empty_json_as_empty_map() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        c.query(
            &format!(
                "INSERT INTO {} (namespace_path, item_key, value_json, version, updated_at) \
                 VALUES ($1, $2, $3, 1, $4)",
                s.full_table
            ),
            &[
                SqlValue::text(crate::sql::namespace_path(&n).unwrap()),
                SqlValue::text("k"),
                SqlValue::text(""),
                SqlValue::BigInt(0),
            ],
        )
        .unwrap();
        let item = s.get(&n, "k").unwrap();
        assert!(item.value.is_empty());
    }

    // Java: PostgresBaseStoreTest#keyCannotBeNullOrEmpty
    #[test]
    fn empty_key_is_ignored() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "", val(json!({"a": 1})));
        assert_eq!(c.store_row_count(), 0);
        assert!(s.get(&n, "").is_none());
    }

    // ---- CAS ----------------------------------------------------------------

    // Java: PostgresBaseStoreTest#putIfVersionInsertSucceeds,
    //       #putIfVersionInsertDuplicateReturnsFalse
    #[test]
    fn put_if_version_zero_creates_then_fails_on_duplicate() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        assert!(s.put_if_version(&n, "k", val(json!({"v": 1})), 0));
        assert_eq!(s.get(&n, "k").unwrap().version, 1);
        // Duplicate key on the create-only branch: CAS correctly fails.
        assert!(!s.put_if_version(&n, "k", val(json!({"v": 2})), 0));
        assert_eq!(s.get(&n, "k").unwrap().value.get("v"), Some(&json!(1)));
    }

    // Java: PostgresBaseStoreTest#putIfVersionUpdateSucceeds
    #[test]
    fn put_if_version_match_updates_row() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "k", val(json!({"v": 1})));
        assert!(s.put_if_version(&n, "k", val(json!({"v": 2})), 1));
        let item = s.get(&n, "k").unwrap();
        assert_eq!(item.version, 2);
        assert_eq!(item.value.get("v"), Some(&json!(2)));
    }

    // Java: PostgresBaseStoreTest#putIfVersionUpdateMismatchReturnsFalse
    #[test]
    fn put_if_version_mismatch_fails() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "k", val(json!({"v": 1})));
        assert!(!s.put_if_version(&n, "k", val(json!({"v": 2})), 5));
        // A non-existent key also fails the conditional-update branch.
        assert!(!s.put_if_version(&n, "absent", val(json!({})), 1));
        assert_eq!(s.get(&n, "k").unwrap().value.get("v"), Some(&json!(1)));
    }

    // ---- search -------------------------------------------------------------

    // Java: PostgresBaseStoreTest#searchReturnsItems
    #[test]
    fn search_returns_items_in_the_namespace_sorted_by_key() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem", "docs"]);
        s.put(&n, "b", val(json!({"i": 2})));
        s.put(&n, "a", val(json!({"i": 1})));
        let hits = s.search(&n, 10, 0);
        assert_eq!(
            hits.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        // Pagination.
        let page = s.search(&n, 1, 1);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].key, "b");
    }

    // Java: PostgresBaseStoreTest#searchReturnsEmptyForNonPositiveLimit
    #[test]
    fn search_with_zero_limit_returns_nothing() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "k", val(json!({})));
        assert!(s.search(&n, 0, 0).is_empty());
    }

    // Java: PostgresBaseStoreTest#searchEscapesLikeSpecialCharacters — namespaces are
    // exact containers (9f5898b5c): a search on `root` sees only its own items, never the
    // child namespace or the `root2` sibling.
    #[test]
    fn search_matches_the_exact_namespace_and_excludes_children() {
        let c = client();
        let s = store(&c);
        let root = ns(&["root"]);
        let child = ns(&["root", "child"]);
        let sibling = ns(&["root2"]);
        s.put(&root, "r", val(json!({"scope": "root"})));
        s.put(&child, "c", val(json!({"scope": "child"})));
        s.put(&sibling, "x", val(json!({"scope": "sibling"})));

        // The encoded path stores a trailing separator.
        let encoded = namespace_path(&child).unwrap();
        assert!(encoded.contains(NS_SEPARATOR));
        assert_eq!(encoded.matches(NS_SEPARATOR).count(), 2);

        // A search on `root` sees only its own item: the child namespace and the `root2`
        // sibling are separate containers.
        let keys: Vec<String> = s.search(&root, 10, 0).into_iter().map(|i| i.key).collect();
        assert_eq!(keys, vec!["r".to_string()]);
        let child_keys: Vec<String> = s.search(&child, 10, 0).into_iter().map(|i| i.key).collect();
        assert_eq!(child_keys, vec!["c".to_string()]);
    }

    // Java: PostgresBaseStoreTest#searchEscapesLikeSpecialCharacters
    #[test]
    fn search_matches_namespace_segments_with_like_metacharacters_literally() {
        let c = client();
        let s = store(&c);
        let n = ns(&["a%b", "c_d"]);
        s.put(&n, "k", val(json!({"ok": true})));
        let hits = s.search(&n, 10, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "k");
        // The LIKE helper still escapes metacharacters for its callers.
        let pat = like_prefix_pattern(&n).unwrap();
        assert!(pat.contains("!%"));
        assert!(pat.contains("!_"));
    }

    // Java: PostgresBaseStoreTest#namespaceSegmentCannotContainSeparator
    #[test]
    fn namespace_segment_with_separator_is_rejected() {
        let c = client();
        let s = store(&c);
        let bad = vec![format!("bad{NS_SEPARATOR}seg")];
        s.put(&bad, "k", val(json!({})));
        assert_eq!(c.store_row_count(), 0);
        assert!(s.get(&bad, "k").is_none());
        assert!(s.search(&bad, 10, 0).is_empty());
        assert!(s.list_keys(&bad, None, 10, 0).is_empty());
        assert!(s.get_many(&bad, &[String::from("k")]).is_empty());
    }

    // ---- list_keys ----------------------------------------------------------

    #[test]
    fn supports_native_key_listing_is_declared() {
        let c = client();
        let s = store(&c);
        assert!(s.supports_native_key_listing());
    }

    #[test]
    fn list_keys_returns_the_namespace_sorted_and_paginated() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "c", val(json!({})));
        s.put(&n, "a", val(json!({})));
        s.put(&n, "b", val(json!({})));
        // A child namespace is a different container.
        s.put(&ns(&["filesystem", "sub"]), "child", val(json!({})));

        assert_eq!(s.list_keys(&n, None, 10, 0), vec!["a", "b", "c"]);
        assert_eq!(s.list_keys(&n, Some(""), 10, 0), vec!["a", "b", "c"]);
        assert_eq!(s.list_keys(&n, None, 2, 1), vec!["b", "c"]);
        assert!(s.list_keys(&n, None, 0, 0).is_empty());
        assert!(s.list_keys(&n, None, 10, 10).is_empty());
    }

    #[test]
    fn list_keys_uses_a_bytewise_range_for_a_prefix_with_a_successor() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "alpha", val(json!({})));
        s.put(&n, "alpine", val(json!({})));
        s.put(&n, "beta", val(json!({})));
        assert_eq!(s.list_keys(&n, Some("al"), 10, 0), vec!["alpha", "alpine"]);
        assert_eq!(s.list_keys(&n, Some("al"), 1, 1), vec!["alpine"]);
        assert_eq!(s.list_keys(&n, Some("z"), 10, 0), Vec::<String>::new());

        // A non-ASCII prefix takes the same bytewise range path.
        s.put(&n, "日本語", val(json!({})));
        assert_eq!(s.list_keys(&n, Some("日本"), 10, 0), vec!["日本語"]);
    }

    #[test]
    fn list_keys_falls_back_to_like_when_the_prefix_has_no_upper_bound() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        let prefix = "\u{10FFFF}";
        s.put(&n, &format!("{prefix}tail"), val(json!({})));
        s.put(&n, "other", val(json!({})));
        assert_eq!(
            s.list_keys(&n, Some(prefix), 10, 0),
            vec![format!("{prefix}tail")]
        );
    }

    // ---- get_many -----------------------------------------------------------

    #[test]
    fn get_many_keeps_request_order_duplicates_and_skips_missing() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "k1", val(json!({"v": 1})));
        s.put(&n, "k2", val(json!({"v": 2})));
        // Same key in a child namespace must not leak into the parent's batch read.
        s.put(&ns(&["filesystem", "sub"]), "k1", val(json!({"v": 99})));

        let keys = vec![
            "k2".to_string(),
            "missing".to_string(),
            "k1".to_string(),
            "k2".to_string(),
        ];
        let items = s.get_many(&n, &keys);
        assert_eq!(
            items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
            vec!["k2", "k1", "k2"]
        );
        assert_eq!(items[0].value.get("v"), Some(&json!(2)));
        assert_eq!(items[1].value.get("v"), Some(&json!(1)));
        assert_eq!(items[2].value.get("v"), Some(&json!(2)));

        assert!(s.get_many(&n, &[]).is_empty());
        assert!(s.get_many(&n, &[String::from("missing")]).is_empty());
        // Keys failing the point-read validation are skipped, like `get`.
        assert!(s.get_many(&n, &[String::new()]).is_empty());
    }

    #[test]
    fn get_many_splits_more_than_the_statement_limit_into_batches() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        let keys: Vec<String> = (0..501).map(|i| format!("k{i:03}")).collect();
        for key in &keys {
            s.put(&n, key, val(json!({"k": key})));
        }
        let before = c.query_count();
        let items = s.get_many(&n, &keys);
        assert_eq!(items.len(), 501);
        assert_eq!(items.first().map(|i| i.key.as_str()), Some("k000"));
        assert_eq!(items.last().map(|i| i.key.as_str()), Some("k500"));
        // 501 keys split into two statements (<= 500 keys each).
        assert_eq!(c.query_count() - before, 2);
    }

    // ---- delete -------------------------------------------------------------

    // Java: PostgresBaseStoreTest#deleteRemovesItem
    #[test]
    fn delete_removes_item() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        s.put(&n, "k", val(json!({"a": 1})));
        assert!(s.get(&n, "k").is_some());
        s.delete(&n, "k");
        assert!(s.get(&n, "k").is_none());
        assert_eq!(c.store_row_count(), 0);
    }

    // Java: PostgresBaseStoreTest#isDuplicateKey* (the Rust heuristic mirrors
    // `isDuplicateKey`; the create-only CAS path above exercises it end-to-end).
    #[test]
    fn duplicate_key_detection_recognises_sqlstate_and_message() {
        assert!(is_duplicate_key(&PostgresError::Query(
            "duplicate key value violates unique constraint \"x_pkey\"".into()
        )));
        assert!(is_duplicate_key(&PostgresError::Query(
            "SQLSTATE 23505".into()
        )));
        assert!(!is_duplicate_key(&PostgresError::Query(
            "connection reset".into()
        )));

        // PG-02: a structurally reported SQLSTATE is authoritative, so a server whose
        // `lc_messages` is not English (localised text without the literals above) still
        // classifies as a CAS conflict — Java matches `getSQLState().startsWith("23")`.
        assert!(is_duplicate_key(&PostgresError::Sql {
            code: Some("23505".into()),
            message: "重复键违反了唯一约束 «x_pkey»".into(),
        }));
        assert!(is_duplicate_key(&PostgresError::Sql {
            code: Some("23000".into()),
            message: "integrity constraint violation".into(),
        }));
        // Other classes are not conflicts, even if the message mentions a duplicate key.
        assert!(!is_duplicate_key(&PostgresError::Sql {
            code: Some("42P01".into()),
            message: "duplicate key".into(),
        }));
        // Without a code the message fallback still applies.
        assert!(is_duplicate_key(&PostgresError::Sql {
            code: None,
            message: "duplicate key value violates unique constraint".into(),
        }));

        // The code survives into the rendered message so operators can see it in logs.
        assert!(PostgresError::Sql {
            code: Some("23505".into()),
            message: "boom".into(),
        }
        .to_string()
        .contains("23505"));
    }

    /// A client whose plain `INSERT` (the create-only CAS path) reports a *localised*
    /// duplicate-key failure with a structural `SQLSTATE` (PG-02).
    #[derive(Debug)]
    struct LocalisedDuplicateClient;

    impl PostgresClient for LocalisedDuplicateClient {
        fn query(&self, sql: &str, _params: &[SqlValue]) -> PgResult<QueryOutcome> {
            if sql.starts_with("INSERT") {
                return Err(PostgresError::Sql {
                    code: Some("23505".into()),
                    message: "重复键违反了唯一约束 «agentscope_store_pkey»".into(),
                });
            }
            Ok(QueryOutcome::Affected(0))
        }

        fn execute_batch(&self, _sql: &str) -> PgResult<()> {
            Ok(())
        }
    }

    // PG-02: `putIfVersion(.., 0)` must treat a class-23 SQLSTATE as a failed CAS even when the
    // server message is localised, and must never report a SQL failure as a successful CAS.
    // Java: PostgresBaseStoreTest#putIfVersionInsertDuplicateBySqlStateReturnsFalse
    #[test]
    fn structured_sqlstate_classifies_a_localised_duplicate_key() {
        let s = PostgresStore::with_schema_init(Arc::new(LocalisedDuplicateClient)).unwrap();
        assert!(!s.put_if_version(&ns(&["filesystem"]), "k", val(json!({"a": 1})), 0));
    }

    // ---- SQL failure paths --------------------------------------------------

    /// A client whose statements always fail, mirroring the Java Mockito setup
    /// (`when(...).thenThrow(new SQLException(...))` in `*ThrowsWhenSqlFails`).
    #[derive(Debug)]
    struct FailingClient {
        fail_batch: bool,
    }

    impl PostgresClient for FailingClient {
        fn query(&self, _sql: &str, _params: &[SqlValue]) -> PgResult<QueryOutcome> {
            Err(PostgresError::Query("connection reset".into()))
        }

        fn execute_batch(&self, _sql: &str) -> PgResult<()> {
            if self.fail_batch {
                Err(PostgresError::Query("permission denied".into()))
            } else {
                Ok(())
            }
        }
    }

    // Java: PostgresBaseStoreTest#getThrowsWhenSqlFails / #putThrowsWhenSqlFails /
    //       #deleteThrowsWhenSqlFails / #searchThrowsWhenSqlFails /
    //       #putIfVersionInsertOtherSqlExceptionThrows / #putIfVersionUpdateThrowsWhenSqlFails
    #[test]
    fn sql_failures_never_fabricate_a_successful_result() {
        let s = PostgresStore::builder(Arc::new(FailingClient { fail_batch: false }))
            .build()
            .unwrap();
        let n = ns(&["filesystem"]);

        assert!(s.get(&n, "k").is_none());
        s.put(&n, "k", val(json!({ "a": 1 })));
        assert!(s.get(&n, "k").is_none());
        // Neither CAS branch may report "written" when the backend failed.
        assert!(!s.put_if_version(&n, "k", val(json!({ "a": 2 })), 0));
        assert!(!s.put_if_version(&n, "k", val(json!({ "a": 2 })), 3));
        assert!(s.search(&n, 10, 0).is_empty());
        assert!(s.search(&n, 0, 0).is_empty());
        assert!(s.list_keys(&n, None, 10, 0).is_empty());
        assert!(s.get_many(&n, &[String::from("k")]).is_empty());
        s.delete(&n, "k");
        // Blank keys are rejected before any SQL runs (Java `null` checks).
        assert!(s.get(&n, "").is_none());
        s.put(&n, "", val(json!({ "a": 1 })));
        assert!(!s.put_if_version(&n, "", val(json!({ "a": 1 })), 0));
    }

    // Java: PostgresBaseStoreTest#buildThrowsWhenSchemaInitializationFails,
    //       #initializeSchemaFailureThrows
    #[test]
    fn initialize_schema_failure_is_reported_on_build() {
        let err = PostgresStore::builder(Arc::new(FailingClient { fail_batch: true }))
            .initialize_schema(true)
            .build()
            .unwrap_err();
        assert!(matches!(err, PostgresError::Query(_)));
    }

    // Java: PostgresBaseStoreTest#deserializeInvalidJsonThrows — Java throws, but
    // `BaseStore::get` has no error channel; the undecodable payload is reported as a missing
    // item *and logged* (PG-08) instead of being silently dropped.
    #[test]
    fn invalid_json_payload_is_reported_as_missing() {
        let c = client();
        let s = store(&c);
        let n = ns(&["filesystem"]);
        c.query(
            &format!(
                "INSERT INTO {} (namespace_path, item_key, value_json, version, updated_at) \
                 VALUES ($1, $2, $3, 3, $4)",
                s.full_table
            ),
            &[
                SqlValue::text(crate::sql::namespace_path(&n).unwrap()),
                SqlValue::text("k"),
                SqlValue::text("{not json"),
                SqlValue::BigInt(0),
            ],
        )
        .unwrap();

        assert!(s.get(&n, "k").is_none());
        // `search` skips only the bad row (it is the only one here).
        assert!(s.search(&n, 10, 0).is_empty());
        // The row is still there: the failure is a decode failure, not a delete.
        assert_eq!(c.store_row_count(), 1);
    }
}
