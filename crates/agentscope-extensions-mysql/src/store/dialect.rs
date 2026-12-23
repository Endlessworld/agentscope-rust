//! Database-specific SQL for the MySQL/JDBC store, mirroring
//! `io.agentscope.extensions.mysql.store.JdbcStoreDialect` and its vendor
//! implementations.
//!
//! Each dialect renders the SQL statements that vary between vendors:
//!
//! * [`StoreDialect::create_table_sql`] — schema bootstrap.
//! * [`StoreDialect::upsert_sql`] — unconditional write, incrementing `version` on update.
//! * [`StoreDialect::insert_sql`] — create-only insert for the CAS path when
//!   `expected_version == 0` (a primary-key conflict means the row already exists).
//! * [`StoreDialect::cas_update_sql`] — conditional update for the CAS path when
//!   `expected_version > 0` (`WHERE version = ?`).
//! * [`StoreDialect::search_exact_sql`] — exact-namespace scan over the joined namespace path.
//! * [`StoreDialect::list_keys_query`] — keys-only page query scoped to a literal key prefix.
//! * [`StoreDialect::batch_select`] — one statement reading a batch of requested keys.
//!
//! The legacy [`StoreDialect::search_sql`] prefix scan is kept for compatibility only; the
//! store itself uses the exact query. Vendors differ in how text prefixes and keys are encoded
//! (UTF-8 bytes on MySQL, a comparison collation on PostgreSQL, byte `instr` on SQLite,
//! `CAST(? AS VARCHAR)` on H2), so the key queries return their bind parameters as [`SqlParam`]
//! values the backend binds verbatim.

use std::fmt;

use agentscope_harness::filesystem::remote::store::prefix_upper_bound;

/// The ASCII unit separator (U+001F) used between namespace segments in the stored
/// `namespace_path` column. Chosen because it does not collide with printable
/// identifiers and is rare in JSON / user input.
///
/// Mirrors `JdbcStore.NS_SEPARATOR`.
pub const NS_SEPARATOR: char = '\u{1F}';

/// A bind value for the generic key-listing and batch queries.
///
/// [`SqlParam::Bytes`] lets the MySQL dialect send UTF-8 bytes so the connection charset
/// cannot replace unrepresentable characters, mirroring Java `PreparedStatement#setBytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlParam {
    /// A text bind parameter.
    Text(String),
    /// A raw byte bind parameter.
    Bytes(Vec<u8>),
}

/// A keys-only page query template (`{table}` placeholder) and its address parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListKeysQuery {
    /// SQL template; the store substitutes `{table}` and binds `limit`/`offset` last.
    pub sql: String,
    /// Address parameters in bind order.
    pub params: Vec<SqlParam>,
}

/// A batch-read query template (`{table}` placeholder) and its bind parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSelectQuery {
    /// SQL template; the store substitutes `{table}`.
    pub sql: String,
    /// Bind parameters in bind order.
    pub params: Vec<SqlParam>,
}

/// SQL rendering rules that differ between relational databases.
pub trait StoreDialect: Send + Sync + fmt::Debug {
    /// Human-readable dialect name (e.g. `"mysql"`).
    fn name(&self) -> &str;

    /// `CREATE TABLE IF NOT EXISTS` statement. Uses `{table}` for the table name.
    fn create_table_sql(&self) -> &'static str;

    /// Insert-or-update statement. Bind order:
    /// `(namespace_path, item_key, value_json, updated_at)`; `version` is set to `1`
    /// on insert and `version + 1` on update. Uses `{table}` for the table name.
    fn upsert_sql(&self) -> &'static str;

    /// Create-only insert with `version = 1`. Bind order:
    /// `(namespace_path, item_key, value_json, updated_at)`. Uses `{table}`.
    fn insert_sql(&self) -> &'static str;

    /// Conditional update used by the CAS path when `expected_version > 0`. Bind order:
    /// `(value_json, updated_at, namespace_path, item_key, expected_version)`; sets
    /// `version = version + 1`. Uses `{table}`.
    fn cas_update_sql(&self) -> &'static str;

    /// Legacy prefix search statement. Bind order: `(like_pattern, limit, offset)` and
    /// selects `(item_key, value_json, version)`. Uses `{table}`.
    #[deprecated(note = "the store searches one exact namespace via `search_exact_sql`")]
    fn search_sql(&self) -> &'static str {
        "SELECT item_key, value_json, version FROM {table} \
         WHERE namespace_path LIKE ? ESCAPE '!' \
         ORDER BY item_key ASC LIMIT ? OFFSET ?"
    }

    /// Exact-namespace search statement. Bind order: `(namespace_path, limit, offset)` and
    /// selects `(item_key, value_json, version)`. Uses `{table}`.
    ///
    /// `namespace_path` is the raw encoded namespace path, never a `LIKE` pattern: a
    /// namespace is an exact container, so child namespaces are never returned.
    fn search_exact_sql(&self) -> &'static str {
        "SELECT item_key, value_json, version FROM {table} \
         WHERE namespace_path = ? \
         ORDER BY item_key LIMIT ? OFFSET ?"
    }

    /// Single-row fetch. Bind order: `(namespace_path, item_key)`, selects
    /// `(value_json, version)`. Uses `{table}`.
    fn select_sql(&self) -> &'static str {
        "SELECT value_json, version FROM {table} \
         WHERE namespace_path = ? AND item_key = ?"
    }

    /// Delete statement. Bind order: `(namespace_path, item_key)`. Uses `{table}`.
    fn delete_sql(&self) -> &'static str {
        "DELETE FROM {table} WHERE namespace_path = ? AND item_key = ?"
    }

    /// Escape character used in the `LIKE ... ESCAPE` prefix query.
    fn like_escape_char(&self) -> char {
        '!'
    }

    /// Keys-only page query: SQL template (`{table}`) plus its address parameters.
    ///
    /// The store binds `limit` and `offset` after [`ListKeysQuery::params`]. Mirrors Java
    /// `JdbcStoreDialect#listKeysQuery`.
    fn list_keys_query(&self, namespace: &str, prefix: &str) -> ListKeysQuery {
        let escape = self.like_escape_char();
        ListKeysQuery {
            sql: format!(
                "SELECT item_key FROM {{table}} WHERE namespace_path = ? \
                 AND item_key LIKE ? ESCAPE '{}' ORDER BY item_key LIMIT ? OFFSET ?",
                escape
            ),
            params: vec![
                SqlParam::Text(namespace.to_string()),
                SqlParam::Text(list_keys_prefix_parameter(prefix, escape)),
            ],
        }
    }

    /// Decodes the raw key cell of a [`Self::list_keys_query`] or [`Self::batch_select`] row.
    fn listed_key(&self, raw: &[u8]) -> String {
        String::from_utf8_lossy(raw).into_owned()
    }

    /// Decodes the raw JSON payload cell of a [`Self::batch_select`] row.
    fn batch_result_json(&self, raw: &[u8]) -> String {
        String::from_utf8_lossy(raw).into_owned()
    }

    /// Whether a batched key read cannot preserve point-read key semantics for `table`
    /// (for example a non-text key column); when true the store falls back to point reads.
    ///
    /// The probe matches Java's hook minus the `DataSource`: this crate's dialect has no
    /// connection handle, so the portable default is `false`.
    ///
    /// Known limitation: the default assumes `item_key` compares case-sensitively (a
    /// binary/`utf8mb4_bin` column, as the shipped DDL creates). On a table whose
    /// `item_key` column uses a case-insensitive collation, the batch `IN (?)` could match
    /// keys differing only in case and return another request key's row, whereas
    /// `listed_key` still yields the stored spelling — the store's per-request key lookup
    /// then misses. `requires_point_reads_for_batch` stays `false` because probing
    /// `information_schema` would add a network round-trip per table and the shipped schema
    /// is already binary; override it when a host table is known to differ.
    fn requires_point_reads_for_batch(&self, _table: &str) -> bool {
        false
    }

    /// One statement reading `keys` inside one exact namespace.
    ///
    /// Projection: `(item_key, value_json, version)`, unordered. Callers re-order the rows
    /// by the requested keys. Keys are chunked to the statement limit upstream.
    fn batch_select(&self, namespace: &str, keys: &[String]) -> BatchSelectQuery {
        let placeholders = vec!["?"; keys.len()].join(", ");
        let mut params = Vec::with_capacity(keys.len() + 1);
        params.push(SqlParam::Text(namespace.to_string()));
        params.extend(keys.iter().map(|key| SqlParam::Text(key.clone())));
        BatchSelectQuery {
            sql: format!(
                "SELECT item_key, value_json, version FROM {{table}} \
                 WHERE namespace_path = ? AND item_key IN ({placeholders})"
            ),
            params,
        }
    }

    /// Quotes `table` for this vendor.
    ///
    /// MySQL only accepts a table name containing `-` when it is backtick-quoted (and Java
    /// allows such names), so the MySQL dialect quotes **every** table name. The other
    /// dialects keep the bare name: their quoting rules are not exercised by this crate.
    fn quote_table(&self, table: &str) -> String {
        table.to_string()
    }

    /// Renders a dialect SQL template, substituting `{table}` with the table name and
    /// wrapping the placeholder-style bind markers for the target driver (kept as `?`).
    fn render(&self, template: &str, table: &str) -> String {
        template.replace("{table}", &self.quote_table(table))
    }
}

/// MySQL / MariaDB dialect, mirroring `MysqlJdbcStoreDialect`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MysqlStoreDialect;

impl StoreDialect for MysqlStoreDialect {
    fn name(&self) -> &str {
        "mysql"
    }

    fn quote_table(&self, table: &str) -> String {
        crate::identifier::quote_identifier(table)
    }

    fn create_table_sql(&self) -> &'static str {
        // Keep the composite primary key under InnoDB's utf8mb4 3072-byte limit
        // ((512 + 255) * 4 = 3068 bytes, still under 3072).
        //
        // The key columns pin a binary collation: `DEFAULT CHARSET=utf8mb4` without an
        // explicit `COLLATE` resolves to the charset default, which is case-insensitive
        // (`utf8mb4_0900_ai_ci` on MySQL 8.0+, `utf8mb4_general_ci` on 5.7 and MariaDB).
        // Two keys differing only in letter case then collide on the primary key, so
        // `put(ns, "README.md", a)` followed by `put(ns, "readme.md", b)` silently
        // overwrites `a`. Payload columns keep the table default (Java 2349533a1, #3288).
        "CREATE TABLE IF NOT EXISTS {table} (\
           namespace_path VARCHAR(512) COLLATE utf8mb4_bin NOT NULL,\
           item_key       VARCHAR(255) COLLATE utf8mb4_bin NOT NULL,\
           value_json     LONGTEXT     NOT NULL,\
           version        BIGINT       NOT NULL,\
           updated_at     BIGINT       NOT NULL,\
           PRIMARY KEY (namespace_path, item_key)\
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
    }

    fn upsert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?) \
         ON DUPLICATE KEY UPDATE \
           value_json = VALUES(value_json), \
           version    = version + 1, \
           updated_at = VALUES(updated_at)"
    }

    fn insert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?)"
    }

    fn cas_update_sql(&self) -> &'static str {
        "UPDATE {table} SET value_json = ?, version = version + 1, updated_at = ? \
         WHERE namespace_path = ? AND item_key = ? AND version = ?"
    }

    fn list_keys_query(&self, namespace: &str, prefix: &str) -> ListKeysQuery {
        // Pass UTF-8 bytes so the connection charset cannot replace unrepresentable
        // characters, and project the key binary so `character_set_results` cannot drop any.
        let escape = self.like_escape_char();
        ListKeysQuery {
            sql: format!(
                "SELECT {} FROM {{table}} WHERE namespace_path = {} \
                 AND item_key LIKE {} COLLATE utf8mb4_bin ESCAPE '{}' \
                 ORDER BY item_key LIMIT ? OFFSET ?",
                mysql_utf8_projection("item_key"),
                mysql_utf8_text("?"),
                mysql_utf8_text("?"),
                escape,
            ),
            params: vec![
                SqlParam::Bytes(namespace.as_bytes().to_vec()),
                SqlParam::Bytes(list_keys_prefix_parameter(prefix, escape).into_bytes()),
            ],
        }
    }

    fn batch_select(&self, namespace: &str, keys: &[String]) -> BatchSelectQuery {
        let placeholders = vec![mysql_utf8_comparison_value("?"); keys.len()].join(", ");
        let mut params = Vec::with_capacity(keys.len() + 1);
        params.push(SqlParam::Bytes(namespace.as_bytes().to_vec()));
        params.extend(
            keys.iter()
                .map(|key| SqlParam::Bytes(key.as_bytes().to_vec())),
        );
        BatchSelectQuery {
            sql: format!(
                "SELECT {}, {}, version FROM {{table}} \
                 WHERE namespace_path = {} AND item_key IN ({placeholders})",
                mysql_utf8_projection("item_key"),
                mysql_utf8_projection("value_json"),
                mysql_utf8_comparison_value("?"),
            ),
            params,
        }
    }
}

/// `CAST(CONVERT(col USING utf8mb4) AS BINARY)` — binary projection so
/// `character_set_results` cannot drop characters. Mirrors Java `utf8Projection`.
fn mysql_utf8_projection(column: &str) -> String {
    format!("CAST(CONVERT({column} USING utf8mb4) AS BINARY)")
}

/// `CONVERT(CAST(expr AS BINARY) USING utf8mb4)` — client bytes decoded as UTF-8.
/// Mirrors Java `utf8Text`.
fn mysql_utf8_text(expression: &str) -> String {
    format!("CONVERT(CAST({expression} AS BINARY) USING utf8mb4)")
}

/// `JSON_UNQUOTE(JSON_QUOTE(...))` around [`mysql_utf8_text`] so the indexed column's
/// collation wins, including for legacy columns. Mirrors Java `utf8ComparisonValue`.
fn mysql_utf8_comparison_value(expression: &str) -> String {
    format!("JSON_UNQUOTE(JSON_QUOTE({}))", mysql_utf8_text(expression))
}

/// PostgreSQL dialect, mirroring `PostgresJdbcStoreDialect`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PostgresStoreDialect;

impl StoreDialect for PostgresStoreDialect {
    fn name(&self) -> &str {
        "postgresql"
    }

    fn create_table_sql(&self) -> &'static str {
        "CREATE TABLE IF NOT EXISTS {table} (\
           namespace_path VARCHAR(2048) NOT NULL,\
           item_key       VARCHAR(255) NOT NULL,\
           value_json     TEXT         NOT NULL,\
           version        BIGINT       NOT NULL,\
           updated_at     BIGINT       NOT NULL,\
           PRIMARY KEY (namespace_path, item_key)\
         )"
    }

    fn upsert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?) \
         ON CONFLICT (namespace_path, item_key) DO UPDATE \
           SET value_json = EXCLUDED.value_json, \
               version    = {table}.version + 1, \
               updated_at = EXCLUDED.updated_at"
    }

    fn insert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?)"
    }

    fn cas_update_sql(&self) -> &'static str {
        "UPDATE {table} SET value_json = ?, version = version + 1, updated_at = ? \
         WHERE namespace_path = ? AND item_key = ? AND version = ?"
    }

    fn list_keys_query(&self, namespace: &str, prefix: &str) -> ListKeysQuery {
        const PREFIX_KEY: &str = "item_key::text COLLATE pg_catalog.\"C\"";
        const SELECT: &str = "SELECT item_key FROM {table} WHERE namespace_path = ?";
        const PAGE: &str = " ORDER BY item_key LIMIT ? OFFSET ?";
        if prefix.is_empty() {
            return ListKeysQuery {
                sql: format!("{SELECT}{PAGE}"),
                params: vec![SqlParam::Text(namespace.to_string())],
            };
        }
        // The C-collation range keeps the prefix literal without needing LIKE escaping; an
        // exclusive upper bound exists for every prefix that does not end in `char::MAX`.
        if let Some(upper) = prefix_upper_bound(prefix) {
            return ListKeysQuery {
                sql: format!("{SELECT} AND {PREFIX_KEY} >= ? AND {PREFIX_KEY} < ?{PAGE}"),
                params: vec![
                    SqlParam::Text(namespace.to_string()),
                    SqlParam::Text(prefix.to_string()),
                    SqlParam::Text(upper),
                ],
            };
        }
        ListKeysQuery {
            sql: format!(
                "{SELECT} AND {PREFIX_KEY} LIKE ? ESCAPE '{}'{PAGE}",
                self.like_escape_char()
            ),
            params: vec![
                SqlParam::Text(namespace.to_string()),
                SqlParam::Text(list_keys_prefix_parameter(prefix, self.like_escape_char())),
            ],
        }
    }
}

/// SQLite dialect, mirroring `SqliteJdbcStoreDialect`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SqliteStoreDialect;

impl StoreDialect for SqliteStoreDialect {
    fn name(&self) -> &str {
        "sqlite"
    }

    fn create_table_sql(&self) -> &'static str {
        "CREATE TABLE IF NOT EXISTS {table} (\
           namespace_path TEXT    NOT NULL,\
           item_key       TEXT    NOT NULL,\
           value_json     TEXT    NOT NULL,\
           version        INTEGER NOT NULL,\
           updated_at     INTEGER NOT NULL,\
           PRIMARY KEY (namespace_path, item_key)\
         )"
    }

    fn upsert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?) \
         ON CONFLICT (namespace_path, item_key) DO UPDATE \
           SET value_json = excluded.value_json, \
               version    = {table}.version + 1, \
               updated_at = excluded.updated_at"
    }

    fn insert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?)"
    }

    fn cas_update_sql(&self) -> &'static str {
        "UPDATE {table} SET value_json = ?, version = version + 1, updated_at = ? \
         WHERE namespace_path = ? AND item_key = ? AND version = ?"
    }

    fn list_keys_query(&self, namespace: &str, prefix: &str) -> ListKeysQuery {
        const SELECT: &str = "SELECT item_key FROM {table} WHERE namespace_path = ?";
        const PAGE: &str = " ORDER BY item_key LIMIT ? OFFSET ?";
        if prefix.is_empty() {
            return ListKeysQuery {
                sql: format!("{SELECT}{PAGE}"),
                params: vec![SqlParam::Text(namespace.to_string())],
            };
        }
        // SQLite's LIKE folds ASCII case; comparing the prefix bytes keeps it literal.
        ListKeysQuery {
            sql: format!("{SELECT} AND instr(CAST(item_key AS BLOB), CAST(? AS BLOB)) = 1{PAGE}"),
            params: vec![
                SqlParam::Text(namespace.to_string()),
                SqlParam::Bytes(prefix.as_bytes().to_vec()),
            ],
        }
    }
}

/// H2 dialect, mirroring `H2JdbcStoreDialect`.
#[derive(Debug, Clone, Copy, Default)]
pub struct H2StoreDialect;

impl StoreDialect for H2StoreDialect {
    fn name(&self) -> &str {
        "h2"
    }

    fn create_table_sql(&self) -> &'static str {
        "CREATE TABLE IF NOT EXISTS {table} (\
           namespace_path VARCHAR(2048) NOT NULL,\
           item_key       VARCHAR(255) NOT NULL,\
           value_json     CLOB         NOT NULL,\
           version        BIGINT       NOT NULL,\
           updated_at     BIGINT       NOT NULL,\
           PRIMARY KEY (namespace_path, item_key)\
         )"
    }

    fn upsert_sql(&self) -> &'static str {
        "MERGE INTO {table} AS t \
         USING (VALUES (?, ?, ?, 1, ?)) AS s(namespace_path, item_key, value_json, version, updated_at) \
         ON t.namespace_path = s.namespace_path AND t.item_key = s.item_key \
         WHEN MATCHED THEN UPDATE SET \
           t.value_json = s.value_json, t.version = t.version + 1, t.updated_at = s.updated_at \
         WHEN NOT MATCHED THEN INSERT (namespace_path, item_key, value_json, version, updated_at) \
           VALUES (s.namespace_path, s.item_key, s.value_json, s.version, s.updated_at)"
    }

    fn insert_sql(&self) -> &'static str {
        "INSERT INTO {table} (namespace_path, item_key, value_json, version, updated_at) \
         VALUES (?, ?, ?, 1, ?)"
    }

    fn cas_update_sql(&self) -> &'static str {
        "UPDATE {table} SET value_json = ?, version = version + 1, updated_at = ? \
         WHERE namespace_path = ? AND item_key = ? AND version = ?"
    }

    fn list_keys_query(&self, namespace: &str, prefix: &str) -> ListKeysQuery {
        let escape = self.like_escape_char();
        ListKeysQuery {
            sql: format!(
                "SELECT item_key FROM {{table}} WHERE namespace_path = ? \
                 AND item_key LIKE ? ESCAPE '{}' AND INSTR(item_key, ?) = 1 \
                 ORDER BY item_key LIMIT ? OFFSET ?",
                escape
            ),
            params: vec![
                SqlParam::Text(namespace.to_string()),
                SqlParam::Text(list_keys_prefix_parameter(prefix, escape)),
                SqlParam::Text(prefix.to_string()),
            ],
        }
    }

    /// H2 needs an explicit type on the request-side key parameter.
    fn batch_select(&self, namespace: &str, keys: &[String]) -> BatchSelectQuery {
        let placeholders = vec!["CAST(? AS VARCHAR)"; keys.len()].join(", ");
        let mut params = Vec::with_capacity(keys.len() + 1);
        params.push(SqlParam::Text(namespace.to_string()));
        params.extend(keys.iter().map(|key| SqlParam::Text(key.clone())));
        BatchSelectQuery {
            sql: format!(
                "SELECT item_key, value_json, version FROM {{table}} \
                 WHERE namespace_path = ? AND item_key IN ({placeholders})"
            ),
            params,
        }
    }
}

/// Joins namespace segments with [`NS_SEPARATOR`], always trailing the result with one so
/// prefix queries can distinguish `"a/b"` from `"a/bc"`.
///
/// Mirrors `JdbcStore.namespacePath`.
pub fn namespace_path(namespace: &[String]) -> Result<String, MysqlError> {
    let mut sb = String::new();
    for segment in namespace {
        if segment.contains(NS_SEPARATOR) {
            return Err(MysqlError::InvalidArgument(format!(
                "namespace segment must not contain the unit separator (0x1F): {segment:?}"
            )));
        }
        sb.push_str(segment);
        sb.push(NS_SEPARATOR);
    }
    Ok(sb)
}

/// Builds a `LIKE` prefix pattern for the given namespace, escaping the dialect's escape
/// character along with `%` and `_`. Mirrors `JdbcStore.likePrefixPattern`.
pub fn like_prefix_pattern(namespace: &[String], escape: char) -> Result<String, MysqlError> {
    let path = namespace_path(namespace)?;
    Ok(list_keys_prefix_parameter(&path, escape))
}

/// Escapes a literal key prefix for a `LIKE` predicate and appends the `%` wildcard.
/// Mirrors `JdbcStoreDialect#listKeysPrefixParameter`.
pub fn list_keys_prefix_parameter(prefix: &str, escape: char) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 1);
    for ch in prefix.chars() {
        if ch == escape || ch == '%' || ch == '_' {
            pattern.push(escape);
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

/// Validates that a key is non-empty. Mirrors `JdbcStore.validateKey`.
pub fn validate_key(key: &str) -> Result<(), MysqlError> {
    if key.is_empty() {
        return Err(MysqlError::InvalidArgument(
            "key must not be null or empty".into(),
        ));
    }
    Ok(())
}

use crate::error::MysqlError;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_path_trails_separator() {
        let ns = vec!["a".to_string(), "b".to_string()];
        let path = namespace_path(&ns).unwrap();
        assert_eq!(path, format!("a{NS_SEPARATOR}b{NS_SEPARATOR}"));
    }

    #[test]
    fn namespace_path_rejects_separator() {
        let ns = vec![format!("a{NS_SEPARATOR}b")];
        assert!(namespace_path(&ns).is_err());
    }

    #[test]
    fn like_prefix_escapes_wildcards() {
        let ns = vec!["a%b".to_string()];
        let pat = like_prefix_pattern(&ns, '!').unwrap();
        assert_eq!(pat, format!("a!%b{NS_SEPARATOR}%"));
    }

    #[test]
    fn mysql_dialect_renders_table() {
        let sql = MysqlStoreDialect.render(MysqlStoreDialect.cas_update_sql(), "agentscope_store");
        assert!(sql.contains("agentscope_store"));
        assert!(sql.contains("version = version + 1"));
    }

    #[test]
    fn all_dialects_render_without_placeholder() {
        for d in [
            &MysqlStoreDialect as &dyn StoreDialect,
            &PostgresStoreDialect,
            &SqliteStoreDialect,
            &H2StoreDialect,
        ] {
            for tmpl in [
                d.create_table_sql(),
                d.upsert_sql(),
                d.insert_sql(),
                d.cas_update_sql(),
            ] {
                let rendered = d.render(tmpl, "t");
                assert!(
                    !rendered.contains("{table}"),
                    "dialect {} left placeholder",
                    d.name()
                );
            }
        }
    }

    #[test]
    fn validate_key_rejects_empty() {
        assert!(validate_key("").is_err());
        assert!(validate_key("k").is_ok());
    }

    // Java: DialectSqlTests#mysqlKeyColumnsUseBinaryCollation
    #[test]
    fn mysql_key_columns_use_binary_collation() {
        let ddl = MysqlStoreDialect.create_table_sql();
        assert!(ddl.contains("namespace_path VARCHAR(512) COLLATE utf8mb4_bin NOT NULL"));
        assert!(ddl.contains("item_key       VARCHAR(255) COLLATE utf8mb4_bin NOT NULL"));
        // Only the two key columns pin the collation; the payload column keeps the default.
        assert_eq!(ddl.matches("COLLATE utf8mb4_bin").count(), 2);
        assert!(ddl.contains("value_json     LONGTEXT     NOT NULL"));
        assert!(!ddl.contains("value_json     LONGTEXT     COLLATE"));
    }

    // Java: DialectSqlTests#mysqlPayloadColumnsKeepDefaultCollation — PostgreSQL, H2 and
    // SQLite already compare these columns case-sensitively, so no COLLATE clause leaks in.
    #[test]
    fn non_mysql_dialects_have_no_collation_clause() {
        for d in [
            &PostgresStoreDialect as &dyn StoreDialect,
            &SqliteStoreDialect,
            &H2StoreDialect,
        ] {
            assert!(
                !d.create_table_sql().contains("COLLATE"),
                "dialect {} leaked a collation clause",
                d.name()
            );
        }
    }

    /// `namespace_path` lengths follow each vendor class: MySQL is capped at 512 because the
    /// composite primary key must stay under InnoDB's 3072-byte utf8mb4 limit, while
    /// PostgreSQL and H2 use 2048 exactly like the Java dialects (SQLite has no limit).
    #[test]
    fn namespace_path_length_matches_each_java_dialect() {
        let ddl_of = |d: &dyn StoreDialect| d.create_table_sql().to_string();
        assert!(ddl_of(&MysqlStoreDialect).contains("namespace_path VARCHAR(512)"));
        assert!(ddl_of(&PostgresStoreDialect).contains("namespace_path VARCHAR(2048)"));
        assert!(ddl_of(&H2StoreDialect).contains("namespace_path VARCHAR(2048)"));
        assert!(ddl_of(&SqliteStoreDialect).contains("namespace_path TEXT"));
    }

    /// Minimal dialect that keeps every default method, to exercise the portable queries.
    #[derive(Debug)]
    struct PortableView;

    impl StoreDialect for PortableView {
        fn name(&self) -> &str {
            "portable"
        }

        fn create_table_sql(&self) -> &'static str {
            ""
        }

        fn upsert_sql(&self) -> &'static str {
            ""
        }

        fn insert_sql(&self) -> &'static str {
            ""
        }

        fn cas_update_sql(&self) -> &'static str {
            ""
        }
    }

    #[test]
    fn search_exact_matches_one_namespace_without_a_like_pattern() {
        for d in [
            &MysqlStoreDialect as &dyn StoreDialect,
            &PostgresStoreDialect,
            &SqliteStoreDialect,
            &H2StoreDialect,
        ] {
            assert_eq!(
                d.search_exact_sql(),
                "SELECT item_key, value_json, version FROM {table} \
                 WHERE namespace_path = ? ORDER BY item_key LIMIT ? OFFSET ?",
                "dialect {}",
                d.name()
            );
        }
    }

    #[test]
    fn default_list_keys_escapes_the_literal_prefix() {
        let query = PortableView.list_keys_query("ns\u{1F}", "/a_b%c!");
        assert_eq!(
            query.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             AND item_key LIKE ? ESCAPE '!' ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(
            query.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Text("/a!_b!%c!!%".to_string()),
            ]
        );
    }

    #[test]
    fn default_batch_select_reads_requested_keys_with_in() {
        let keys = vec!["a".to_string(), "b".to_string()];
        let query = PortableView.batch_select("ns\u{1F}", &keys);
        assert_eq!(
            query.sql,
            "SELECT item_key, value_json, version FROM {table} \
             WHERE namespace_path = ? AND item_key IN (?, ?)"
        );
        assert_eq!(
            query.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Text("a".to_string()),
                SqlParam::Text("b".to_string()),
            ]
        );
    }

    #[test]
    fn mysql_key_queries_use_byte_level_sql_and_parameters() {
        let query = MysqlStoreDialect.list_keys_query("ns\u{1F}", "a%b");
        assert!(
            query
                .sql
                .starts_with("SELECT CAST(CONVERT(item_key USING utf8mb4) AS BINARY) FROM {table}"),
            "{}",
            query.sql
        );
        assert!(query
            .sql
            .contains("WHERE namespace_path = CONVERT(CAST(? AS BINARY) USING utf8mb4)"));
        assert!(query.sql.contains(
            "AND item_key LIKE CONVERT(CAST(? AS BINARY) USING utf8mb4) COLLATE utf8mb4_bin ESCAPE '!'"
        ));
        assert!(query.sql.ends_with("ORDER BY item_key LIMIT ? OFFSET ?"));
        assert_eq!(
            query.params,
            vec![
                SqlParam::Bytes(b"ns\x1F".to_vec()),
                SqlParam::Bytes(b"a!%b%".to_vec()),
            ]
        );

        let keys = vec!["a".to_string(), "b".to_string()];
        let batch = MysqlStoreDialect.batch_select("ns\u{1F}", &keys);
        let comparison = "JSON_UNQUOTE(JSON_QUOTE(CONVERT(CAST(? AS BINARY) USING utf8mb4)))";
        assert!(batch.sql.contains(
            "SELECT CAST(CONVERT(item_key USING utf8mb4) AS BINARY), \
             CAST(CONVERT(value_json USING utf8mb4) AS BINARY), version FROM {table}"
        ));
        assert!(batch
            .sql
            .contains(&format!("WHERE namespace_path = {comparison}")));
        assert!(batch
            .sql
            .contains(&format!("AND item_key IN ({comparison}, {comparison})")));
        assert_eq!(
            batch.params,
            vec![
                SqlParam::Bytes(b"ns\x1F".to_vec()),
                SqlParam::Bytes(b"a".to_vec()),
                SqlParam::Bytes(b"b".to_vec()),
            ]
        );
    }

    #[test]
    fn postgres_list_keys_prefers_the_c_range_and_falls_back_to_like() {
        let range = PostgresStoreDialect.list_keys_query("ns\u{1F}", "/notes/");
        assert_eq!(
            range.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             AND item_key::text COLLATE pg_catalog.\"C\" >= ? \
             AND item_key::text COLLATE pg_catalog.\"C\" < ? \
             ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(
            range.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Text("/notes/".to_string()),
                SqlParam::Text("/notes0".to_string()),
            ]
        );

        let plain = PostgresStoreDialect.list_keys_query("ns\u{1F}", "");
        assert_eq!(
            plain.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(plain.params, vec![SqlParam::Text("ns\u{1F}".to_string())]);

        let max = "\u{10FFFF}";
        let like = PostgresStoreDialect.list_keys_query("ns\u{1F}", max);
        assert_eq!(
            like.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             AND item_key::text COLLATE pg_catalog.\"C\" LIKE ? ESCAPE '!' \
             ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(
            like.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Text(format!("{max}%")),
            ]
        );
    }

    #[test]
    fn sqlite_list_keys_compares_prefix_bytes_with_instr() {
        let query = SqliteStoreDialect.list_keys_query("ns\u{1F}", "/notes/");
        assert_eq!(
            query.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             AND instr(CAST(item_key AS BLOB), CAST(? AS BLOB)) = 1 \
             ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(
            query.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Bytes(b"/notes/".to_vec()),
            ]
        );

        let empty = SqliteStoreDialect.list_keys_query("ns\u{1F}", "");
        assert_eq!(
            empty.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(empty.params, vec![SqlParam::Text("ns\u{1F}".to_string())]);
    }

    #[test]
    fn h2_list_keys_and_batch_cast_parameters() {
        let query = H2StoreDialect.list_keys_query("ns\u{1F}", "a_b");
        assert_eq!(
            query.sql,
            "SELECT item_key FROM {table} WHERE namespace_path = ? \
             AND item_key LIKE ? ESCAPE '!' AND INSTR(item_key, ?) = 1 \
             ORDER BY item_key LIMIT ? OFFSET ?"
        );
        assert_eq!(
            query.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Text("a!_b%".to_string()),
                SqlParam::Text("a_b".to_string()),
            ]
        );

        let keys = vec!["a".to_string(), "b".to_string()];
        let batch = H2StoreDialect.batch_select("ns\u{1F}", &keys);
        assert_eq!(
            batch.sql,
            "SELECT item_key, value_json, version FROM {table} \
             WHERE namespace_path = ? \
             AND item_key IN (CAST(? AS VARCHAR), CAST(? AS VARCHAR))"
        );
        assert_eq!(
            batch.params,
            vec![
                SqlParam::Text("ns\u{1F}".to_string()),
                SqlParam::Text("a".to_string()),
                SqlParam::Text("b".to_string()),
            ]
        );
    }

    #[test]
    fn requires_point_reads_for_batch_defaults_to_false() {
        for d in [
            &MysqlStoreDialect as &dyn StoreDialect,
            &PostgresStoreDialect,
            &SqliteStoreDialect,
            &H2StoreDialect,
            &PortableView,
        ] {
            assert!(!d.requires_point_reads_for_batch("agentscope_store"));
        }
    }
}
