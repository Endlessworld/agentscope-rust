//! Test-only in-memory [`SqlBackend`] implementation.
//!
//! Emulates a relational backend with a real composite primary key and row-level
//! versioning so the CAS semantics of [`super::MysqlStore`] can be exercised without a
//! live database. It is compiled only under `cfg(test)`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use super::{SqlBackend, SqlParam};
use crate::error::{MysqlError, MysqlResult};

#[derive(Debug, Default)]
struct Row {
    value_json: String,
    version: i64,
    updated_at: i64,
}

/// In-memory relational backend keyed by `(namespace_path, item_key)`.
#[derive(Default)]
pub struct InMemorySqlBackend {
    rows: Mutex<HashMap<(String, String), Row>>,
    batch_rows_calls: AtomicUsize,
}

impl InMemorySqlBackend {
    fn row_key(ns_path: &str, key: &str) -> (String, String) {
        (ns_path.to_string(), key.to_string())
    }

    fn row_count(&self) -> usize {
        self.rows.lock().unwrap().len()
    }

    /// Number of [`SqlBackend::batch_rows`] statements executed so far.
    pub fn batch_rows_calls(&self) -> usize {
        self.batch_rows_calls.load(Ordering::SeqCst)
    }
}

impl SqlBackend for InMemorySqlBackend {
    fn execute_ddl(&self, _sql: &str) -> MysqlResult<()> {
        Ok(())
    }

    fn upsert(
        &self,
        _sql: &str,
        ns_path: &str,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> MysqlResult<()> {
        let mut rows = self.rows.lock().unwrap();
        let entry = rows
            .entry(Self::row_key(ns_path, key))
            .or_insert_with(Row::default);
        if entry.version == 0 {
            entry.version = 1;
        } else {
            entry.version += 1;
        }
        entry.value_json = value_json.to_string();
        entry.updated_at = now_ms;
        Ok(())
    }

    fn insert_create(
        &self,
        _sql: &str,
        ns_path: &str,
        key: &str,
        value_json: &str,
        now_ms: i64,
    ) -> MysqlResult<()> {
        let mut rows = self.rows.lock().unwrap();
        let k = Self::row_key(ns_path, key);
        if rows.contains_key(&k) {
            return Err(MysqlError::Sql(format!(
                "duplicate entry '(?, {key})' for key 'PRIMARY'"
            )));
        }
        rows.insert(
            k,
            Row {
                value_json: value_json.to_string(),
                version: 1,
                updated_at: now_ms,
            },
        );
        Ok(())
    }

    fn cas_update(
        &self,
        _sql: &str,
        value_json: &str,
        now_ms: i64,
        ns_path: &str,
        key: &str,
        expected_version: i64,
    ) -> MysqlResult<u64> {
        let mut rows = self.rows.lock().unwrap();
        match rows.get_mut(&Self::row_key(ns_path, key)) {
            Some(row) if row.version == expected_version => {
                row.value_json = value_json.to_string();
                row.version += 1;
                row.updated_at = now_ms;
                Ok(1)
            }
            _ => Ok(0),
        }
    }

    fn select(&self, _sql: &str, ns_path: &str, key: &str) -> MysqlResult<Option<(String, i64)>> {
        let rows = self.rows.lock().unwrap();
        Ok(rows
            .get(&Self::row_key(ns_path, key))
            .map(|r| (r.value_json.clone(), r.version)))
    }

    fn search(
        &self,
        _sql: &str,
        namespace_path: &str,
        limit: usize,
        offset: usize,
    ) -> MysqlResult<Vec<(String, String, i64)>> {
        let rows = self.rows.lock().unwrap();
        let mut matches: Vec<(String, String, i64)> = rows
            .iter()
            .filter(|((ns_path, _), _)| ns_path == namespace_path)
            .map(|((_, key), row)| (key.clone(), row.value_json.clone(), row.version))
            .collect();
        matches.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(matches.into_iter().skip(offset).take(limit).collect())
    }

    fn list_keys(
        &self,
        sql: &str,
        params: &[SqlParam],
        limit: usize,
        offset: usize,
    ) -> MysqlResult<Vec<Vec<u8>>> {
        let ns_path = param_text(params.first());
        // Recognise the dialects' key prefix predicate: the bytes `instr` variants bind
        // the literal prefix, the others bind a `LIKE` pattern (or, for PostgreSQL's
        // C-collation range, the literal prefix directly).
        let prefix = if sql.contains("instr(CAST(item_key AS BLOB)") {
            param_text(params.get(1))
        } else if sql.contains("INSTR(item_key, ?)") {
            param_text(params.get(2))
        } else if sql.contains("LIKE") {
            decode_like_prefix(&param_text(params.get(1)), '!')
        } else {
            param_text(params.get(1))
        };
        let rows = self.rows.lock().unwrap();
        let mut keys: Vec<String> = rows
            .iter()
            .filter(|((path, key), _)| *path == ns_path && key.starts_with(&prefix))
            .map(|((_, key), _)| key.clone())
            .collect();
        keys.sort();
        Ok(keys
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(String::into_bytes)
            .collect())
    }

    fn batch_rows(
        &self,
        _sql: &str,
        params: &[SqlParam],
    ) -> MysqlResult<Vec<(Vec<u8>, Vec<u8>, i64)>> {
        self.batch_rows_calls.fetch_add(1, Ordering::SeqCst);
        let ns_path = param_text(params.first());
        let rows = self.rows.lock().unwrap();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for key in params.iter().skip(1).map(|p| param_text(Some(p))) {
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(row) = rows.get(&(ns_path.clone(), key.clone())) {
                out.push((
                    key.into_bytes(),
                    row.value_json.clone().into_bytes(),
                    row.version,
                ));
            }
        }
        Ok(out)
    }

    fn delete(&self, _sql: &str, ns_path: &str, key: &str) -> MysqlResult<()> {
        self.rows
            .lock()
            .unwrap()
            .remove(&Self::row_key(ns_path, key));
        Ok(())
    }
}

/// Decodes one bind parameter as text (UTF-8 for binary parameters).
fn param_text(param: Option<&SqlParam>) -> String {
    match param {
        Some(SqlParam::Text(text)) => text.clone(),
        Some(SqlParam::Bytes(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        None => String::new(),
    }
}

/// Decodes a `LIKE 'prefix%' ESCAPE '!'` pattern into its literal prefix.
fn decode_like_prefix(pattern: &str, escape: char) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == escape {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else if c == '%' {
            break;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_strips_escapes_and_wildcard() {
        assert_eq!(
            decode_like_prefix("a!%b\u{1F}%", '!'),
            format!("a%b{}", '\u{1F}')
        );
    }

    #[test]
    fn insert_create_conflict_is_duplicate() {
        let b = InMemorySqlBackend::default();
        b.insert_create("", "n", "k", "{}", 0).unwrap();
        let err = b.insert_create("", "n", "k", "{}", 0).unwrap_err();
        assert!(err.is_duplicate_key());
        assert_eq!(b.row_count(), 1);
    }
}
