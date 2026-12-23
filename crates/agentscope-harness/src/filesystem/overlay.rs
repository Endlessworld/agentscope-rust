//! Layered filesystem overlaying a writable "upper" store on a shared "lower" store,
//! mirroring `OverlayFilesystem` (copy-on-write semantics).
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::{Error, Result};
use async_trait::async_trait;

use super::{entry_key, FileData, FileInfo, Filesystem, GrepMatch};

/// A copy-on-write overlay of two filesystems: reads check the upper layer first and fall back to
/// the lower; writes always target the upper layer.
pub struct OverlayFilesystem {
    upper: Arc<dyn Filesystem>,
    lower: Arc<dyn Filesystem>,
}
impl OverlayFilesystem {
    pub fn new(upper: Arc<dyn Filesystem>, lower: Arc<dyn Filesystem>) -> Self {
        Self { upper, lower }
    }

    pub fn upper(&self) -> &dyn Filesystem {
        self.upper.as_ref()
    }

    pub fn lower(&self) -> &dyn Filesystem {
        self.lower.as_ref()
    }
}

#[async_trait]
impl Filesystem for OverlayFilesystem {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn kind(&self) -> super::FilesystemKind {
        super::FilesystemKind::Overlay
    }

    async fn ls(&self, ctx: &RuntimeContext, path: &str) -> Result<Vec<FileInfo>> {
        let upper = self.upper.ls(ctx, path).await.unwrap_or_default();
        let lower = self.lower.ls(ctx, path).await.unwrap_or_default();
        let mut merged: BTreeMap<String, FileInfo> = BTreeMap::new();
        // Merged by normalized key: the upper layer must win even when the two backends
        // spell the same entry differently (`/src/` vs `src/`).
        for fi in lower {
            merged.insert(entry_key(&fi.path), fi);
        }
        for fi in upper {
            merged.insert(entry_key(&fi.path), fi);
        }
        Ok(merged.into_values().collect())
    }

    async fn read(
        &self,
        ctx: &RuntimeContext,
        path: &str,
        offset: usize,
        limit: usize,
    ) -> Result<FileData> {
        if self.upper.exists(ctx, path).await.unwrap_or(false) {
            self.upper.read(ctx, path, offset, limit).await
        } else {
            self.lower.read(ctx, path, offset, limit).await
        }
    }

    async fn write(&self, ctx: &RuntimeContext, path: &str, content: &str) -> Result<()> {
        self.upper.write(ctx, path, content).await
    }

    async fn write_bytes(&self, ctx: &RuntimeContext, path: &str, content: &[u8]) -> Result<()> {
        self.upper.write_bytes(ctx, path, content).await
    }

    async fn edit(
        &self,
        ctx: &RuntimeContext,
        path: &str,
        old: &str,
        new: &str,
        replace_all: bool,
    ) -> Result<usize> {
        if self.upper.exists(ctx, path).await.unwrap_or(false) {
            return self.upper.edit(ctx, path, old, new, replace_all).await;
        }
        if self.lower.exists(ctx, path).await.unwrap_or(false) {
            // copy-on-write: copy lower content into upper, then edit there
            let src = self.lower.read(ctx, path, 0, 0).await?;
            self.upper.write(ctx, path, &src.content).await?;
            return self.upper.edit(ctx, path, old, new, replace_all).await;
        }
        Err(Error::Tool(format!("File not found: {path}")))
    }

    async fn grep(
        &self,
        ctx: &RuntimeContext,
        pattern: &str,
        path: Option<&str>,
        glob: Option<&str>,
    ) -> Result<Vec<GrepMatch>> {
        let upper = self
            .upper
            .grep(ctx, pattern, path, glob)
            .await
            .unwrap_or_default();
        let lower = self
            .lower
            .grep(ctx, pattern, path, glob)
            .await
            .unwrap_or_default();
        let mut merged: Vec<GrepMatch> = Vec::with_capacity(upper.len() + lower.len());
        // Upper-first per *file*: a lower match survives only when the upper layer does not hold
        // that file. Keying on "path:line" instead let a lower match on a line the edited upper
        // file no longer has stay visible (#2448).
        let mut shadowed: BTreeSet<String> = upper.iter().map(|m| entry_key(&m.path)).collect();
        merged.extend(upper);
        for m in lower {
            let key = entry_key(&m.path);
            if !shadowed.contains(&key) && self.upper.exists(ctx, &m.path).await.unwrap_or(false) {
                shadowed.insert(key.clone());
            }
            if shadowed.contains(&key) {
                continue;
            }
            merged.push(m);
        }
        merged.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
        Ok(merged)
    }

    async fn glob(&self, ctx: &RuntimeContext, pattern: &str, path: &str) -> Result<Vec<FileInfo>> {
        let upper = self
            .upper
            .glob(ctx, pattern, path)
            .await
            .unwrap_or_default();
        let lower = self
            .lower
            .glob(ctx, pattern, path)
            .await
            .unwrap_or_default();
        let mut merged: BTreeMap<String, FileInfo> = BTreeMap::new();
        for fi in lower {
            merged.insert(fi.path.clone(), fi);
        }
        for fi in upper {
            merged.insert(fi.path.clone(), fi);
        }
        Ok(merged.into_values().collect())
    }

    async fn delete(&self, ctx: &RuntimeContext, path: &str) -> Result<()> {
        if self.upper.exists(ctx, path).await.unwrap_or(false) {
            self.upper.delete(ctx, path).await
        } else if self.lower.exists(ctx, path).await.unwrap_or(false) {
            Err(Error::Tool(format!("Cannot delete shared file: {path}")))
        } else {
            Ok(())
        }
    }

    async fn move_path(&self, ctx: &RuntimeContext, from: &str, to: &str) -> Result<()> {
        if self.upper.exists(ctx, from).await.unwrap_or(false) {
            return self.upper.move_path(ctx, from, to).await;
        }
        if self.lower.exists(ctx, from).await.unwrap_or(false) {
            let src = self.lower.read(ctx, from, 0, 0).await?;
            return self.upper.write(ctx, to, &src.content).await;
        }
        Err(Error::Tool(format!("Source not found: {from}")))
    }

    async fn exists(&self, ctx: &RuntimeContext, path: &str) -> Result<bool> {
        Ok(self.upper.exists(ctx, path).await.unwrap_or(false)
            || self.lower.exists(ctx, path).await.unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::LocalFilesystem;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fs_overlay_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Backend that reports listing entries verbatim, so a test can mimic a remote
    /// store spelling the same directory differently from the local one.
    struct FixedListing {
        entries: Vec<FileInfo>,
    }

    #[async_trait]
    impl Filesystem for FixedListing {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        async fn ls(&self, _ctx: &RuntimeContext, _path: &str) -> Result<Vec<FileInfo>> {
            Ok(self.entries.clone())
        }
        async fn read(
            &self,
            _ctx: &RuntimeContext,
            path: &str,
            _offset: usize,
            _limit: usize,
        ) -> Result<FileData> {
            Err(Error::Tool(format!("read: {path}")))
        }
        async fn write(&self, _ctx: &RuntimeContext, path: &str, _content: &str) -> Result<()> {
            Err(Error::Tool(format!("write: {path}")))
        }
        async fn edit(
            &self,
            _ctx: &RuntimeContext,
            path: &str,
            _old: &str,
            _new: &str,
            _replace_all: bool,
        ) -> Result<usize> {
            Err(Error::Tool(format!("edit: {path}")))
        }
        async fn grep(
            &self,
            _ctx: &RuntimeContext,
            _pattern: &str,
            _path: Option<&str>,
            _glob: Option<&str>,
        ) -> Result<Vec<GrepMatch>> {
            Ok(Vec::new())
        }
        async fn glob(
            &self,
            _ctx: &RuntimeContext,
            _pattern: &str,
            _path: &str,
        ) -> Result<Vec<FileInfo>> {
            Ok(Vec::new())
        }
        async fn delete(&self, _ctx: &RuntimeContext, _path: &str) -> Result<()> {
            Ok(())
        }
        async fn move_path(&self, _ctx: &RuntimeContext, _from: &str, _to: &str) -> Result<()> {
            Ok(())
        }
        async fn exists(&self, _ctx: &RuntimeContext, _path: &str) -> Result<bool> {
            Ok(false)
        }
    }

    // #4071(a): the local backend reports `/src/` while a remote one reports `src/`;
    // one entry must remain and the upper layer must win.
    #[tokio::test]
    async fn ls_merges_one_directory_spelled_two_ways() {
        let lower = Arc::new(FixedListing {
            entries: vec![FileInfo::dir("/src/"), FileInfo::file("/a.txt", 1)],
        });
        let upper = Arc::new(FixedListing {
            entries: vec![FileInfo::dir("src/")],
        });
        let overlay = OverlayFilesystem::new(upper, lower);
        let listed = overlay.ls(&RuntimeContext::default(), "/").await.unwrap();
        let srcs: Vec<&FileInfo> = listed
            .iter()
            .filter(|f| entry_key(&f.path) == "src")
            .collect();
        assert_eq!(srcs.len(), 1, "one entry per directory: {listed:?}");
        assert_eq!(srcs[0].path, "src/", "the upper spelling must win");
        assert_eq!(listed.len(), 2, "listing: {listed:?}");
    }

    #[tokio::test]
    async fn grep_hides_lower_matches_of_a_copied_up_file() {
        let root = temp_dir("grep_shadow");
        let upper = Arc::new(LocalFilesystem::sandboxed(root.join("upper")));
        let lower = Arc::new(LocalFilesystem::sandboxed(root.join("lower")));
        std::fs::create_dir_all(root.join("upper")).unwrap();
        std::fs::create_dir_all(root.join("lower")).unwrap();
        let ctx = RuntimeContext::default();

        lower.write(&ctx, "/shared.md", "alpha").await.unwrap();
        lower.write(&ctx, "/lower-only.md", "alpha").await.unwrap();
        // The upper copy of `shared.md` no longer contains the pattern.
        upper.write(&ctx, "/shared.md", "beta").await.unwrap();

        let overlay = OverlayFilesystem::new(upper, lower);
        let mut paths: Vec<String> = overlay
            .grep(&ctx, "alpha", Some("/"), None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["/lower-only.md".to_string()],
            "an edited upper file must shadow the lower file's stale matches"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
