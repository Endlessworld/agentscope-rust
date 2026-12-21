//! Logical session identity, mirroring `io.agentscope.core.session.ThreadKey`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use crate::journal::journal_error;

/// Logical identity; storage namespaces remain the responsibility of the workspace backend.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ThreadKey {
    pub user_id: Option<String>,
    pub agent_id: String,
    pub session_id: String,
}

impl ThreadKey {
    /// Creates a key, rejecting empty required identities.
    pub fn new(
        user_id: Option<impl Into<String>>,
        agent_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> crate::error::Result<Self> {
        let agent_id = agent_id.into();
        let session_id = session_id.into();
        if agent_id.trim().is_empty() || session_id.trim().is_empty() {
            return Err(journal_error("Empty session identity"));
        }
        // A blank user is anonymous (Java `normalizeUser`): the storage side
        // normalizes the same way when listing, so the key written here must already
        // point at the anonymous directory or the listed key would not round-trip.
        let user_id = user_id
            .map(Into::into)
            .filter(|user: &String| !user.trim().is_empty());
        Ok(Self {
            user_id,
            agent_id,
            session_id,
        })
    }

    /// Storage path: `.agentscope/sessions/{agent}/{user}/{session}`, each component encoded
    /// so arbitrary ids cannot escape the namespace.
    ///
    /// Sessions used to live in `agents/{agent}/sessions/...` inside the workspace. That
    /// polluted the project tree, so they moved under `.agentscope`; the old layout is still
    /// readable through [`legacy_storage_path`](Self::legacy_storage_path).
    pub fn storage_path(&self) -> String {
        format!(
            ".agentscope/sessions/{}/{}/{}",
            encode(&self.agent_id),
            encode(self.user_id.as_deref().unwrap_or("")),
            encode(&self.session_id)
        )
    }

    /// The pre-migration location of the same session: `agents/{agent}/sessions/{user}/{session}`.
    ///
    /// Read-only fallback: a session that only exists here keeps being opened in place so
    /// upgrading does not make old conversations disappear.
    pub fn legacy_storage_path(&self) -> String {
        format!(
            "agents/{}/sessions/{}/{}",
            encode(&self.agent_id),
            encode(self.user_id.as_deref().unwrap_or("")),
            encode(&self.session_id)
        )
    }
}

fn encode(value: &str) -> String {
    format!("s_{}", URL_SAFE_NO_PAD.encode(value.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_path_encodes_each_component() {
        let key = ThreadKey::new(Some("alice"), "cost-assistant", "conversation/001").unwrap();
        // `s_YWxpY2U` is URL-safe base64 of "alice" without padding.
        assert_eq!(
            key.storage_path(),
            ".agentscope/sessions/s_Y29zdC1hc3Npc3RhbnQ/s_YWxpY2U/s_Y29udmVyc2F0aW9uLzAwMQ"
        );
        // The encoded path never contains a raw separator from the id.
        assert!(!key.storage_path().contains("conversation/001"));
    }

    #[test]
    fn the_legacy_path_keeps_the_old_layout() {
        let key = ThreadKey::new(Some("alice"), "cost-assistant", "conversation/001").unwrap();
        assert_eq!(
            key.legacy_storage_path(),
            "agents/s_Y29zdC1hc3Npc3RhbnQ/sessions/s_YWxpY2U/s_Y29udmVyc2F0aW9uLzAwMQ"
        );
        assert_ne!(key.storage_path(), key.legacy_storage_path());
    }

    #[test]
    fn anonymous_user_encodes_empty_string() {
        let key = ThreadKey::new(None::<String>, "agent", "s1").unwrap();
        assert!(key
            .storage_path()
            .starts_with(".agentscope/sessions/s_YWdlbnQ/s_/s_"));
        assert!(key
            .legacy_storage_path()
            .starts_with("agents/s_YWdlbnQ/sessions/s_/s_"));
    }

    #[test]
    fn blank_identity_is_rejected() {
        assert!(ThreadKey::new(None::<String>, "  ", "s1").is_err());
        assert!(ThreadKey::new(None::<String>, "agent", "").is_err());
    }

    #[test]
    fn a_blank_user_is_anonymous() {
        let blank = ThreadKey::new(Some("   "), "agent", "s1").unwrap();
        assert_eq!(blank.user_id, None);
        assert_eq!(
            blank.storage_path(),
            ThreadKey::new(None::<String>, "agent", "s1")
                .unwrap()
                .storage_path()
        );
    }

    #[test]
    fn distinct_ids_never_collide_on_path() {
        let a = ThreadKey::new(Some("u"), "agent", "a/b").unwrap();
        let b = ThreadKey::new(Some("u"), "agent", "a%2Fb").unwrap();
        assert_ne!(a.storage_path(), b.storage_path());
    }
}
