//! Object key layout helpers shared by the COS-backed components.
//!
//! Faithful to the Java layout in `CosAgentStateStore` / `CosBaseStore` /
//! `CosRemoteSnapshotClient`.

/// Anonymous user namespace segment used when no `userId` is supplied.
pub const ANON_USER: &str = "__anon__";

/// Default prefix for the agent state store (`CosAgentStateStore`).
pub const DEFAULT_STATE_PREFIX: &str = "agentscope/state/";

/// Default prefix for the base store (`CosBaseStore`).
pub const DEFAULT_STORE_PREFIX: &str = "agentscope/store/";

/// Default top-level prefix used by the distributed store.
pub const DEFAULT_DISTRIBUTED_PREFIX: &str = "agentscope/";

pub const JSON_SUFFIX: &str = ".json";
pub const LIST_SUFFIX: &str = ".list.json";
pub const HASH_SUFFIX: &str = ".list.hash";
pub const VERSION_SUFFIX: &str = ".version";
pub const SNAPSHOT_SUFFIX: &str = ".tar";

/// Normalizes a user id, mapping `None`/blank to [`ANON_USER`].
pub fn normalize_user(user_id: Option<&str>) -> String {
    match user_id {
        Some(u) if !u.trim().is_empty() => u.to_string(),
        _ => ANON_USER.to_string(),
    }
}

/// Normalizes a key prefix: backslashes to slashes, strip leading slashes,
/// ensure a single trailing slash. Returns `default` when blank.
pub fn normalize_prefix(prefix: Option<&str>, default: &str) -> String {
    match prefix {
        Some(p) if !p.trim().is_empty() => {
            let mut p = p.replace('\\', "/");
            while p.starts_with('/') {
                p.remove(0);
            }
            if !p.is_empty() && !p.ends_with('/') {
                p.push('/');
            }
            if p.is_empty() {
                default.to_string()
            } else {
                p
            }
        }
        _ => default.to_string(),
    }
}

/// Like [`normalize_prefix`] but the default is the empty string (snapshot client).
pub fn normalize_optional_prefix(prefix: Option<&str>) -> String {
    normalize_prefix(prefix, "")
}

/// Strips leading `/` characters from an item key.
pub fn strip_leading_slashes(s: &str) -> &str {
    s.trim_start_matches('/')
}

/// Validates that a snapshot id is a safe single path segment.
pub fn validate_snapshot_id(id: &str) -> crate::Result<()> {
    if id.trim().is_empty() {
        return Err(crate::CosError::Config(
            "snapshotId must not be blank".to_string(),
        ));
    }
    if id.contains('/') || id.contains('\\') || id.contains("..") || id.contains('\0') {
        return Err(crate::CosError::Config(format!(
            "snapshotId contains unsafe characters: {id}"
        )));
    }
    Ok(())
}

/// Builds the `{prefix}{user}/{session}/` prefix for a session's state objects.
pub fn session_prefix(
    prefix: &str,
    user_id: Option<&str>,
    session_id: &str,
) -> crate::Result<String> {
    if session_id.trim().is_empty() {
        return Err(crate::CosError::Config(
            "sessionId must not be blank".to_string(),
        ));
    }
    Ok(format!("{prefix}{}/{session_id}/", normalize_user(user_id)))
}

/// Builds `{prefix}{ns0}/{ns1}/.../` for the base store namespace layout.
pub fn namespace_prefix(key_prefix: &str, namespace: &[String]) -> String {
    let mut sb = String::from(key_prefix);
    for component in namespace {
        sb.push_str(component);
        sb.push('/');
    }
    sb
}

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

/// Marks the V1 namespace component prefix: `{keyPrefix}ns-{hex}.{hex}./`.
pub const V1_NAMESPACE_MARKER: &str = "ns-";

/// V1 data object prefix inside a namespace.
pub const V1_DATA_PREFIX: &str = "data/k";

/// V1 version object prefix inside a namespace.
pub const V1_VERSION_PREFIX: &str = "vers/k";

/// Hex-encodes a V1 namespace component or key (lowercase, no separator).
pub fn encode_v1(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for byte in value.as_bytes() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Decodes a V1 hex segment, rejecting spellings that would not round-trip to the
/// same address (uppercase hex, odd length, invalid UTF-8, leading `/`).
pub fn decode_v1(encoded: &str) -> Option<String> {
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
pub fn namespace_prefix_v1(key_prefix: &str, namespace: &[String]) -> String {
    let mut sb = String::from(key_prefix);
    sb.push_str(V1_NAMESPACE_MARKER);
    for component in namespace {
        sb.push_str(&encode_v1(component));
        sb.push('.');
    }
    sb.push('/');
    sb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_prefixes_use_the_default() {
        assert_eq!(
            normalize_prefix(None, DEFAULT_STATE_PREFIX),
            DEFAULT_STATE_PREFIX
        );
        assert_eq!(
            normalize_prefix(Some(""), DEFAULT_STATE_PREFIX),
            DEFAULT_STATE_PREFIX
        );
        assert_eq!(
            normalize_prefix(Some("   "), DEFAULT_STATE_PREFIX),
            DEFAULT_STATE_PREFIX
        );
        // A prefix that is nothing but separators normalizes to empty and therefore
        // also falls back to the default.
        assert_eq!(
            normalize_prefix(Some("/"), DEFAULT_STATE_PREFIX),
            DEFAULT_STATE_PREFIX
        );
        assert_eq!(
            normalize_prefix(Some("\\"), DEFAULT_STATE_PREFIX),
            DEFAULT_STATE_PREFIX
        );
    }

    #[test]
    fn prefixes_strip_leading_slashes_and_gain_a_trailing_one() {
        assert_eq!(normalize_prefix(Some("a/b"), "d"), "a/b/");
        assert_eq!(normalize_prefix(Some("/a/b"), "d"), "a/b/");
        assert_eq!(normalize_prefix(Some("///a/b/"), "d"), "a/b/");
        assert_eq!(normalize_prefix(Some("a\\b"), "d"), "a/b/");
        // Java only validates `isBlank()`; surrounding spaces inside a non-blank
        // prefix are preserved verbatim.
        assert_eq!(normalize_prefix(Some(" agentscope "), "d"), " agentscope /");
        // The empty default keeps the prefix empty (snapshot layout).
        assert_eq!(normalize_optional_prefix(None), "");
        assert_eq!(normalize_optional_prefix(Some("/snap/")), "snap/");
    }

    #[test]
    fn keys_and_users_normalize_like_java() {
        assert_eq!(strip_leading_slashes("/a/b"), "a/b");
        assert_eq!(strip_leading_slashes("///a"), "a");
        assert_eq!(strip_leading_slashes("a/b"), "a/b");
        assert_eq!(strip_leading_slashes(""), "");

        assert_eq!(normalize_user(None), ANON_USER);
        assert_eq!(normalize_user(Some("")), ANON_USER);
        assert_eq!(normalize_user(Some("  ")), ANON_USER);
        assert_eq!(normalize_user(Some("u1")), "u1");
    }

    #[test]
    fn session_and_namespace_prefixes() {
        assert_eq!(
            session_prefix("agentscope/state/", Some("u1"), "s1").unwrap(),
            "agentscope/state/u1/s1/"
        );
        assert_eq!(
            session_prefix("agentscope/state/", None, "s1").unwrap(),
            "agentscope/state/__anon__/s1/"
        );
        assert!(session_prefix("p/", Some("u"), "").is_err());
        assert!(session_prefix("p/", Some("u"), "   ").is_err());

        assert_eq!(
            namespace_prefix("agentscope/store/", &[]),
            "agentscope/store/"
        );
        assert_eq!(
            namespace_prefix("agentscope/store/", &[String::from("a"), String::from("b")]),
            "agentscope/store/a/b/"
        );
    }

    #[test]
    fn v1_namespace_prefixes_and_hex_round_trip() {
        assert_eq!(
            namespace_prefix_v1("test/store-v1/", &[]),
            "test/store-v1/ns-/"
        );
        assert_eq!(
            namespace_prefix_v1("test/store-v1/", &[String::from("")]),
            "test/store-v1/ns-./"
        );
        assert_eq!(
            namespace_prefix_v1("test/store-v1/", &[String::from("a")]),
            "test/store-v1/ns-61./"
        );
        assert_eq!(
            namespace_prefix_v1("test/store-v1/", &[String::from("a"), String::from("b")]),
            "test/store-v1/ns-61.62./"
        );
        assert_eq!(
            namespace_prefix_v1("test/store-v1/", &[String::from("a/b")]),
            "test/store-v1/ns-612f62./"
        );

        assert_eq!(encode_v1("b/k"), "622f6b");
        assert_eq!(decode_v1("622f6b").as_deref(), Some("b/k"));
        assert_eq!(decode_v1("").as_deref(), Some(""));
        // Uppercase hex, odd length, invalid UTF-8 and a decoded leading slash do not
        // round-trip to the same address and are rejected.
        assert_eq!(decode_v1("622F6B"), None);
        assert_eq!(decode_v1("622f6"), None);
        assert_eq!(decode_v1("ff"), None);
        assert_eq!(decode_v1("zz"), None);
        assert_eq!(decode_v1("2f6b"), None);
    }

    #[test]
    fn snapshot_ids_reject_unsafe_segments() {
        assert!(validate_snapshot_id("snap-1").is_ok());
        for id in ["", "   ", "a/b", "a\\b", "..", "a/../b", "a\0b"] {
            assert!(validate_snapshot_id(id).is_err(), "should reject {id:?}");
        }
    }
}
