//! Alibaba Cloud OSS backed [`BaseStore`], mirroring
//! `io.agentscope.extensions.oss.OssBaseStore`.
//!
//! The default V0 object key layout (all under
//! `{keyPrefix}{namespace[0]}/{namespace[1]}/.../`):
//!
//! ```text
//! {key}.json     — item data (JSON object)
//! {key}.version  — version counter (decimal text)
//! ```
//!
//! # V1 layout
//!
//! V0 flattens namespaces: namespace `["a"]` with key `b/k` and namespace
//! `["a", "b"]` with key `k` address the same object. [`KeyLayoutVersion::V1`]
//! (selected with [`OssStoreBuilder::key_layout`]) requires a dedicated,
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
//! Version semantics follow the harness definition
//! (`agentscope_harness::filesystem::remote::store`): version starts at 1 and
//! increments on every successful write; `put_if_version` with expected `0`
//! writes only when the item does not yet exist.
//!
//! # Compare-and-set
//!
//! With a client that implements conditional writes
//! ([`OssClient::put_conditional`]) the `.version` sidecar doubles as the CAS anchor:
//! the backend evaluates `If-Match`/`If-None-Match` on it, so of two writers racing on
//! the same expected version exactly one wins and the payload is written by the winner
//! only. [`BaseStore::supports_atomic_session_storage`] is only `true` in that case —
//! the fallback for plain clients is the Java read-check-write sequence, which cannot
//! fence concurrent writers.
//!
//! # Search error semantics
//!
//! [`OssStore::search_strict`] mirrors the Java error behaviour of
//! `OssBaseStore.search`: a listed object key that falls outside the requested
//! namespace prefix (or malformed item JSON) is a backend inconsistency and
//! surfaces as [`OssError`] (Java throws `RuntimeException` from its unchecked
//! `substring`). The harness [`BaseStore::search`] signature has no error channel,
//! so it delegates to `search_strict` and returns an empty page on error instead
//! of fabricating item keys.
//!
//! The same split exists for the other CRUD methods, because Java `OssBaseStore`
//! throws on every failure while the synchronous [`BaseStore`] trait cannot:
//! [`OssStore::get_strict`], [`OssStore::put_strict`],
//! [`OssStore::put_if_version_strict`] and [`OssStore::delete_strict`] return
//! [`OssResult`], while the trait methods delegate to them and only log.

use std::sync::Arc;

use agentscope_harness::filesystem::remote::store::{BaseStore, StoreItem, StoreValue};

use crate::client::{normalize_prefix, strip_leading_slashes, OssClient, PutCondition, PutOutcome};
use crate::error::{OssError, OssResult};

/// Default key prefix for base-store objects.
pub const DEFAULT_KEY_PREFIX: &str = "agentscope/store/";
const JSON_SUFFIX: &str = ".json";
const VERSION_SUFFIX: &str = ".version";

/// Keys requested per listing call relative to the number of items still needed
/// (an item is two objects: `{key}.json` + `{key}.version`).
const LIST_OVERSCAN: usize = 2;

/// Upper bound of a single listing request (S3/OSS page limit).
const MAX_KEYS_PER_LIST: usize = 1000;

/// Marks the V1 namespace component prefix: `{keyPrefix}ns-{hex}.{hex}./`.
const V1_NAMESPACE_MARKER: &str = "ns-";

/// V1 data object prefix inside a namespace.
const V1_DATA_PREFIX: &str = "data/k";

/// V1 version object prefix inside a namespace.
const V1_VERSION_PREFIX: &str = "vers/k";

/// Physical object layout in the bucket (mirrors Java `KeyLayoutVersion`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyLayoutVersion {
    /// Default layout: namespace components and key are joined with `/`, which
    /// flattens namespaces (`["a"] + "b/k"` and `["a", "b"] + "k"` share one object).
    #[default]
    V0,
    /// Opt-in layout: namespace components and keys are hex-encoded separately
    /// under a dedicated, non-overlapping prefix, so each namespace and key has
    /// its own address.
    V1,
}

/// Hex-encodes a V1 namespace component or key (lowercase, no separator).
fn encode_v1(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for byte in value.as_bytes() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Decodes a V1 hex segment, rejecting spellings that would not round-trip to the
/// same address (uppercase hex, odd length, invalid UTF-8, leading `/`).
fn decode_v1(encoded: &str) -> Option<String> {
    if encoded.len() % 2 != 0
        || !encoded
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        bytes.push((hi * 16 + lo) as u8);
    }
    let key = String::from_utf8(bytes).ok()?;
    // Reject foreign objects whose spelling would not round-trip to the same address.
    if key.starts_with('/') || encode_v1(&key) != encoded {
        return None;
    }
    Some(key)
}

/// Builds `{prefix}ns-{hex}.{hex}./` for the V1 base-store namespace layout.
///
/// An empty namespace yields `{prefix}ns-/` and `[""]` yields `{prefix}ns-./`,
/// which are distinct addresses.
fn namespace_prefix_v1(key_prefix: &str, namespace: &[String]) -> String {
    let mut sb = String::from(key_prefix);
    sb.push_str(V1_NAMESPACE_MARKER);
    for component in namespace {
        sb.push_str(&encode_v1(component));
        sb.push('.');
    }
    sb.push('/');
    sb
}

/// OSS-backed namespace key-value store for the harness remote filesystem.
#[derive(Debug, Clone)]
pub struct OssStore {
    client: Arc<dyn OssClient>,
    bucket_name: String,
    key_prefix: String,
    key_layout: KeyLayoutVersion,
}

// `BaseStore` is not `async_trait`; the trait is synchronous, so blocking OSS
// operations happen inline, matching Java `OssBaseStore`.
impl BaseStore for OssStore {
    fn get(&self, namespace: &[String], key: &str) -> Option<StoreItem> {
        match self.get_strict(namespace, key) {
            Ok(item) => item,
            Err(e) => {
                tracing::error!(error = %e, key, "failed to get item");
                None
            }
        }
    }

    fn put(&self, namespace: &[String], key: &str, value: StoreValue) {
        if let Err(e) = self.put_strict(namespace, key, value) {
            tracing::error!(error = %e, key, "failed to put item");
        }
    }

    fn put_if_version(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> bool {
        match self.put_if_version_strict(namespace, key, value, expected_version) {
            Ok(written) => written,
            Err(e) => {
                tracing::error!(error = %e, key, "failed to put_if_version item");
                false
            }
        }
    }

    /// Object keys are built from [`strip_leading_slashes`] of the item key, so
    /// `/x` and `x` address the same object.
    fn normalizes_keys(&self) -> bool {
        true
    }

    fn search(&self, namespace: &[String], limit: usize, offset: usize) -> Vec<StoreItem> {
        // `BaseStore::search` cannot report failures, so the strict variant is
        // used and errors degrade to an empty page *with a log* — never to
        // silently wrong item keys.
        match self.search_strict(namespace, limit, offset) {
            Ok(items) => items,
            Err(e) => {
                tracing::error!(error = %e, "failed to search namespace");
                Vec::new()
            }
        }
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
            return match self.list_keys_v1(namespace, prefix.unwrap_or(""), limit, offset) {
                Ok(keys) => keys,
                Err(e) => {
                    tracing::error!(error = %e, "failed to list keys");
                    Vec::new()
                }
            };
        }
        // Object keys strip leading slashes from the item key (see `strip_leading_slashes`
        // at the write sites), so the prefix must be stripped too or `/notes/` never
        // matches object `notes/…`.
        let key_prefix = strip_leading_slashes(prefix.unwrap_or(""));
        let key_prefix = key_prefix.as_str();
        let ns_prefix = self.namespace_prefix(namespace);
        let physical_prefix = format!("{ns_prefix}{key_prefix}");
        let data_keys =
            match self.list_data_keys(&physical_prefix, offset.saturating_add(limit), |data_key| {
                data_key
                    .strip_prefix(ns_prefix.as_str())
                    .and_then(|k| k.strip_suffix(JSON_SUFFIX))
                    .is_some_and(|item_key| item_key.starts_with(key_prefix))
            }) {
                Ok(keys) => keys,
                Err(e) => {
                    tracing::error!(error = %e, "failed to list keys");
                    return Vec::new();
                }
            };
        data_keys
            .into_iter()
            .filter_map(|data_key| {
                data_key
                    .strip_prefix(ns_prefix.as_str())
                    .and_then(|k| k.strip_suffix(JSON_SUFFIX))
                    .map(str::to_string)
            })
            .skip(offset)
            .take(limit)
            .collect()
    }

    /// Only V1 lists an exact namespace by encoded key prefix; V0 lists by physical
    /// `{namespace}{prefix}` spelling and stays `false`.
    fn supports_native_key_listing(&self) -> bool {
        self.key_layout == KeyLayoutVersion::V1
    }

    fn delete(&self, namespace: &[String], key: &str) {
        if let Err(e) = self.delete_strict(namespace, key) {
            tracing::error!(error = %e, key, "failed to delete item");
        }
    }

    /// Declares real CAS support when the client can do ETag-guarded writes.
    ///
    /// Without the precondition the Java `putIfVersion` is a read-check-write sequence, so
    /// two writers can both "win"; only a backend-evaluated precondition may back a session
    /// journal (harness `StoreJournalStorage` refuses anything else).
    fn supports_atomic_session_storage(&self) -> bool {
        self.client.supports_conditional_writes()
    }
}

impl OssStore {
    /// Creates a builder.
    pub fn builder() -> OssStoreBuilder {
        OssStoreBuilder::default()
    }

    /// Loads an item, distinguishing "absent" (`Ok(None)`) from a backend/decode failure.
    ///
    /// Java `OssBaseStore.get` throws `RuntimeException` when the listing/read fails, which
    /// the harness [`BaseStore::get`] signature cannot express; this inherent twin restores
    /// the distinction.
    pub fn get_strict(&self, namespace: &[String], key: &str) -> OssResult<Option<StoreItem>> {
        let data_key = self.data_object_key(namespace, key);
        let version_key = self.version_object_key(namespace, key);
        let Some(json) = self.get_string(&data_key)? else {
            return Ok(None);
        };
        let value = serde_json::from_str::<StoreValue>(&json)?;
        let version = self.read_version_strict(&version_key)?;
        Ok(Some(StoreItem::new(key, value, version)))
    }

    /// Writes an item unconditionally (`version + 1`), propagating backend failures.
    pub fn put_strict(&self, namespace: &[String], key: &str, value: StoreValue) -> OssResult<()> {
        let data_key = self.data_object_key(namespace, key);
        let version_key = self.version_object_key(namespace, key);
        let json = serde_json::to_string(&value)?;
        let current = self.read_version_strict(&version_key)?;
        self.put_string(&data_key, &json)?;
        self.put_string(&version_key, &(current + 1).to_string())
    }

    /// CAS write with an error channel: `Ok(false)` is a failed precondition, `Err` is a
    /// backend/decode failure — the distinction Java gets from "returns false" vs
    /// `RuntimeException`.
    ///
    /// Two objects make up an item (`{key}.json` + `{key}.version`), and object storage has
    /// no multi-object transaction, so the **`.version` sidecar is the CAS anchor**: the
    /// write is decided by one backend-evaluated `If-Match` (or `If-None-Match: *`) on that
    /// object, and the payload is written only by the writer that won. Clients without
    /// conditional writes fall back to the Java read-check-write sequence.
    pub fn put_if_version_strict(
        &self,
        namespace: &[String],
        key: &str,
        value: StoreValue,
        expected_version: u64,
    ) -> OssResult<bool> {
        let data_key = self.data_object_key(namespace, key);
        let version_key = self.version_object_key(namespace, key);
        let json = serde_json::to_string(&value)?;

        if !self.client.supports_conditional_writes() {
            return self.put_if_version_read_check_write(
                &data_key,
                &version_key,
                &json,
                expected_version,
            );
        }

        // Version 0 means "write only if the item does not exist yet"; the data object
        // itself is the thing that must be absent.
        if expected_version == 0 {
            return match self.client.put_conditional(
                &data_key,
                json.as_bytes(),
                &PutCondition::IfNoneMatchAny,
            )? {
                PutOutcome::PreconditionFailed => Ok(false),
                PutOutcome::Written { .. } => {
                    self.put_string(&version_key, "1")?;
                    Ok(true)
                }
            };
        }

        let Some(current_object) = self.client.get_with_etag(&version_key)? else {
            // No version sidecar ⇒ stored version 0, which cannot match `expected_version`.
            return Ok(false);
        };
        let current = parse_version_object(&version_key, &current_object.content)?;
        if current != expected_version {
            return Ok(false);
        }
        match self.client.put_conditional(
            &version_key,
            (current + 1).to_string().as_bytes(),
            &PutCondition::IfMatch(current_object.etag),
        )? {
            PutOutcome::PreconditionFailed => Ok(false),
            PutOutcome::Written { .. } => {
                // The version bump is the commit point: a failure here leaves the new
                // version visible with the previous payload, which is still detectable
                // (and is the only window a two-object layout can offer).
                self.put_string(&data_key, &json)?;
                Ok(true)
            }
        }
    }

    /// Java-compatible non-atomic CAS used when the client has no conditional writes.
    fn put_if_version_read_check_write(
        &self,
        data_key: &str,
        version_key: &str,
        json: &str,
        expected_version: u64,
    ) -> OssResult<bool> {
        let current = self.read_version_strict(version_key)?;
        let matches = if expected_version == 0 {
            !self.client.exists(data_key)?
        } else {
            current == expected_version
        };
        if !matches {
            return Ok(false);
        }
        self.put_string(data_key, json)?;
        self.put_string(version_key, &(current + 1).to_string())?;
        Ok(true)
    }

    /// Deletes the item and its `.version` sidecar, propagating the first failure.
    pub fn delete_strict(&self, namespace: &[String], key: &str) -> OssResult<()> {
        let data_key = self.data_object_key(namespace, key);
        let version_key = self.version_object_key(namespace, key);
        self.client.delete(&data_key)?;
        self.client.delete(&version_key)
    }

    /// Lists `.json` data object keys under `prefix` until `wanted` keys accepted by
    /// `matches` are collected, asking each listing call for no more than the remaining
    /// work needs; a listed key outside `prefix` is a backend inconsistency
    /// (`OssError::Backend`), mirroring Java's unchecked `substring`.
    fn list_data_keys<F>(&self, prefix: &str, wanted: usize, matches: F) -> OssResult<Vec<String>>
    where
        F: Fn(&str) -> bool,
    {
        let mut data_keys: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let remaining = wanted.saturating_sub(data_keys.len());
            let max_keys = remaining
                .saturating_mul(LIST_OVERSCAN)
                .clamp(1, MAX_KEYS_PER_LIST);
            let page = self.client.list_page(prefix, max_keys, token.as_deref())?;
            for object in page.objects {
                let key = object.key;
                // Only `.json` payloads are items; `.version` sidecars are excluded.
                // (A `.list.json` payload can only appear under a state-store prefix,
                // never under this store's namespace prefix.)
                if !key.ends_with(JSON_SUFFIX) || key.ends_with(VERSION_SUFFIX) {
                    continue;
                }
                if !key.starts_with(prefix) {
                    return Err(OssError::Backend(format!(
                        "listed object key '{key}' is outside namespace prefix '{prefix}'"
                    )));
                }
                if matches(&key) {
                    data_keys.push(key);
                }
            }
            if !page.truncated || data_keys.len() >= wanted {
                break;
            }
            match page.next_token {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        data_keys.sort();
        Ok(data_keys)
    }

    /// Searches `namespace` and returns a page of items, **propagating backend
    /// errors**.
    ///
    /// This mirrors Java `OssBaseStore.search`, which throws `RuntimeException`
    /// when listing/reading fails or when a listed object key does not live
    /// under the requested namespace prefix (Java uses an unchecked
    /// `substring(prefix.length(), …)` there). The harness [`BaseStore::search`]
    /// signature has no error channel, so it delegates to this method and returns
    /// an empty page on error; callers that need the failure should call this
    /// inherent method directly.
    ///
    /// Listing stops as soon as `offset + limit` items are collected and every
    /// [`OssClient::list_page`] call asks for a bounded number of keys, so the work is
    /// bounded by the requested page instead of the namespace size.
    pub fn search_strict(
        &self,
        namespace: &[String],
        limit: usize,
        offset: usize,
    ) -> OssResult<Vec<StoreItem>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if self.key_layout == KeyLayoutVersion::V1 {
            let keys = self.list_keys_v1(namespace, "", limit, offset)?;
            // Read each listed key through the strict path so a corrupt or
            // unreadable item surfaces as an error (the `get_many` default would
            // swallow it through the infallible `get`, unlike the V0 path below).
            let mut items = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(item) = self.get_strict(namespace, &key)? {
                    items.push(item);
                }
            }
            return Ok(items);
        }
        let prefix = self.namespace_prefix(namespace);
        let data_keys = self.list_data_keys(&prefix, offset.saturating_add(limit), |_| true)?;

        let start = offset.min(data_keys.len());
        let end = start.saturating_add(limit).min(data_keys.len());
        let page = &data_keys[start..end];

        let mut items = Vec::with_capacity(page.len());
        for data_key in page {
            let item_key = data_key
                .strip_prefix(prefix.as_str())
                .and_then(|k| k.strip_suffix(JSON_SUFFIX))
                .ok_or_else(|| {
                    OssError::Backend(format!(
                        "listed object key '{data_key}' is outside namespace prefix '{prefix}'"
                    ))
                })?
                .to_string();
            let Some(json) = self.get_string(data_key)? else {
                continue;
            };
            let value = serde_json::from_str::<StoreValue>(&json)?;
            let version_key = format!(
                "{}{}",
                data_key.strip_suffix(JSON_SUFFIX).unwrap_or(data_key),
                VERSION_SUFFIX
            );
            let version = self.read_version_strict(&version_key)?;
            items.push(StoreItem::new(item_key, value, version));
        }
        Ok(items)
    }

    /// Returns the configured bucket name.
    pub fn bucket_name(&self) -> &str {
        &self.bucket_name
    }

    /// Returns the normalized key prefix.
    pub fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    // ---- internal helpers ----

    /// V1 key listing: exact namespace, encoded key prefix, paging that stops once
    /// the requested page is full (no full listing, no sort).
    fn list_keys_v1(
        &self,
        namespace: &[String],
        prefix: &str,
        limit: usize,
        offset: usize,
    ) -> OssResult<Vec<String>> {
        // Point operations strip leading slashes, but listing matches stored spelling.
        if prefix.starts_with('/') {
            return Ok(Vec::new());
        }
        let data_prefix = format!("{}{}", self.namespace_prefix(namespace), V1_DATA_PREFIX);
        let object_prefix = format!("{data_prefix}{}", encode_v1(prefix));
        self.list_object_keys(&object_prefix, &data_prefix, offset, limit)
    }

    /// Walks `object_prefix` page by page, decoding keys under `data_prefix`, and
    /// stops as soon as `limit` keys are collected (Java `listObjectKeys`).
    ///
    /// `skip` counts only selected keys; foreign objects that do not decode are
    /// skipped without counting. Encoded names are ASCII, so the provider's stable
    /// order is the decoded byte order; no full listing and no sort.
    fn list_object_keys(
        &self,
        object_prefix: &str,
        data_prefix: &str,
        skip: usize,
        limit: usize,
    ) -> OssResult<Vec<String>> {
        let mut keys = Vec::new();
        let mut skip = skip;
        let mut token: Option<String> = None;
        loop {
            let page = self
                .client
                .list_page(object_prefix, MAX_KEYS_PER_LIST, token.as_deref())?;
            let next_token = if page.truncated {
                page.next_token
            } else {
                None
            };
            for object in page.objects {
                let Some(selected) = object
                    .key
                    .strip_prefix(object_prefix)
                    .and_then(|_| object.key.get(data_prefix.len()..))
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
                    return Ok(keys);
                }
            }
            match next_token {
                Some(next) if !next.is_empty() => token = Some(next),
                _ => return Ok(keys),
            }
        }
    }

    fn namespace_prefix(&self, namespace: &[String]) -> String {
        if self.key_layout == KeyLayoutVersion::V1 {
            return namespace_prefix_v1(&self.key_prefix, namespace);
        }
        let mut sb = String::from(&self.key_prefix);
        for component in namespace {
            sb.push_str(component);
            sb.push('/');
        }
        sb
    }

    fn data_object_key(&self, namespace: &[String], key: &str) -> String {
        let normalized = strip_leading_slashes(key);
        match self.key_layout {
            KeyLayoutVersion::V0 => format!(
                "{}{}{}",
                self.namespace_prefix(namespace),
                normalized,
                JSON_SUFFIX
            ),
            KeyLayoutVersion::V1 => format!(
                "{}{}{}",
                self.namespace_prefix(namespace),
                V1_DATA_PREFIX,
                encode_v1(&normalized)
            ),
        }
    }

    fn version_object_key(&self, namespace: &[String], key: &str) -> String {
        let normalized = strip_leading_slashes(key);
        match self.key_layout {
            KeyLayoutVersion::V0 => format!(
                "{}{}{}",
                self.namespace_prefix(namespace),
                normalized,
                VERSION_SUFFIX
            ),
            KeyLayoutVersion::V1 => format!(
                "{}{}{}",
                self.namespace_prefix(namespace),
                V1_VERSION_PREFIX,
                encode_v1(&normalized)
            ),
        }
    }

    /// Reads the `.version` sidecar, treating a malformed value as a backend inconsistency
    /// (Java `Long.parseLong` throws `NumberFormatException` → `RuntimeException`).
    fn read_version_strict(&self, version_key: &str) -> OssResult<u64> {
        match self.client.get(version_key)? {
            None => Ok(0),
            Some(bytes) => parse_version_object(version_key, &bytes),
        }
    }

    fn put_string(&self, object_key: &str, content: &str) -> OssResult<()> {
        self.client.put(object_key, content.as_bytes())
    }

    fn get_string(&self, object_key: &str) -> OssResult<Option<String>> {
        match self.client.get(object_key)? {
            Some(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            None => Ok(None),
        }
    }
}

/// Parses a `.version` sidecar payload.
///
/// A malformed value is a backend inconsistency (Java `Long.parseLong` throws
/// `NumberFormatException` → `RuntimeException`), which must not be read as version 0.
fn parse_version_object(version_key: &str, content: &[u8]) -> OssResult<u64> {
    let content = String::from_utf8_lossy(content);
    content.trim().parse::<u64>().map_err(|_| {
        OssError::Backend(format!(
            "version object '{version_key}' is not a number: '{content}'"
        ))
    })
}

/// Builder for [`OssStore`].
#[derive(Default)]
pub struct OssStoreBuilder {
    client: Option<Arc<dyn OssClient>>,
    bucket_name: Option<String>,
    key_prefix: Option<String>,
    key_layout: KeyLayoutVersion,
}

impl OssStoreBuilder {
    /// Sets the OSS client (required).
    pub fn client(mut self, client: Arc<dyn OssClient>) -> Self {
        self.client = Some(client);
        self
    }

    /// Sets the target bucket name (required, must not be blank).
    pub fn bucket_name(mut self, bucket: impl Into<String>) -> Self {
        self.bucket_name = Some(bucket.into());
        self
    }

    /// Sets the object key prefix (defaults to [`DEFAULT_KEY_PREFIX`]).
    pub fn key_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_prefix = Some(prefix.into());
        self
    }

    /// Selects the layout. V1 requires a dedicated prefix not used by any V0 store.
    pub fn key_layout(mut self, key_layout: KeyLayoutVersion) -> Self {
        self.key_layout = key_layout;
        self
    }

    /// Builds the store, validating required fields.
    pub fn build(self) -> OssResult<OssStore> {
        let client = self.client.ok_or(OssError::MissingClient)?;
        let bucket_name = self.bucket_name.ok_or(OssError::BlankBucket)?;
        if bucket_name.trim().is_empty() {
            return Err(OssError::BlankBucket);
        }
        let key_prefix = normalize_prefix(self.key_prefix.as_deref(), DEFAULT_KEY_PREFIX);
        if self.key_layout == KeyLayoutVersion::V1
            && (key_prefix.starts_with(DEFAULT_KEY_PREFIX)
                || DEFAULT_KEY_PREFIX.starts_with(key_prefix.as_str()))
        {
            return Err(OssError::InvalidConfig(
                "V1 requires a dedicated, non-overlapping keyPrefix".to_string(),
            ));
        }
        Ok(OssStore {
            client,
            bucket_name,
            key_prefix,
            key_layout: self.key_layout,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{InMemoryOssClient, OssListPage, OssObjectVersion};

    fn value(content: &str) -> StoreValue {
        let mut m = StoreValue::new();
        m.insert("content".to_string(), serde_json::json!(content));
        m
    }

    fn content(item: &StoreItem) -> &str {
        item.value
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }

    /// Counts listing and read calls so a test can prove a listing is keys-only and
    /// that a leading-slash prefix issues no request at all.
    #[derive(Debug)]
    struct CountingOssClient {
        inner: InMemoryOssClient,
        lists: std::sync::atomic::AtomicUsize,
        gets: std::sync::atomic::AtomicUsize,
    }

    impl OssClient for CountingOssClient {
        fn put(&self, object_key: &str, content: &[u8]) -> OssResult<()> {
            self.inner.put(object_key, content)
        }

        fn get(&self, object_key: &str) -> OssResult<Option<Vec<u8>>> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(object_key)
        }

        fn exists(&self, object_key: &str) -> OssResult<bool> {
            self.inner.exists(object_key)
        }

        fn delete(&self, object_key: &str) -> OssResult<()> {
            self.inner.delete(object_key)
        }

        fn list_page(
            &self,
            prefix: &str,
            max_keys: usize,
            continuation_token: Option<&str>,
        ) -> OssResult<OssListPage> {
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.list_page(prefix, max_keys, continuation_token)
        }

        fn supports_conditional_writes(&self) -> bool {
            self.inner.supports_conditional_writes()
        }

        fn get_with_etag(&self, object_key: &str) -> OssResult<Option<OssObjectVersion>> {
            self.inner.get_with_etag(object_key)
        }

        fn put_conditional(
            &self,
            object_key: &str,
            content: &[u8],
            condition: &PutCondition,
        ) -> OssResult<PutOutcome> {
            self.inner.put_conditional(object_key, content, condition)
        }
    }

    #[test]
    fn normalizes_leading_slashes_in_keys() {
        let s = OssStore::builder()
            .client(Arc::new(InMemoryOssClient::new()))
            .bucket_name("test-bucket")
            .build()
            .unwrap();
        assert!(s.normalizes_keys());
        assert!(!s.supports_native_key_listing());
    }

    #[test]
    fn list_keys_strips_leading_slashes_from_the_prefix() {
        let s = OssStore::builder()
            .client(Arc::new(InMemoryOssClient::new()))
            .bucket_name("test-bucket")
            .build()
            .unwrap();
        let ns = vec!["sessions".to_string(), "s1".to_string()];
        for key in ["notes/a.md", "notes/b.txt", "other.md"] {
            let mut value = StoreValue::new();
            value.insert("content".to_string(), serde_json::json!(key));
            s.put(&ns, key, value);
        }
        // Object keys are written without leading slashes, so a routed `/notes/` prefix must be
        // normalized the same way or it matches nothing.
        assert_eq!(
            s.list_keys(&ns, Some("/notes/"), 10, 0),
            vec!["notes/a.md", "notes/b.txt"]
        );
        assert_eq!(s.list_keys(&ns, Some("/other"), 10, 0), vec!["other.md"]);
        assert!(s.list_keys(&ns, Some("/absent/"), 10, 0).is_empty());
    }

    /// V1 `search_strict` propagates a corrupt stored item instead of silently
    /// dropping it through the infallible `BaseStore::get`.
    #[test]
    fn v1_search_strict_propagates_a_corrupt_item() {
        let client = Arc::new(InMemoryOssClient::new());
        let store = OssStore::builder()
            .client(client.clone())
            .bucket_name("test-bucket")
            .key_prefix("test/store-v1/")
            .key_layout(KeyLayoutVersion::V1)
            .build()
            .unwrap();
        let ns = vec!["sessions".to_string()];
        store.put(&ns, "broken", value("ok"));
        assert!(store.search_strict(&ns, 10, 0).is_ok());

        let data_key = format!(
            "{}{}{}",
            namespace_prefix_v1("test/store-v1/", &ns),
            V1_DATA_PREFIX,
            encode_v1("broken")
        );
        client.put(&data_key, b"not json").unwrap();

        assert!(
            store.search_strict(&ns, 10, 0).is_err(),
            "V1 search_strict must report a corrupt item like the V0 path"
        );
        assert!(store.search(&ns, 10, 0).is_empty());
    }

    /// V1 requires a prefix that does not overlap the default base-store prefix.
    #[test]
    fn v1_requires_dedicated_prefix() {
        let client = || -> Arc<dyn OssClient> { Arc::new(InMemoryOssClient::new()) };
        for prefix in [None, Some("agentscope/store/"), Some("agentscope/")] {
            let mut builder = OssStore::builder()
                .client(client())
                .bucket_name("test-bucket")
                .key_layout(KeyLayoutVersion::V1);
            if let Some(prefix) = prefix {
                builder = builder.key_prefix(prefix);
            }
            let err = builder.build().unwrap_err();
            assert!(
                matches!(
                    &err,
                    OssError::InvalidConfig(message)
                        if message.contains("V1 requires a dedicated, non-overlapping keyPrefix")
                ),
                "prefix {prefix:?} should be rejected, got {err}"
            );
        }
        assert!(OssStore::builder()
            .client(client())
            .bucket_name("test-bucket")
            .key_prefix("test/store-v1/")
            .key_layout(KeyLayoutVersion::V1)
            .build()
            .is_ok());
    }

    /// V1 encodes namespace components and keys separately under a dedicated prefix,
    /// so it neither reads nor collides with V0 objects.
    #[test]
    fn v1_keeps_namespaces_and_v0_objects_separate() {
        let backend = Arc::new(CountingOssClient {
            inner: InMemoryOssClient::new(),
            lists: std::sync::atomic::AtomicUsize::new(0),
            gets: std::sync::atomic::AtomicUsize::new(0),
        });
        let legacy_client: Arc<dyn OssClient> = backend.clone();
        let exact_client: Arc<dyn OssClient> = backend.clone();
        let store = OssStore::builder()
            .client(legacy_client)
            .bucket_name("test-bucket")
            .build()
            .unwrap();
        let exact = OssStore::builder()
            .client(exact_client)
            .bucket_name("test-bucket")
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

        exact.put(&parent, "//b/k", value("parent"));
        exact.put(&parent, "b/k-extra", value("extra"));
        exact.put(&child, "k", value("child"));
        exact.put(&slash_component, "k", value("slash"));
        assert_eq!(
            backend
                .inner
                .list_all("test/store-v1/ns-61./data/k622f")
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
        let unicode_key = "\u{8d44}\u{6599}/\u{1f9ea}.json";
        let unicode_prefix = "\u{8d44}\u{6599}/";
        let empty_component = vec![String::new()];
        exact.put(&[], unicode_key, value("root"));
        exact.put(&empty_component, unicode_key, value("empty component"));
        assert_eq!(
            exact.list_keys(&[], Some(unicode_prefix), 1, 0),
            vec![unicode_key]
        );
        assert_eq!(content(&exact.get(&[], unicode_key).unwrap()), "root");
        assert_eq!(
            content(&exact.get(&empty_component, unicode_key).unwrap()),
            "empty component"
        );
    }
}
