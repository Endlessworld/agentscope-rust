//! An in-memory *simulator* of the subset of PostgreSQL SQL used by this crate.
//!
//! This client exists so the crate's stores can be unit-tested without a live
//! database. It recognises the exact statement shapes emitted by [`crate::store`],
//! [`crate::state`], and [`crate::snapshot`] (dispatched on a normalised form of the
//! SQL text) and simulates table state in `HashMap`s, including `ON CONFLICT`
//! upserts, conditional CAS updates, exact-namespace search, prefix key listing, batch
//! reads, advisory locks and write transactions (`execute_in_transaction` rolls the tables
//! back on failure).
//!
//! Advisory locks are served **per session** ([`MemoryLockSession`]), never from the shared
//! connection: PostgreSQL scopes such locks to the session that took them, so a fake that
//! answered them on a shared client would happily "grant" the same lock to two leases and
//! hide a real mutual-exclusion bug.
//!
//! It is intentionally **not** a general SQL engine; it only implements the
//! behaviour the crate depends on.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::client::{
    Cell, PostgresClient, PostgresLockSession, QueryOutcome, Row, SqlStatement, SqlValue,
};
use crate::error::{PgResult, PostgresError};

/// A row in the session-state table.
#[derive(Debug, Clone)]
struct SessionRow {
    state_data: String,
    version: i64,
    created_at: i64,
    updated_at: i64,
}

/// A row in the KV store table.
#[derive(Debug, Clone)]
struct StoreRow {
    value_json: String,
    version: i64,
    updated_at: i64,
}

#[derive(Debug, Default, Clone)]
struct Tables {
    /// (session_id, state_key, item_index) -> row
    sessions: HashMap<(String, String, i32), SessionRow>,
    /// (namespace_path, item_key) -> row
    store: HashMap<(String, String), StoreRow>,
    /// snapshot_id -> data
    snapshots: HashMap<String, Vec<u8>>,
    /// Advisory locks held, keyed by lock name.
    ///
    /// PostgreSQL gives a lock key to exactly one *session* at a time, and that session may
    /// re-enter it (`pg_try_advisory_lock` succeeds again, `pg_advisory_unlock` only drops
    /// one level). `depth` models that nesting.
    advisory_locks: HashMap<i64, LockHeld>,
    /// Schemas created via `CREATE SCHEMA IF NOT EXISTS "x"`.
    schemas: HashSet<String>,
    /// Unqualified names of tables created via `CREATE TABLE IF NOT EXISTS`.
    created_tables: HashSet<String>,
    /// Every DDL statement observed through `execute_batch`, in order.
    ddl_statements: Vec<String>,
}

/// The session currently owning an advisory lock, plus its re-entrancy depth.
#[derive(Debug, Clone)]
struct LockHeld {
    session: String,
    depth: u32,
}

/// In-memory [`PostgresClient`] used for tests.
#[derive(Debug, Clone, Default)]
pub struct MemoryClient {
    tables: Arc<Mutex<Tables>>,
    /// Test hook: the number of successful queries left before one is made to fail
    /// (`Some(0)` fails the very next query). Kept outside [`Tables`] so a simulated
    /// `ROLLBACK` does not re-arm it.
    fail_queries: Arc<Mutex<Option<usize>>>,
    /// Number of queries issued through [`PostgresClient::query`] (including failed ones).
    /// Lets tests pin *where* an injected failure happened instead of relying on luck.
    queries: Arc<AtomicUsize>,
}

impl MemoryClient {
    pub fn new() -> Self {
        Self {
            tables: Arc::new(Mutex::new(Tables::default())),
            fail_queries: Arc::new(Mutex::new(None)),
            queries: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Creates a *separate* client over the *same* tables (simulating a second database
    /// user / JVM): useful for CAS and lock concurrency tests.
    ///
    /// Advisory locks are **not** shared through this token: each lease opens its own
    /// session via [`PostgresClient::open_lock_session`], exactly like a real connection.
    pub fn fork(&self) -> Self {
        Self {
            tables: Arc::clone(&self.tables),
            fail_queries: Arc::new(Mutex::new(None)),
            queries: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Test hook: makes the `n`-th query from now on fail (`n = 0` fails the next one).
    ///
    /// Used to prove that a multi-statement write routed through
    /// [`PostgresClient::execute_in_transaction`] leaves no partial rows behind.
    pub fn fail_query_after(&self, n: usize) {
        *self.fail_queries.lock().unwrap() = Some(n);
    }

    /// How many queries have been issued so far (test hook).
    pub fn query_count(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }

    fn should_fail(&self) -> bool {
        let mut remaining = self.fail_queries.lock().unwrap();
        match *remaining {
            Some(0) => {
                *remaining = None;
                true
            }
            Some(n) => {
                *remaining = Some(n - 1);
                false
            }
            None => false,
        }
    }

    /// Returns the number of rows in the session table.
    pub fn session_row_count(&self) -> usize {
        self.tables.lock().unwrap().sessions.len()
    }

    /// Seeds a session-state row at an explicit version.
    ///
    /// Exists so tests can reproduce rows back-filled by an older `ALTER TABLE ... DEFAULT 0`
    /// migration, which the normal write paths never produce (they always start at 1).
    pub fn seed_session_row(
        &self,
        session_id: &str,
        state_key: &str,
        item_index: i32,
        state_data: &str,
        version: i64,
    ) {
        self.tables.lock().unwrap().sessions.insert(
            (session_id.to_string(), state_key.to_string(), item_index),
            SessionRow {
                state_data: state_data.to_string(),
                version,
                created_at: 0,
                updated_at: 0,
            },
        );
    }

    /// Returns the number of rows in the KV store table.
    pub fn store_row_count(&self) -> usize {
        self.tables.lock().unwrap().store.len()
    }

    /// Returns the number of snapshot rows currently stored.
    pub fn snapshot_row_count(&self) -> usize {
        self.tables.lock().unwrap().snapshots.len()
    }

    /// Returns the number of advisory locks currently held.
    pub fn advisory_lock_count(&self) -> usize {
        self.tables.lock().unwrap().advisory_locks.len()
    }

    /// Whether the given schema was created via `CREATE SCHEMA IF NOT EXISTS`.
    pub fn has_schema(&self, schema: &str) -> bool {
        self.tables.lock().unwrap().schemas.contains(schema)
    }

    /// Whether a table with the given unqualified name was created.
    pub fn has_table(&self, table: &str) -> bool {
        self.tables
            .lock()
            .unwrap()
            .created_tables
            .contains(&table.to_lowercase())
    }

    /// Whether the default session-state table was created via `CREATE TABLE IF NOT EXISTS`.
    pub fn session_table_initialized(&self) -> bool {
        self.has_table("agentscope_sessions")
    }

    /// Every DDL statement observed through [`PostgresClient::execute_batch`], in order.
    pub fn ddl_statements(&self) -> Vec<String> {
        self.tables.lock().unwrap().ddl_statements.clone()
    }

    fn normalize(sql: &str) -> String {
        // Collapse whitespace, uppercase, and drop identifier quotes so that
        // schema-qualified names (`"agentscope"."agentscope_sessions"`) normalise to
        // `AGENTSCOPE.AGENTSCOPE_SESSIONS` and can be matched by column signature.
        sql.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_uppercase()
            .replace('"', "")
    }

    fn param<'a>(params: &'a [SqlValue], idx: usize) -> &'a SqlValue {
        params.get(idx).unwrap_or(&SqlValue::Null)
    }

    fn text_of(params: &[SqlValue], idx: usize) -> String {
        match Self::param(params, idx) {
            SqlValue::Text(s) => s.clone(),
            other => format!("{other:?}"),
        }
    }

    fn i64_of(params: &[SqlValue], idx: usize) -> i64 {
        match Self::param(params, idx) {
            SqlValue::BigInt(v) => *v,
            SqlValue::Int(v) => *v as i64,
            _ => 0,
        }
    }

    fn i32_of(params: &[SqlValue], idx: usize) -> i32 {
        match Self::param(params, idx) {
            SqlValue::Int(v) => *v,
            SqlValue::BigInt(v) => *v as i32,
            _ => 0,
        }
    }

    fn like_escape_match(value: &str, pattern: &str) -> bool {
        // Pattern supports `!` escaping of `!`, `%`, `_`, and a trailing `%` wildcard.
        let pat: Vec<char> = pattern.chars().collect();
        let val: Vec<char> = value.chars().collect();
        Self::like_match_from(&pat, 0, &val, 0)
    }

    fn like_match_from(pat: &[char], mut pi: usize, val: &[char], mut vi: usize) -> bool {
        while pi < pat.len() {
            match pat[pi] {
                '!' => {
                    // Escaped literal next char.
                    pi += 1;
                    if pi >= pat.len() {
                        return false;
                    }
                    let lit = pat[pi];
                    if vi >= val.len() || val[vi] != lit {
                        return false;
                    }
                    vi += 1;
                    pi += 1;
                }
                '%' => {
                    // Match zero or more chars (greedy, backtrack).
                    let rest = &pat[pi + 1..];
                    for skip in vi..=val.len() {
                        if Self::like_match_from(rest, 0, val, skip) {
                            return true;
                        }
                    }
                    return false;
                }
                '_' => {
                    if vi >= val.len() {
                        return false;
                    }
                    vi += 1;
                    pi += 1;
                }
                c => {
                    if vi >= val.len() || val[vi] != c {
                        return false;
                    }
                    vi += 1;
                    pi += 1;
                }
            }
        }
        vi == val.len()
    }
}

impl PostgresClient for MemoryClient {
    fn query(&self, sql: &str, params: &[SqlValue]) -> PgResult<QueryOutcome> {
        self.queries.fetch_add(1, Ordering::SeqCst);
        if self.should_fail() {
            return Err(PostgresError::Query(
                "MemoryClient: injected query failure (test hook)".into(),
            ));
        }
        let n = Self::normalize(sql);
        let mut t = self.tables.lock().unwrap();

        // ---- advisory locks ----
        // Advisory locks belong to a *session*, so they can only be served by a dedicated
        // lock session ([`PostgresClient::open_lock_session`]). Answering them on the shared
        // connection would report success to several logical leases at once — i.e. a fake
        // distributed lock — so this is an explicit error instead.
        if n.starts_with("SELECT PG_TRY_ADVISORY_LOCK")
            || n.starts_with("SELECT PG_ADVISORY_UNLOCK")
        {
            return Err(PostgresError::DriverUnavailable(
                "advisory locks must be taken on a dedicated session (open_lock_session)".into(),
            ));
        }

        // ---- session state: upsert (save / save_hash) ----
        // Dispatched by the `session_id` column so schema qualification / custom table
        // names don't defeat recognition.
        if n.starts_with("INSERT INTO") && n.contains("SESSION_ID") {
            let session_id = Self::text_of(params, 0);
            let key = Self::text_of(params, 1);
            let index = Self::i32_of(params, 2);
            let data = Self::text_of(params, 3);
            let slot = (session_id, key, index);
            let now = chrono::Utc::now().timestamp_millis();
            if n.contains("DO NOTHING") {
                if t.sessions.contains_key(&slot) {
                    return Ok(QueryOutcome::Affected(0));
                }
                t.sessions.insert(
                    slot,
                    SessionRow {
                        state_data: data,
                        version: 1,
                        created_at: now,
                        updated_at: now,
                    },
                );
                return Ok(QueryOutcome::Affected(1));
            }
            // Regular upsert: version = existing + 1 (or 1 on insert).
            match t.sessions.get_mut(&slot) {
                Some(row) => {
                    row.state_data = data;
                    row.version += 1;
                    row.updated_at = now;
                }
                None => {
                    t.sessions.insert(
                        slot,
                        SessionRow {
                            state_data: data,
                            version: 1,
                            created_at: now,
                            updated_at: now,
                        },
                    );
                }
            }
            return Ok(QueryOutcome::Affected(1));
        }

        // ---- session state: conditional CAS update ----
        if n.starts_with("UPDATE") && n.contains("STATE_DATA") {
            // UPDATE <table> SET state_data = ?, version = ?, updated_at = ?
            //   WHERE session_id = ? AND state_key = ? AND item_index = ? AND version = ?
            let data = Self::text_of(params, 0);
            let new_version = Self::i64_of(params, 1);
            let session_id = Self::text_of(params, 3);
            let key = Self::text_of(params, 4);
            let index = Self::i32_of(params, 5);
            let expected = Self::i64_of(params, 6);
            let slot = (session_id, key, index);
            let now = chrono::Utc::now().timestamp_millis();
            match t.sessions.get_mut(&slot) {
                Some(row) if row.version == expected => {
                    row.state_data = data;
                    row.version = new_version;
                    row.updated_at = now;
                    return Ok(QueryOutcome::Affected(1));
                }
                _ => return Ok(QueryOutcome::Affected(0)),
            }
        }

        // ---- INFORMATION_SCHEMA.SCHEMATA existence check ----
        if n.starts_with("SELECT SCHEMA_NAME FROM INFORMATION_SCHEMA.SCHEMATA") {
            let schema = Self::text_of(params, 0);
            return Ok(if t.schemas.contains(&schema) {
                QueryOutcome::Rows(vec![vec![Cell::Text(schema)]])
            } else {
                QueryOutcome::Rows(vec![])
            });
        }

        // ---- INFORMATION_SCHEMA.TABLES existence check ----
        if n.starts_with("SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES") {
            let schema = Self::text_of(params, 0);
            let table = Self::text_of(params, 1);
            let found =
                t.schemas.contains(&schema) && t.created_tables.contains(&table.to_lowercase());
            return Ok(if found {
                QueryOutcome::Rows(vec![vec![Cell::Text(table)]])
            } else {
                QueryOutcome::Rows(vec![])
            });
        }

        // ---- session state: SELECT single/target row ----
        if n.starts_with("SELECT") && n.contains("SESSION_ID") {
            if n.contains("MAX(ITEM_INDEX)") {
                let session_id = Self::text_of(params, 0);
                let key = Self::text_of(params, 1);
                let max = t
                    .sessions
                    .iter()
                    .filter(|((s, k, _), _)| s == &session_id && k == &key)
                    .map(|((_, _, i), _)| *i)
                    .max();
                return Ok(QueryOutcome::Rows(vec![vec![match max {
                    Some(i) => Cell::Int(i),
                    None => Cell::Null,
                }]]));
            }
            if n.contains("SELECT DISTINCT SESSION_ID") {
                let pattern = Self::text_of(params, 0);
                let mut ids: Vec<String> = t
                    .sessions
                    .keys()
                    .map(|(s, _, _)| s.clone())
                    .filter(|s| Self::like_escape_match(s, &pattern))
                    .collect();
                ids.sort();
                ids.dedup();
                return Ok(QueryOutcome::Rows(
                    ids.into_iter().map(|id| vec![Cell::Text(id)]).collect(),
                ));
            }
            if n.contains("SELECT 1") {
                let session_id = Self::text_of(params, 0);
                let exists = t.sessions.keys().any(|(s, _, _)| s == &session_id);
                return Ok(QueryOutcome::Rows(if exists {
                    vec![vec![Cell::Int(1)]]
                } else {
                    vec![]
                }));
            }

            // Point lookup: session_id = ?, [state_key = ?, item_index = ?]
            let session_id = Self::text_of(params, 0);
            let key = if params.len() > 1 {
                Some(Self::text_of(params, 1))
            } else {
                None
            };
            let index = if params.len() > 2 {
                Some(Self::i32_of(params, 2))
            } else {
                None
            };
            let want_version = n.contains("VERSION") && !n.contains("STATE_DATA");
            let want_data_only = n.contains("STATE_DATA") && !n.contains("VERSION");
            let mut rows: Vec<Row> = Vec::new();
            let mut matched: Vec<(&(String, String, i32), &SessionRow)> = t
                .sessions
                .iter()
                .filter(|((s, k, i), _)| {
                    s == &session_id
                        && key.as_ref().map(|kk| kk == k).unwrap_or(true)
                        && index.map(|ii| ii == *i).unwrap_or(true)
                })
                .collect();
            matched.sort_by_key(|((_, k, i), _)| (k.clone(), *i));
            for (_, row) in matched {
                if want_version {
                    rows.push(vec![Cell::BigInt(row.version)]);
                } else if want_data_only {
                    rows.push(vec![Cell::Text(row.state_data.clone())]);
                } else {
                    rows.push(vec![
                        Cell::Text(row.state_data.clone()),
                        Cell::BigInt(row.version),
                    ]);
                }
            }
            return Ok(QueryOutcome::Rows(rows));
        }

        // ---- session state: DELETE ----
        if n.starts_with("DELETE FROM") && n.contains("SESSION_ID") {
            let session_id = Self::text_of(params, 0);
            if n.contains("STATE_KEY") {
                let key = Self::text_of(params, 1);
                let before = t.sessions.len();
                t.sessions
                    .retain(|(s, k, _), _| !(s == &session_id && k == &key));
                return Ok(QueryOutcome::Affected((before - t.sessions.len()) as u64));
            }
            let before = t.sessions.len();
            t.sessions.retain(|(s, _, _), _| s != &session_id);
            return Ok(QueryOutcome::Affected((before - t.sessions.len()) as u64));
        }

        // ---- session state: TRUNCATE ----
        if n.starts_with("TRUNCATE") && n.contains("AGENTSCOPE_SESSIONS") {
            t.sessions.clear();
            return Ok(QueryOutcome::Affected(0));
        }

        // ---- KV store: get ----
        if n.starts_with("SELECT VALUE_JSON, VERSION FROM")
            && (n.contains("AGENTSCOPE_STORE") || n.contains("NAMESPACE_PATH"))
        {
            let ns = Self::text_of(params, 0);
            let key = Self::text_of(params, 1);
            return Ok(match t.store.get(&(ns, key)) {
                Some(row) => QueryOutcome::Rows(vec![vec![
                    Cell::Text(row.value_json.clone()),
                    Cell::BigInt(row.version),
                ]]),
                None => QueryOutcome::Rows(vec![]),
            });
        }

        // ---- KV store: list keys (keys only) ----
        if n.starts_with("SELECT ITEM_KEY FROM")
            && (n.contains("AGENTSCOPE_STORE") || n.contains("NAMESPACE_PATH"))
        {
            let ns = Self::text_of(params, 0);
            let mut keys: Vec<String> = t
                .store
                .keys()
                .filter(|(row_ns, _)| row_ns == &ns)
                .map(|(_, key)| key.clone())
                .collect();
            keys.sort();
            let (limit, offset) = if n.contains(" LIKE ") {
                let pattern = Self::text_of(params, 1);
                keys.retain(|key| Self::like_escape_match(key, &pattern));
                (Self::i64_of(params, 2), Self::i64_of(params, 3))
            } else if n.contains("COLLATE") {
                // `COLLATE pg_catalog."C"` compares UTF-8 bytes, the same order Rust
                // strings compare in.
                let lower = Self::text_of(params, 1);
                let upper = Self::text_of(params, 2);
                keys.retain(|key| key.as_str() >= lower.as_str() && key.as_str() < upper.as_str());
                (Self::i64_of(params, 3), Self::i64_of(params, 4))
            } else {
                (Self::i64_of(params, 1), Self::i64_of(params, 2))
            };
            let rows = keys
                .into_iter()
                .skip(offset.max(0) as usize)
                .take(limit.max(0) as usize)
                .map(|key| vec![Cell::Text(key)])
                .collect();
            return Ok(QueryOutcome::Rows(rows));
        }

        // ---- KV store: batch read (IN list) ----
        if n.starts_with("SELECT ITEM_KEY, VALUE_JSON, VERSION FROM")
            && n.contains(" IN (")
            && (n.contains("AGENTSCOPE_STORE") || n.contains("NAMESPACE_PATH"))
        {
            let ns = Self::text_of(params, 0);
            let mut rows = Vec::new();
            for param in params.iter().skip(1) {
                let key = match param {
                    SqlValue::Text(s) => s.clone(),
                    other => format!("{other:?}"),
                };
                if let Some(row) = t.store.get(&(ns.clone(), key.clone())) {
                    rows.push(vec![
                        Cell::Text(key),
                        Cell::Text(row.value_json.clone()),
                        Cell::BigInt(row.version),
                    ]);
                }
            }
            return Ok(QueryOutcome::Rows(rows));
        }

        // ---- KV store: search (exact namespace) ----
        if n.starts_with("SELECT ITEM_KEY, VALUE_JSON, VERSION FROM") {
            let ns = Self::text_of(params, 0);
            let limit = Self::i64_of(params, 1).max(0) as usize;
            let offset = Self::i64_of(params, 2).max(0) as usize;
            let mut hits: Vec<(String, String, i64)> = t
                .store
                .iter()
                .filter(|((row_ns, _), _)| row_ns == &ns)
                .map(|((_, k), row)| (k.clone(), row.value_json.clone(), row.version))
                .collect();
            hits.sort_by(|a, b| a.0.cmp(&b.0));
            let rows = hits
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(k, v, ver)| vec![Cell::Text(k), Cell::Text(v), Cell::BigInt(ver)])
                .collect();
            return Ok(QueryOutcome::Rows(rows));
        }

        // ---- KV store: upsert / insert ----
        if n.starts_with("INSERT INTO")
            && (n.contains("AGENTSCOPE_STORE") || n.contains("NAMESPACE_PATH"))
        {
            let ns = Self::text_of(params, 0);
            let key = Self::text_of(params, 1);
            let value = Self::text_of(params, 2);
            let now = Self::i64_of(params, 3);
            let slot = (ns, key);
            if n.contains("DO NOTHING") {
                if t.store.contains_key(&slot) {
                    return Ok(QueryOutcome::Affected(0));
                }
                t.store.insert(
                    slot,
                    StoreRow {
                        value_json: value,
                        version: 1,
                        updated_at: now,
                    },
                );
                return Ok(QueryOutcome::Affected(1));
            }
            if n.contains("ON CONFLICT") {
                match t.store.get_mut(&slot) {
                    Some(row) => {
                        row.value_json = value;
                        row.version += 1;
                        row.updated_at = now;
                    }
                    None => {
                        t.store.insert(
                            slot,
                            StoreRow {
                                value_json: value,
                                version: 1,
                                updated_at: now,
                            },
                        );
                    }
                }
                return Ok(QueryOutcome::Affected(1));
            }
            // Plain insert (CAS expected_version == 0): fail on duplicate.
            if t.store.contains_key(&slot) {
                // Structured `SQLSTATE` 23505, like a real server: the store classifies the
                // conflict by code (locale-independent), not by message text.
                return Err(PostgresError::Sql {
                    code: Some("23505".into()),
                    message: "duplicate key value violates unique constraint".into(),
                });
            }
            t.store.insert(
                slot,
                StoreRow {
                    value_json: value,
                    version: 1,
                    updated_at: now,
                },
            );
            return Ok(QueryOutcome::Affected(1));
        }

        // ---- KV store: CAS update ----
        if n.starts_with("UPDATE")
            && (n.contains("AGENTSCOPE_STORE") || n.contains("NAMESPACE_PATH"))
        {
            // UPDATE <t> SET value_json = ?, version = version + 1, updated_at = ?
            //   WHERE namespace_path = ? AND item_key = ? AND version = ?
            let value = Self::text_of(params, 0);
            let now = Self::i64_of(params, 1);
            let ns = Self::text_of(params, 2);
            let key = Self::text_of(params, 3);
            let expected = Self::i64_of(params, 4);
            match t.store.get_mut(&(ns, key)) {
                Some(row) if row.version == expected => {
                    row.value_json = value;
                    row.version += 1;
                    row.updated_at = now;
                    return Ok(QueryOutcome::Affected(1));
                }
                _ => return Ok(QueryOutcome::Affected(0)),
            }
        }

        // ---- KV store: delete ----
        if n.starts_with("DELETE FROM")
            && (n.contains("AGENTSCOPE_STORE") || n.contains("NAMESPACE_PATH"))
        {
            let ns = Self::text_of(params, 0);
            let key = Self::text_of(params, 1);
            let before = t.store.len();
            t.store.remove(&(ns, key));
            return Ok(QueryOutcome::Affected((before - t.store.len()) as u64));
        }

        // ---- snapshots: upsert ----
        // Dispatched by the `snapshot_id` column so custom table names are recognised.
        if n.starts_with("INSERT INTO") && n.contains("SNAPSHOT_ID") {
            let id = Self::text_of(params, 0);
            let data = match Self::param(params, 1) {
                SqlValue::Bytes(b) => b.clone(),
                other => format!("{other:?}").into_bytes(),
            };
            t.snapshots.insert(id, data);
            return Ok(QueryOutcome::Affected(1));
        }

        // ---- snapshots: download ----
        if n.starts_with("SELECT DATA FROM") && n.contains("SNAPSHOT_ID") {
            let id = Self::text_of(params, 0);
            return Ok(match t.snapshots.get(&id) {
                Some(data) => QueryOutcome::Rows(vec![vec![Cell::Bytes(data.clone())]]),
                None => QueryOutcome::Rows(vec![]),
            });
        }

        // ---- snapshots: exists ----
        if n.starts_with("SELECT 1 FROM") && n.contains("SNAPSHOT_ID") {
            let id = Self::text_of(params, 0);
            let exists = t.snapshots.contains_key(&id);
            return Ok(QueryOutcome::Rows(if exists {
                vec![vec![Cell::Int(1)]]
            } else {
                vec![]
            }));
        }

        Err(PostgresError::Query(format!(
            "MemoryClient: unrecognised SQL: {sql}"
        )))
    }

    fn execute_batch(&self, sql: &str) -> PgResult<()> {
        // DDL is simulated: schema/table creation statements are recorded so the
        // INFORMATION_SCHEMA checks above can observe them.
        let mut t = self.tables.lock().unwrap();
        for stmt in sql.split(';') {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            t.ddl_statements.push(trimmed.to_string());
            let upper = trimmed.to_uppercase();
            if upper.starts_with("CREATE SCHEMA IF NOT EXISTS") {
                if let Some(name) = Self::first_quoted(trimmed) {
                    t.schemas.insert(name);
                }
            } else if upper.starts_with("CREATE TABLE IF NOT EXISTS") {
                if let Some(qualified) = Self::ddl_target(trimmed) {
                    let schema = qualified
                        .find('.')
                        .map(|i| qualified[..i].trim().trim_matches('"').to_string());
                    let table = qualified
                        .rsplit('.')
                        .next()
                        .unwrap_or(&qualified)
                        .trim_matches('"')
                        .to_string();
                    if let Some(schema) = schema {
                        t.schemas.insert(schema);
                    }
                    t.created_tables.insert(table.to_lowercase());
                }
            } else if upper.starts_with("ALTER TABLE")
                && upper.contains("ADD COLUMN IF NOT EXISTS VERSION")
            {
                // Simulated no-op: exercises the ensure-version-column path.
            } else if upper.starts_with("TRUNCATE") && upper.contains("AGENTSCOPE_SESSIONS") {
                t.sessions.clear();
            }
        }
        Ok(())
    }

    fn open_lock_session(&self) -> PgResult<Box<dyn PostgresLockSession>> {
        Ok(Box::new(MemoryLockSession {
            tables: Arc::clone(&self.tables),
            session: uuid::Uuid::new_v4().to_string(),
            closed: false,
        }))
    }

    fn execute_in_transaction(&self, statements: &[SqlStatement]) -> PgResult<Vec<QueryOutcome>> {
        // Simulate `BEGIN` by snapshotting the tables, and `ROLLBACK` by restoring the
        // snapshot when a statement fails: a failed multi-statement write must leave **no**
        // partial rows behind (Java `executeInWriteTransaction`).
        let snapshot = { self.tables.lock().unwrap().clone() };
        let mut outcomes = Vec::with_capacity(statements.len());
        for stmt in statements {
            match <Self as PostgresClient>::query(self, &stmt.sql, &stmt.params) {
                Ok(outcome) => outcomes.push(outcome),
                Err(e) => {
                    *self.tables.lock().unwrap() = snapshot;
                    return Err(e);
                }
            }
        }
        Ok(outcomes)
    }
}

/// One simulated PostgreSQL session (a single `Connection`) over a shared [`Tables`].
///
/// Session identity is what makes mutual exclusion real here: re-entering a lock from the
/// *same* session succeeds and nests (`pg_try_advisory_lock`), while another session sees a
/// conflict, and `close()` releases everything this session still holds (Java
/// `Connection#close()`).
#[derive(Debug)]
pub struct MemoryLockSession {
    tables: Arc<Mutex<Tables>>,
    session: String,
    closed: bool,
}

impl PostgresLockSession for MemoryLockSession {
    fn try_lock(&self, lock_name: i64) -> PgResult<bool> {
        if self.closed {
            return Err(PostgresError::Query(
                "advisory-lock session is already closed".into(),
            ));
        }
        let mut t = self.tables.lock().unwrap();
        match t.advisory_locks.get_mut(&lock_name) {
            None => {
                t.advisory_locks.insert(
                    lock_name,
                    LockHeld {
                        session: self.session.clone(),
                        depth: 1,
                    },
                );
                Ok(true)
            }
            // Re-entrant within the owning session.
            Some(held) if held.session == self.session => {
                held.depth += 1;
                Ok(true)
            }
            Some(_) => Ok(false),
        }
    }

    fn unlock(&self, lock_name: i64) -> PgResult<bool> {
        if self.closed {
            return Err(PostgresError::Query(
                "advisory-lock session is already closed".into(),
            ));
        }
        let mut t = self.tables.lock().unwrap();
        match t.advisory_locks.get_mut(&lock_name) {
            Some(held) if held.session == self.session => {
                held.depth -= 1;
                if held.depth == 0 {
                    t.advisory_locks.remove(&lock_name);
                }
                Ok(true)
            }
            // A different session never owns this lock, so it cannot release it.
            _ => Ok(false),
        }
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let mut t = self.tables.lock().unwrap();
        t.advisory_locks
            .retain(|_, held| held.session != self.session);
    }
}

impl MemoryClient {
    /// Returns the first double-quoted token in a statement, if any.
    fn first_quoted(statement: &str) -> Option<String> {
        let start = statement.find('"')?;
        let rest = &statement[start + 1..];
        let end = rest.find('"')?;
        Some(rest[..end].to_string())
    }

    /// Extracts the target name of a `CREATE TABLE IF NOT EXISTS <target>` statement.
    fn ddl_target(statement: &str) -> Option<String> {
        let upper = statement.to_uppercase();
        let idx = upper.find("IF NOT EXISTS")? + "IF NOT EXISTS".len();
        let rest = statement[idx..].trim_start();
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '(')
            .unwrap_or(rest.len());
        let target = rest[..end].trim();
        if target.is_empty() {
            None
        } else {
            Some(target.to_string())
        }
    }
}
