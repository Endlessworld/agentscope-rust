//! JDBC-backed [`BaseStore`] with zero inline SQL, mirroring `JdbcStore`.
//!
//! All database-specific SQL is delegated to [`StoreDialect`]. Business logic (CAS,
//! namespace encoding, pagination) is completely database-agnostic.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agentscope_harness::filesystem::remote::store::key_batches;
use agentscope_harness::filesystem::{BaseStore, StoreItem, StoreValue};

use crate::backend::{is_unique_violation, JdbcResult, SharedExecutor};
use crate::dialect::{validate_table_schema, AbstractJdbcDialect, SqlParam};

/// ASCII unit separator (U+001F) between namespace segments, mirroring the Java
/// `NS_SEPARATOR`.
const NS_SEPARATOR: char = '\u{001F}';

/// JDBC-backed [`BaseStore`] backed by a [`StoreDialect`].
///
/// Namespaces are encoded into a single `namespace_path` column by joining segments with
/// the unit separator. Versions start at 1 and increment on every successful write,
/// enabling optimistic concurrency control via [`BaseStore::put_if_version`].
pub struct JdbcStore {
    executor: SharedExecutor,
    dialect: Arc<dyn AbstractJdbcDialect>,
    /// Cached result of the dialect's batch-read key-type probe (lazy, success only).
    point_reads_for_batch: Mutex<Option<bool>>,
}

impl std::fmt::Debug for JdbcStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JdbcStore")
            .field("kind", &self.dialect.kind())
            .finish_non_exhaustive()
    }
}

impl JdbcStore {
    /// Creates a store, auto-creating the schema when `initialize_schema` is true.
    pub fn new(
        executor: SharedExecutor,
        dialect: Arc<dyn AbstractJdbcDialect>,
        initialize_schema: bool,
    ) -> JdbcResult<Self> {
        let store = Self {
            executor,
            dialect,
            point_reads_for_batch: Mutex::new(None),
        };
        if initialize_schema {
            store.initialize_schema()?;
        }
        Ok(store)
    }

    /// Creates a store with schema auto-creation enabled.
    pub fn with_schema(
        executor: SharedExecutor,
        dialect: Arc<dyn AbstractJdbcDialect>,
    ) -> JdbcResult<Self> {
        Self::new(executor, dialect, true)
    }

    /// Runs the dialect's idempotent DDL for the KV store table, then validates the
    /// resulting schema (Java `TableSchemaValidator`).
    pub fn initialize_schema(&self) -> JdbcResult<()> {
        let ddls = self.dialect.store_create_table_ddls();
        crate::schema_bootstrap::run_ddl(&*self.executor, self.dialect.as_ref(), &ddls)?;
        validate_table_schema(
            &*self.executor,
            self.dialect.as_ref(),
            &self.dialect.resolved_store_table_name(),
            &ddls,
        )?;
        Ok(())
    }

    /// Encodes a namespace tuple into the single `namespace_path` column value.
    ///
    /// Mirrors the Java `JdbcStore.namespacePath`: every segment is followed by the unit
    /// separator, including the last (`["parent"]` -> `"parent\u{1F}"`). Namespaces are
    /// exact containers, so `["parent"]` and `["parent", "child"]` encode differently and a
    /// query for one never returns items stored in the other.
    fn namespace_path(namespace: &[String]) -> String {
        let mut out = String::new();
        for segment in namespace {
            out.push_str(segment);
            out.push(NS_SEPARATOR);
        }
        out
    }

    fn parse_value(json: &str) -> StoreValue {
        serde_json::from_str(json).unwrap_or_default()
    }

    fn serialize_value(value: &StoreValue) -> JdbcResult<String> {
        serde_json::to_string(value)
            .map_err(|e| crate::backend::JdbcError::database(format!("serialize value: {e}")))
    }

    fn validate_key(key: &str) -> JdbcResult<()> {
        if key.trim().is_empty() {
            return Err(crate::backend::JdbcError::database(
                "key must not be blank".to_string(),
            ));
        }
        Ok(())
    }

    /// Reads a single item, returning `(value_json, version)`.
    fn read_raw(&self, namespace_path: &str, key: &str) -> JdbcResult<Option<(String, i64)>> {
        let bound = self.dialect.store_select(namespace_path, key);
        let rows = self.executor.query(&bound)?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let json = row
            .first()
            .and_then(|c| c.as_text())
            .unwrap_or_default()
            .to_string();
        let version = row.get(1).and_then(|c| c.as_int()).unwrap_or(0);
        Ok(Some((json, version)))
    }

    /// Lazily probes whether the dialect's key column rules out a batched read. A successful
    /// probe is cached; a failed probe is not cached and falls back to point reads for this
    /// call so an uncertain key type never loses the request-order/duplicate contract.
    fn point_reads_for_batch(&self) -> bool {
        if let Some(point_reads) = *self
            .point_reads_for_batch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            return point_reads;
        }
        // Probe outside the lock: the probe is a database round trip, and holding the cache
        // mutex across it would serialize every concurrent batch read behind that query.
        match self
            .dialect
            .store_requires_point_reads_for_batch(&*self.executor)
        {
            Ok(point_reads) => {
                *self
                    .point_reads_for_batch
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(point_reads);
                point_reads
            }
            Err(error) => {
                tracing::debug!(
                    "[jdbc-store] batch point-read probe failed, falling back to point reads: {error}"
                );
                true
            }
        }
    }

    /// Reads one batch of keys and returns the found items in request order, keeping
    /// duplicates and skipping keys absent from the batch result.
    fn read_chunk(&self, namespace_path: &str, keys: &[String]) -> Vec<StoreItem> {
        let bound = self.dialect.store_batch_select(namespace_path, keys);
        let rows = match self.executor.query(&bound) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(
                    "[jdbc-store] batch read failed for {} key(s); returning no items: {error}",
                    keys.len()
                );
                return Vec::new();
            }
        };
        let mut found = HashMap::with_capacity(rows.len());
        for row in &rows {
            let Some(key) = self.dialect.store_batch_result_key(row) else {
                continue;
            };
            let json = self
                .dialect
                .store_batch_result_json(row)
                .unwrap_or_default();
            let version = row.get(2).and_then(|c| c.as_int()).unwrap_or(0) as u64;
            found.insert(
                key.clone(),
                StoreItem::new(key, Self::parse_value(&json), version),
            );
        }
        keys.iter()
            .filter_map(|key| found.get(key).cloned())
            .collect()
    }
}

impl BaseStore for JdbcStore {
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
        if Self::validate_key(key).is_err() {
            return None;
        }
        let path = Self::namespace_path(namespace);
        let (json, version) = self.read_raw(&path, key).ok()??;
        Some(StoreItem::new(
            key,
            Self::parse_value(&json),
            version as u64,
        ))
    }

    fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
        if Self::validate_key(key).is_err() {
            return;
        }
        let path = Self::namespace_path(namespace);
        let Ok(json) = Self::serialize_value(&value) else {
            return;
        };
        let bound = self
            .dialect
            .store_upsert(&path, key, &json, crate::now_millis());
        let _ = self.executor.execute(&bound);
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
        let path = Self::namespace_path(namespace);
        let Ok(json) = Self::serialize_value(&value) else {
            return false;
        };
        let timestamp = crate::now_millis();

        // expected_version == 0 means "create only if absent".
        if expected_version == 0 {
            let bound = self.dialect.store_insert(&path, key, &json, timestamp);
            return match self.executor.execute(&bound) {
                Ok(affected) => affected == 1,
                Err(e) if is_unique_violation(&e) => false,
                Err(e) => {
                    tracing::debug!("[jdbc-store] insert-if-absent failed: {e}");
                    false
                }
            };
        }

        let bound =
            self.dialect
                .store_cas_update(&json, timestamp, &path, key, expected_version as i64);
        match self.executor.execute(&bound) {
            Ok(affected) => {
                if affected != 1 {
                    tracing::debug!(
                        namespace = %path,
                        key,
                        expected_version,
                        "[jdbc-store] CAS conflict: the row moved or is gone"
                    );
                }
                affected == 1
            }
            Err(e) => {
                tracing::debug!("[jdbc-store] CAS update failed: {e}");
                false
            }
        }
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
        let path = Self::namespace_path(namespace);
        let bound = self.dialect.store_search_exact(&path, limit, offset);
        let Ok(rows) = self.executor.query(&bound) else {
            return Vec::new();
        };
        rows.into_iter()
            .filter_map(|row| {
                let key = row.first().and_then(|c| c.as_text())?.to_string();
                let json = row.get(1).and_then(|c| c.as_text()).unwrap_or_default();
                let version = row.get(2).and_then(|c| c.as_int()).unwrap_or(0) as u64;
                Some(StoreItem::new(key, Self::parse_value(json), version))
            })
            .collect()
    }

    /// Keys-only listing runs a native dialect query scoped to the exact namespace and the
    /// literal key prefix.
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
        let path = Self::namespace_path(namespace);
        let bound = self
            .dialect
            .store_list_keys(&path, prefix.unwrap_or(""), limit, offset);
        let Ok(rows) = self.executor.query(&bound) else {
            return Vec::new();
        };
        rows.iter()
            .filter_map(|row| self.dialect.store_listed_key(row))
            .collect()
    }

    fn get_many(&self, namespace: &[String], keys: &[String]) -> Vec<StoreItem> {
        if keys.is_empty() {
            return Vec::new();
        }
        // Same key validation as `get`: a blank key never names a stored row.
        let keys: Vec<String> = keys
            .iter()
            .filter(|key| Self::validate_key(key).is_ok())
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
        let path = Self::namespace_path(namespace);
        let mut result = Vec::with_capacity(keys.len());
        for batch in key_batches(&keys) {
            result.extend(self.read_chunk(&path, batch));
        }
        result
    }

    fn delete(&self, namespace: &[String], key: &str) {
        if Self::validate_key(key).is_err() {
            return;
        }
        let path = Self::namespace_path(namespace);
        let bound = self.dialect.store_delete(&path, key);
        let _ = self.executor.execute(&bound);
    }
}

/// Namespace application helper: builds a [`StoreValue`] from a JSON object literal if
/// callers prefer not to import `serde_json` directly.
pub fn store_value(json_object: serde_json::Map<String, serde_json::Value>) -> StoreValue {
    json_object
}

/// Constructs a [`SqlParam`] from a namespace path; exposed for tests.
#[cfg(test)]
pub(crate) fn namespace_param(path: &str) -> SqlParam {
    SqlParam::Text(path.to_string())
}
