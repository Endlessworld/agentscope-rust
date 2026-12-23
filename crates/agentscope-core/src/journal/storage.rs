//! Narrow atomic storage capability, mirroring `AtomicJournalStorage`.
//!
//! Compare-and-set must be atomic across all writers sharing this namespace. A missing value
//! is `Ok(None)`; read/write failures are errors. Implementations must durably store bytes
//! before acknowledging.

use std::collections::HashMap;

use async_trait::async_trait;

use super::journal_error;

/// A stored value paired with its storage version.
///
/// `version` must advance on every write; `expected_version = 0` means "create if absent".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageValue {
    pub version: u64,
    pub bytes: Vec<u8>,
}

impl StorageValue {
    pub fn new(version: u64, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            version,
            bytes: bytes.into(),
        }
    }
}

/// Atomic session storage. Runtime journal storage must not be writable through model
/// filesystem tools.
#[async_trait]
pub trait AtomicJournalStorage: Send + Sync {
    /// Reads a value; `Ok(None)` when absent.
    async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>>;

    /// Reads several values in one round-trip when the backend can; paths that do not exist
    /// are absent from the result. The default falls back to per-path reads.
    async fn read_all(
        &self,
        paths: &[String],
    ) -> crate::error::Result<HashMap<String, StorageValue>> {
        let mut values = HashMap::new();
        for path in paths {
            if let Some(value) = self.read(path).await? {
                values.insert(path.clone(), value);
            }
        }
        Ok(values)
    }

    /// Atomic compare-and-set. `expected_version = 0` creates only when absent.
    async fn compare_and_set(
        &self,
        path: &str,
        expected_version: u64,
        bytes: &[u8],
    ) -> crate::error::Result<bool>;

    /// Optional read-only discovery under a prefix. Recovery never uses listing.
    async fn list_paths(&self, _prefix: &str) -> crate::error::Result<Vec<String>> {
        Err(journal_error(
            "This session storage does not support discovery",
        ))
    }

    /// Deletes a value; `Ok(false)` when it was already gone.
    ///
    /// Only reclaimed history uses this. A backend without deletion reports an error, and the
    /// journal then keeps the commits a snapshot already covers.
    async fn remove(&self, _path: &str) -> crate::error::Result<bool> {
        Err(journal_error(
            "This session storage does not support deletion",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MapStorage {
        values: HashMap<String, Vec<u8>>,
    }

    #[async_trait]
    impl AtomicJournalStorage for MapStorage {
        async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>> {
            Ok(self
                .values
                .get(path)
                .map(|bytes| StorageValue::new(1, bytes.clone())))
        }

        async fn compare_and_set(
            &self,
            _path: &str,
            _expected_version: u64,
            _bytes: &[u8],
        ) -> crate::error::Result<bool> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn read_all_keeps_requested_paths_and_skips_missing_ones() {
        let storage = MapStorage {
            values: HashMap::from([
                ("a".to_string(), b"first".to_vec()),
                ("b".to_string(), b"second".to_vec()),
            ]),
        };
        let paths = vec![
            "a".to_string(),
            "missing".to_string(),
            "b".to_string(),
            "a".to_string(),
        ];
        let values = storage.read_all(&paths).await.unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(values["a"].bytes, b"first".to_vec());
        assert_eq!(values["b"].bytes, b"second".to_vec());
        assert!(!values.contains_key("missing"));
    }
}
