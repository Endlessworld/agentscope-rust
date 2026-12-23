//! Table-domain dialect interface for the KV store table, mirroring `StoreDialect`.
//!
//! Defines the create-schema DDL (varies per database, overridden by vendors) and the
//! ANSI-standard business SQL (default methods returning [`BoundSql`]). The aggregate
//! [`crate::dialect::AbstractJdbcDialect`] implements this together with the other
//! table-domain traits; vendor dialects override only what differs.

use crate::backend::{ColumnValue, JdbcExecutor, JdbcResult};

use super::abstract_dialect::TableNameConfigurable;
use super::bound_sql::{BoundSql, SqlParam};

/// Canonical ANSI baseline SQL for the KV store table.
pub trait StoreDialect: TableNameConfigurable + Send + Sync {
    /// Base table name (without prefix).
    fn store_table_name(&self) -> &str {
        "store"
    }

    /// Table-name prefix (default `agentscope_`).
    fn store_table_prefix(&self) -> String {
        self.table_config().prefix
    }

    /// Optional full-table-name override (takes priority over prefix + base).
    fn store_table_name_override(&self) -> Option<String> {
        self.table_config().store_table_name
    }

    /// Physical table name used by every business SQL statement in this trait:
    /// per-table override > prefix + base.
    ///
    /// Java achieves the same via `AbstractJdbcDialect`'s `final storeTableName()`
    /// override, which the interface default methods dispatch to. Rust trait default
    /// methods cannot dispatch to a subtrait, so the resolution lives here and the
    /// aggregate trait simply inherits it.
    fn resolved_store_table_name(&self) -> String {
        match self.store_table_name_override() {
            Some(name) => name,
            None => format!("{}{}", self.store_table_prefix(), self.store_table_name()),
        }
    }

    /// DDL statements (one or more) to create the KV store table. Must be idempotent.
    fn store_create_table_ddls(&self) -> Vec<String>;

    /// UPSERT: insert a new row with `version = 1` or update an existing row `version + 1`.
    fn store_upsert(&self, namespace_path: &str, key: &str, json: &str, timestamp: i64)
        -> BoundSql;

    /// INSERT for create-only writes (`version` starts at 1). PK violation means the row
    /// already exists — the CAS path uses this to detect "key already present".
    fn store_insert(
        &self,
        namespace_path: &str,
        key: &str,
        json: &str,
        timestamp: i64,
    ) -> BoundSql {
        BoundSql::new(
            format!(
                "INSERT INTO {} (namespace_path, item_key, value_json, version, updated_at) \
                 VALUES (?, ?, ?, 1, ?)",
                self.resolved_store_table_name()
            ),
            vec![
                SqlParam::Text(namespace_path.to_string()),
                SqlParam::Text(key.to_string()),
                SqlParam::Text(json.to_string()),
                SqlParam::Int(timestamp),
            ],
        )
    }

    /// Conditional UPDATE for the CAS path. Affected-row count `1` means success.
    fn store_cas_update(
        &self,
        json: &str,
        timestamp: i64,
        namespace_path: &str,
        key: &str,
        expected_version: i64,
    ) -> BoundSql {
        BoundSql::new(
            format!(
                "UPDATE {} SET value_json = ?, version = version + 1, updated_at = ? \
                 WHERE namespace_path = ? AND item_key = ? AND version = ?",
                self.resolved_store_table_name()
            ),
            vec![
                SqlParam::Text(json.to_string()),
                SqlParam::Int(timestamp),
                SqlParam::Text(namespace_path.to_string()),
                SqlParam::Text(key.to_string()),
                SqlParam::Int(expected_version),
            ],
        )
    }

    /// Single-item SELECT. Projection: `(value_json, version)`.
    fn store_select(&self, namespace_path: &str, key: &str) -> BoundSql {
        BoundSql::new(
            format!(
                "SELECT value_json, version FROM {} WHERE namespace_path = ? AND item_key = ?",
                self.resolved_store_table_name()
            ),
            vec![
                SqlParam::Text(namespace_path.to_string()),
                SqlParam::Text(key.to_string()),
            ],
        )
    }

    /// Single-item DELETE.
    fn store_delete(&self, namespace_path: &str, key: &str) -> BoundSql {
        BoundSql::new(
            format!(
                "DELETE FROM {} WHERE namespace_path = ? AND item_key = ?",
                self.resolved_store_table_name()
            ),
            vec![
                SqlParam::Text(namespace_path.to_string()),
                SqlParam::Text(key.to_string()),
            ],
        )
    }

    /// The `LIKE` escape character used by the store queries.
    fn store_like_escape_char(&self) -> char {
        '!'
    }

    /// Legacy prefix search by `namespace_path LIKE 'prefix%'`, ordered by key with pagination.
    /// Projection: `(item_key, value_json, version)`.
    #[deprecated(note = "use `store_search_exact`; JdbcStore::search matches one exact namespace")]
    fn store_search(&self, namespace_prefix: &str, limit: usize, offset: usize) -> BoundSql {
        BoundSql::new(
            format!(
                "SELECT item_key, value_json, version FROM {} \
                 WHERE namespace_path LIKE ? ESCAPE '{}' ORDER BY item_key LIMIT ? OFFSET ?",
                self.resolved_store_table_name(),
                self.store_like_escape_char()
            ),
            vec![
                SqlParam::Text(namespace_prefix.to_string()),
                SqlParam::Int(limit as i64),
                SqlParam::Int(offset as i64),
            ],
        )
    }

    /// Search of one exact namespace, ordered by key with pagination.
    /// Projection: `(item_key, value_json, version)`.
    ///
    /// The parameter is the raw `namespace_path` value, never a `LIKE` pattern:
    /// a namespace is an exact container, so child namespaces are never returned.
    fn store_search_exact(&self, namespace_path: &str, limit: usize, offset: usize) -> BoundSql {
        BoundSql::new(
            format!(
                "SELECT item_key, value_json, version FROM {} \
                 WHERE namespace_path = ? ORDER BY item_key LIMIT ? OFFSET ?",
                self.resolved_store_table_name()
            ),
            vec![
                SqlParam::Text(namespace_path.to_string()),
                SqlParam::Int(limit as i64),
                SqlParam::Int(offset as i64),
            ],
        )
    }

    /// Escapes a literal key prefix and appends the `LIKE` wildcard.
    fn like_pattern(&self, prefix: &str) -> String {
        if prefix.is_empty() {
            return "%".to_string();
        }
        let escape = self.store_like_escape_char();
        let mut out = String::with_capacity(prefix.len() + 2);
        for ch in prefix.chars() {
            if ch == escape || ch == '%' || ch == '_' {
                out.push(escape);
            }
            out.push(ch);
        }
        out.push('%');
        out
    }

    /// Lists keys inside one namespace under a literal key prefix.
    /// Projection: `(item_key)` — the values are left unread.
    fn store_list_keys(
        &self,
        namespace_path: &str,
        key_prefix: &str,
        limit: usize,
        offset: usize,
    ) -> BoundSql {
        BoundSql::new(
            format!(
                "SELECT item_key FROM {} WHERE namespace_path = ? \
                 AND item_key LIKE ? ESCAPE '{}' ORDER BY item_key LIMIT ? OFFSET ?",
                self.resolved_store_table_name(),
                self.store_like_escape_char()
            ),
            vec![
                SqlParam::Text(namespace_path.to_string()),
                SqlParam::Text(self.like_pattern(key_prefix)),
                SqlParam::Int(limit as i64),
                SqlParam::Int(offset as i64),
            ],
        )
    }

    /// Reads the key column of a [`Self::store_list_keys`] row.
    fn store_listed_key(&self, row: &[ColumnValue]) -> Option<String> {
        row.first().and_then(|c| c.as_text()).map(str::to_string)
    }

    /// Whether the key column's type rules out a batched read, in which case the store falls
    /// back to point reads. Probed lazily; callers cache only a successful probe.
    fn store_requires_point_reads_for_batch(
        &self,
        _executor: &dyn JdbcExecutor,
    ) -> JdbcResult<bool> {
        Ok(false)
    }

    /// SQL expression binding one requested key in [`Self::store_batch_select`].
    fn store_batch_key_parameter(&self) -> &str {
        "?"
    }

    /// Batch read of `keys` in one namespace. Projection: `(item_key, value_json, version)`.
    ///
    /// The result is unordered; the store re-orders it to the requested keys itself.
    /// `keys` must not be empty: an empty `IN ()` would not be valid SQL.
    fn store_batch_select(&self, namespace_path: &str, keys: &[String]) -> BoundSql {
        debug_assert!(
            !keys.is_empty(),
            "store_batch_select requires at least one key"
        );
        let key_parameter = self.store_batch_key_parameter();
        let placeholders = vec![key_parameter; keys.len()].join(", ");
        let mut params = Vec::with_capacity(keys.len() + 1);
        params.push(SqlParam::Text(namespace_path.to_string()));
        params.extend(keys.iter().map(|key| SqlParam::Text(key.clone())));
        BoundSql::new(
            format!(
                "SELECT item_key, value_json, version FROM {} \
                 WHERE namespace_path = ? AND item_key IN ({})",
                self.resolved_store_table_name(),
                placeholders
            ),
            params,
        )
    }

    /// Reads the key column of a [`Self::store_batch_select`] row.
    fn store_batch_result_key(&self, row: &[ColumnValue]) -> Option<String> {
        row.first().and_then(|c| c.as_text()).map(str::to_string)
    }

    /// Reads the JSON payload column of a [`Self::store_batch_select`] row.
    fn store_batch_result_json(&self, row: &[ColumnValue]) -> Option<String> {
        row.get(1).and_then(|c| c.as_text()).map(str::to_string)
    }
}
