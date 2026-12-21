//! Sandbox workspace helpers, mirroring
//! `WorkspaceMountSupport`, `WorkspaceArchiveExtractor` and `WorkspaceProjectionApplier`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use agentscope_core::error::{Error, Result};
use sha2::Digest;

use super::layout::{BindMountEntry, LayoutSpec, WorkspaceEntry};
use super::workspace_spec::WorkspaceSpec;

/// Helpers for [`BindMountEntry`] handling.
pub struct WorkspaceMountSupport;

impl WorkspaceMountSupport {
    /// Relative workspace paths (POSIX-style, no leading slash) for every bind mount in
    /// the spec tree, in stable iteration order.
    pub fn bind_mount_relative_paths(spec: &LayoutSpec) -> Vec<String> {
        let mut out = Vec::new();
        walk(&spec.entries, "", &mut out);
        out
    }

    pub fn has_bind_mounts(spec: &LayoutSpec) -> bool {
        !Self::bind_mount_relative_paths(spec).is_empty()
    }

    /// Absolute mount path inside the sandbox for a top-level entry key.
    pub fn container_mount_path(workspace_root: &str, entry_key: &str) -> String {
        let root = workspace_root.strip_suffix('/').unwrap_or(workspace_root);
        let key = entry_key
            .strip_prefix('/')
            .unwrap_or(entry_key)
            .replace('\\', "/");
        format!("{root}/{key}")
    }

    /// `tar` CLI `--exclude` arguments (`./relative`) for each bind mount path.
    pub fn tar_exclude_args_for_bind_mounts(spec: &LayoutSpec) -> Vec<String> {
        Self::bind_mount_relative_paths(spec)
            .into_iter()
            .filter(|rel| !rel.is_empty())
            .map(|rel| format!("--exclude=./{}", rel.replace('\\', "/")))
            .collect()
    }

    /// `tar` CLI `--exclude` arguments (`./relative`) for the bind mounts carried on a
    /// [`WorkspaceSpec`] (the backend-facing subset of a [`LayoutSpec`]).
    pub fn tar_exclude_args_for_workspace_spec(spec: &WorkspaceSpec) -> Vec<String> {
        spec.bind_mount_relative_paths()
            .into_iter()
            .filter(|rel| !rel.is_empty())
            .map(|rel| format!("--exclude=./{}", rel.replace('\\', "/")))
            .collect()
    }

    /// Top-level [`BindMountEntry`] instances keyed by entry key.
    pub fn top_level_bind_mounts(spec: &LayoutSpec) -> BTreeMap<String, BindMountEntry> {
        spec.entries
            .iter()
            .filter_map(|(k, v)| match v {
                WorkspaceEntry::BindMount(b) => Some((k.clone(), b.clone())),
                _ => None,
            })
            .collect()
    }

    /// Normalized absolute host path.
    pub fn normalized_host_path(host_path: &str) -> String {
        if host_path.trim().is_empty() {
            return String::new();
        }
        let path = Path::new(host_path);
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        };
        normalize_lexical(&absolute)
            .to_string_lossy()
            .replace('\\', "/")
    }
}

fn walk(entries: &BTreeMap<String, WorkspaceEntry>, prefix: &str, out: &mut Vec<String>) {
    for (key, value) in entries {
        let rel = if prefix.is_empty() {
            key.replace('\\', "/")
        } else {
            format!("{prefix}/{}", key.replace('\\', "/"))
        };
        match value {
            WorkspaceEntry::BindMount(_) => out.push(rel),
            WorkspaceEntry::Dir(dir) if !dir.children.is_empty() => {
                walk(&dir.children, &rel, out);
            }
            _ => {}
        }
    }
}

/// Securely extracts tar archives into a target directory, defending against the
/// "Zip Slip" class of path traversal attacks.
pub struct WorkspaceArchiveExtractor;

impl WorkspaceArchiveExtractor {
    /// Extracts a tar archive (bytes) into `dest_root`, which must already exist.
    ///
    /// Rejects entries with absolute paths, `..` segments, or null bytes; verifies the
    /// resolved destination stays within the canonical root.
    pub fn extract_tar_bytes(dest_root: &Path, archive: &[u8]) -> Result<()> {
        let canonical_root = normalize_lexical(dest_root);
        let mut offset = 0usize;

        while offset + 512 <= archive.len() {
            let header = &archive[offset..offset + 512];
            // Two consecutive zero blocks mark the end of the archive.
            if header.iter().all(|b| *b == 0) {
                break;
            }
            let name = read_cstr(&header[0..100]);
            let prefix = read_cstr(&header[345..500]);
            let full_name = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let size = parse_octal(&header[124..136]).unwrap_or(0);
            let typeflag = header[156] as char;
            offset += 512;

            let is_dir = typeflag == '5' || full_name.ends_with('/');
            let data_len = if is_dir { 0 } else { size };
            if !full_name.is_empty() {
                let dest = secure_join(&canonical_root, &full_name)?;
                if is_dir {
                    std::fs::create_dir_all(&dest).map_err(Error::Io)?;
                } else {
                    let end = (offset + data_len).min(archive.len());
                    let data = &archive[offset..end];
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent).map_err(Error::Io)?;
                    }
                    std::fs::write(&dest, data).map_err(Error::Io)?;
                }
            }
            offset += data_len.div_ceil(512) * 512;
        }
        Ok(())
    }
}

fn validate_entry_name(name: &str) -> Result<()> {
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(Error::Tool(format!(
            "Tar entry has absolute path (rejected): {name}"
        )));
    }
    if name.contains('\0') {
        return Err(Error::Tool(format!(
            "Tar entry name contains null byte (rejected): {name}"
        )));
    }
    for segment in name.split(['/', '\\']) {
        if segment == ".." {
            return Err(Error::Tool(format!(
                "Tar entry contains path traversal (rejected): {name}"
            )));
        }
    }
    Ok(())
}

fn secure_join(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_entry_name(rel)?;
    let dest = normalize_lexical(&root.join(rel));
    if !dest.starts_with(root) {
        return Err(Error::Tool(format!(
            "Tar entry escapes destination root: {rel}"
        )));
    }
    Ok(dest)
}

fn read_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn parse_octal(bytes: &[u8]) -> Option<usize> {
    let s = read_cstr(bytes);
    if s.is_empty() {
        return Some(0);
    }
    usize::from_str_radix(s.trim(), 8).ok()
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// One projected file: its bytes and the permission bits it carries in the source tree.
struct ProjectionFile {
    content: Vec<u8>,
    /// Unix permission bits. On a non-unix host the mode is [0o644](DEFAULT_FILE_MODE),
    /// which keeps the archive byte-identical to what this code always produced there.
    mode: u32,
}

/// Permission bits used when the host cannot report unix modes (and for new files).
const DEFAULT_FILE_MODE: u32 = 0o644;

/// Reads the unix permission bits of `path`, falling back to [`DEFAULT_FILE_MODE`].
fn source_file_mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o7777)
            .unwrap_or(DEFAULT_FILE_MODE)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        DEFAULT_FILE_MODE
    }
}

fn read_projection_file(path: &Path) -> Result<ProjectionFile> {
    Ok(ProjectionFile {
        content: std::fs::read(path).map_err(Error::Io)?,
        mode: source_file_mode(path),
    })
}

/// Projection result used at sandbox start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionPayload {
    /// Deterministic hash over projected file paths, modes and bytes.
    pub hash: String,
    /// Tar archive containing projected files.
    pub tar_bytes: Vec<u8>,
    /// Number of projected files.
    pub file_count: usize,
}

/// Builds a deterministic archive payload for workspace projection entries.
pub struct WorkspaceProjectionApplier;

impl WorkspaceProjectionApplier {
    /// Builds projection payload from all `WorkspaceProjection` items in the spec.
    pub fn build(spec: &LayoutSpec) -> Result<Option<ProjectionPayload>> {
        let mut projections = Vec::new();
        collect_projection_entries(&spec.entries, &mut projections);
        if projections.is_empty() {
            return Ok(None);
        }

        let mut files: BTreeMap<String, ProjectionFile> = BTreeMap::new();
        for entry in &projections {
            let source_root = entry.source_root.trim();
            if source_root.is_empty() {
                continue;
            }
            let source_root = normalize_lexical(&PathBuf::from(source_root));
            if !source_root.exists() || is_runtime_directory(source_root.file_name()) {
                continue;
            }
            let Ok(real_source_root) = std::fs::canonicalize(&source_root) else {
                continue;
            };
            if is_journal_tree(&real_source_root) {
                continue;
            }
            for root in &entry.include_roots {
                if root.trim().is_empty() {
                    continue;
                }
                let resolved = normalize_lexical(&source_root.join(root));
                let relative = resolved.strip_prefix(&source_root).unwrap_or(&resolved);
                if !resolved.starts_with(&source_root)
                    || contains_runtime_directory(relative)
                    || !resolved.exists()
                {
                    continue;
                }
                // Native Thread journals belong to the host even when a projected directory
                // contains a caller's workspace namespace.
                if is_runtime_target(&real_source_root, &resolved) {
                    continue;
                }
                let is_directory =
                    std::fs::symlink_metadata(&resolved).is_ok_and(|metadata| metadata.is_dir());
                if resolved.is_file() {
                    files.insert(normalize_path(root), read_projection_file(&resolved)?);
                } else if is_directory {
                    collect_dir_files(&source_root, &real_source_root, &resolved, &mut files)?;
                }
            }
        }

        if files.is_empty() {
            return Ok(None);
        }

        let mut hasher = sha2::Sha256::new();
        for (rel, file) in &files {
            hasher.update(rel.as_bytes());
            hasher.update([0u8]);
            // The mode is part of the projection: an executable helper that loses `+x` is a
            // different payload than the same bytes without it.
            hasher.update(file.mode.to_le_bytes());
            hasher.update(&file.content);
        }
        let hash = hex_lower(&hasher.finalize());

        let mut tar_bytes = Vec::new();
        for (rel, file) in &files {
            append_ustar_file(&mut tar_bytes, rel, &file.content, file.mode);
        }
        // Two zero blocks terminate the archive.
        tar_bytes.extend_from_slice(&[0u8; 1024]);

        let file_count = files.len();
        Ok(Some(ProjectionPayload {
            hash,
            tar_bytes,
            file_count,
        }))
    }
}

fn collect_projection_entries(
    entries: &BTreeMap<String, WorkspaceEntry>,
    out: &mut Vec<super::layout::WorkspaceProjectionEntry>,
) {
    for entry in entries.values() {
        match entry {
            WorkspaceEntry::WorkspaceProjection(p) => out.push(p.clone()),
            WorkspaceEntry::Dir(dir) if !dir.children.is_empty() => {
                collect_projection_entries(&dir.children, out);
            }
            _ => {}
        }
    }
}

fn collect_dir_files(
    root: &Path,
    real_root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, ProjectionFile>,
) -> Result<()> {
    let windows = cfg!(windows);
    // Iterative depth-first walk: a deep tree must not overflow the stack, and no directory
    // handle stays open across siblings. Mirrors Java `collectDirectory`.
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let children: Vec<PathBuf> = std::fs::read_dir(&current)
            .map_err(Error::Io)?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        // Reversed so the stack pops children in directory order.
        for child in children.into_iter().rev() {
            if is_runtime_directory(child.file_name()) {
                continue;
            }
            let Ok(metadata) = std::fs::symlink_metadata(&child) else {
                continue;
            };
            if metadata.is_dir() {
                // Windows junctions may be reported as ordinary directories.
                if !windows || !is_runtime_target(real_root, &child) {
                    stack.push(child);
                }
            } else if metadata.is_file()
                || (metadata.file_type().is_symlink()
                    && std::fs::metadata(&child).is_ok_and(|target| target.is_file())
                    && !is_runtime_target(real_root, &child))
            {
                let rel = child.strip_prefix(root).unwrap_or(&child);
                out.insert(
                    normalize_path(&rel.to_string_lossy()),
                    read_projection_file(&child)?,
                );
            }
        }
    }
    Ok(())
}

/// Case-insensitive match for the runtime directory segment (`.agentscope-runtime`).
fn is_runtime_directory(segment: Option<&std::ffi::OsStr>) -> bool {
    segment.is_some_and(|segment| {
        segment
            .to_string_lossy()
            .eq_ignore_ascii_case(".agentscope-runtime")
    })
}

fn contains_runtime_directory(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(segment) => is_runtime_directory(Some(segment)),
        _ => false,
    })
}

/// The runtime root itself, POSIX agent objects, and the Windows SQLite database.
fn is_journal_tree(path: &Path) -> bool {
    let mut previous: Option<&std::ffi::OsStr> = None;
    for component in path.components() {
        let Component::Normal(segment) = component else {
            continue;
        };
        if is_runtime_directory(previous) {
            let name = segment.to_string_lossy().to_ascii_lowercase();
            if name == "agents" || name == "journal.sqlite3" || name.starts_with("journal.sqlite3-")
            {
                return true;
            }
        }
        previous = Some(segment);
    }
    is_runtime_directory(previous)
}

/// Whether `path` (after resolving symlinks/junctions) lands inside a runtime directory.
fn is_runtime_target(real_source_root: &Path, path: &Path) -> bool {
    let Ok(real_path) = std::fs::canonicalize(path) else {
        return false;
    };
    match real_path.strip_prefix(real_source_root) {
        Ok(relative) => contains_runtime_directory(relative),
        Err(_) => contains_runtime_directory(&real_path),
    }
}

fn normalize_path(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches('/').to_string()
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Appends a minimal ustar header + content for a regular file.
fn append_ustar_file(out: &mut Vec<u8>, name: &str, content: &[u8], mode: u32) {
    let mut header = [0u8; 512];
    let (prefix, base) = split_ustar_name(name);
    write_field(&mut header[0..100], base);
    write_octal(&mut header[100..108], mode as u64);
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], content.len() as u64);
    write_octal(&mut header[136..148], 0);
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    write_field(&mut header[345..500], prefix);

    let checksum: u32 = header.iter().map(|b| *b as u32).sum();
    let chk = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(chk.as_bytes());

    out.extend_from_slice(&header);
    out.extend_from_slice(content);
    let pad = (512 - (content.len() % 512)) % 512;
    out.extend(std::iter::repeat(0u8).take(pad));
}

fn split_ustar_name(name: &str) -> (&str, &str) {
    if name.len() <= 100 {
        return ("", name);
    }
    match name.rmatch_indices('/').find(|(i, _)| *i <= 155) {
        Some((i, _)) => (&name[..i], &name[i + 1..]),
        None => ("", name),
    }
}

fn write_field(dst: &mut [u8], value: &str) {
    let bytes = value.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn write_octal(dst: &mut [u8], value: u64) {
    let s = format!("{:0width$o}", value, width = dst.len() - 1);
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&bytes[..n]);
    dst[n] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::sandbox::layout::{
        BindMountEntry, DirEntry, FileEntry, WorkspaceProjectionEntry,
    };

    fn layout_with_bind_mounts() -> LayoutSpec {
        let mut top = DirEntry::new();
        top.children.insert(
            "cache".to_string(),
            BindMountEntry::new("/host/cache").into(),
        );
        LayoutSpec::new()
            .entry("data", BindMountEntry::new("/host/data"))
            .entry("nest", top)
    }

    #[test]
    fn bind_mount_paths_walk_nested_tree() {
        let spec = layout_with_bind_mounts();
        let mut paths = WorkspaceMountSupport::bind_mount_relative_paths(&spec);
        paths.sort();
        assert_eq!(paths, vec!["data".to_string(), "nest/cache".to_string()]);
        assert!(WorkspaceMountSupport::has_bind_mounts(&spec));
        assert_eq!(
            WorkspaceMountSupport::container_mount_path("/workspace/", "/data"),
            "/workspace/data"
        );
        let mut excludes = WorkspaceMountSupport::tar_exclude_args_for_bind_mounts(&spec);
        excludes.sort();
        assert_eq!(excludes, vec!["--exclude=./data", "--exclude=./nest/cache"]);
        assert_eq!(WorkspaceMountSupport::top_level_bind_mounts(&spec).len(), 1);
    }

    #[test]
    fn no_bind_mounts_reports_empty() {
        let spec = LayoutSpec::new().entry("README.md", FileEntry::new("hi"));
        assert!(!WorkspaceMountSupport::has_bind_mounts(&spec));
        assert!(WorkspaceMountSupport::bind_mount_relative_paths(&spec).is_empty());
    }

    #[test]
    fn workspace_spec_bind_mounts_yield_tar_exclude_args() {
        assert!(WorkspaceSpec::default().bind_mounts.is_empty());
        assert!(WorkspaceMountSupport::tar_exclude_args_for_workspace_spec(
            &WorkspaceSpec::default()
        )
        .is_empty());
        let spec = WorkspaceSpec::new("/workspace")
            .with_bind_mount("data", "/host/data")
            .with_bind_mounts([("nested/cache", "/host/cache")]);
        assert_eq!(
            spec.bind_mount_relative_paths(),
            vec!["data".to_string(), "nested/cache".to_string()]
        );
        assert_eq!(
            WorkspaceMountSupport::tar_exclude_args_for_workspace_spec(&spec),
            vec!["--exclude=./data", "--exclude=./nested/cache"]
        );
    }

    #[test]
    fn extractor_rejects_path_traversal() {
        let dir = std::env::temp_dir().join(format!("asr_extract_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Build an archive with an escaping entry.
        let mut archive = Vec::new();
        append_ustar_file(&mut archive, "../escape.txt", b"evil", 0o644);
        archive.extend_from_slice(&[0u8; 1024]);

        let err = WorkspaceArchiveExtractor::extract_tar_bytes(&dir, &archive).unwrap_err();
        assert!(err.to_string().contains("traversal") || err.to_string().contains("escapes"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extractor_extracts_regular_file() {
        let dir = std::env::temp_dir().join(format!("asr_extract_ok_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut archive = Vec::new();
        append_ustar_file(&mut archive, "sub/hello.txt", b"hello world", 0o644);
        archive.extend_from_slice(&[0u8; 1024]);

        WorkspaceArchiveExtractor::extract_tar_bytes(&dir, &archive).unwrap();
        let content = std::fs::read_to_string(dir.join("sub/hello.txt")).unwrap();
        assert_eq!(content, "hello world");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn projection_preserves_the_source_file_mode() {
        // #4276: the projection used to write a fixed 0o644, so an executable helper arrived
        // in the sandbox without `+x` and the workspace snapshot lost its permissions.
        use std::os::unix::fs::PermissionsExt;
        let src = std::env::temp_dir().join(format!("asr_proj_mode_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(src.join("bin")).unwrap();
        let script = src.join("bin/run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let entry = WorkspaceProjectionEntry {
            ephemeral: false,
            source_root: src.to_string_lossy().to_string(),
            include_roots: vec!["bin".to_string()],
        };
        let spec = LayoutSpec::new().entry("project", entry);
        let payload = WorkspaceProjectionApplier::build(&spec).unwrap().unwrap();

        // The ustar mode field is the 8-byte octal field at offset 100.
        let mode = std::str::from_utf8(&payload.tar_bytes[100..107]).unwrap();
        assert_eq!(mode, "0000755");
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn projection_builds_hash_and_tar() {
        let src = std::env::temp_dir().join(format!("asr_proj_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("docs/a.md"), "alpha").unwrap();
        std::fs::write(src.join("docs/b.md"), "beta").unwrap();

        let entry = WorkspaceProjectionEntry {
            ephemeral: false,
            source_root: src.to_string_lossy().to_string(),
            include_roots: vec!["docs".to_string()],
        };
        let spec = LayoutSpec::new().entry("project", entry);
        let payload = WorkspaceProjectionApplier::build(&spec).unwrap().unwrap();
        assert_eq!(payload.file_count, 2);
        assert_eq!(payload.hash.len(), 64);
        assert!(!payload.tar_bytes.is_empty());

        // Rebuilding yields an identical hash (deterministic).
        let payload2 = WorkspaceProjectionApplier::build(&spec).unwrap().unwrap();
        assert_eq!(payload.hash, payload2.hash);
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn projection_absent_returns_none() {
        let spec = LayoutSpec::new().entry("README.md", FileEntry::new("hi"));
        assert!(WorkspaceProjectionApplier::build(&spec).unwrap().is_none());
    }

    fn temp_projection_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "asr_proj_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn projection_entry(root: &Path, include_roots: &[&str]) -> WorkspaceProjectionEntry {
        WorkspaceProjectionEntry {
            ephemeral: false,
            source_root: root.to_string_lossy().to_string(),
            include_roots: include_roots.iter().map(|r| (*r).to_string()).collect(),
        }
    }

    #[test]
    fn projection_excludes_the_runtime_directory_and_journal_trees() {
        // The runtime tree holds sessions / snapshots / SQLite journals that belong to the
        // host. None of it may be projected into a sandbox.
        let src = temp_projection_root("runtime");
        std::fs::create_dir_all(src.join("skills/demo")).unwrap();
        std::fs::create_dir_all(src.join("skills/.agentscope-runtime")).unwrap();
        std::fs::create_dir_all(src.join(".agentscope-runtime/agents/x/sessions/s1")).unwrap();
        std::fs::write(src.join("AGENTS.md"), "rules").unwrap();
        std::fs::write(src.join("skills/demo/SKILL.md"), "skill").unwrap();
        std::fs::write(src.join("skills/.agentscope-runtime/secret.md"), "nested").unwrap();
        std::fs::write(
            src.join(".agentscope-runtime/agents/x/sessions/s1/head.json"),
            "{}",
        )
        .unwrap();
        std::fs::write(src.join(".agentscope-runtime/journal.sqlite3-wal"), "wal").unwrap();

        // A nested runtime directory under an included root is skipped.
        let spec =
            LayoutSpec::new().entry("project", projection_entry(&src, &["AGENTS.md", "skills"]));
        let payload = WorkspaceProjectionApplier::build(&spec)
            .unwrap()
            .expect("projection");
        assert_eq!(payload.file_count, 2, "AGENTS.md + skills/demo/SKILL.md");
        let archive = String::from_utf8_lossy(&payload.tar_bytes).into_owned();
        assert!(archive.contains("AGENTS.md"));
        assert!(archive.contains("skills/demo/SKILL.md"));
        assert!(!archive.contains(".agentscope-runtime"), "{archive}");
        assert!(!archive.contains("secret.md"));
        assert!(!archive.contains("head.json"));

        // An include root that names the runtime directory or a journal tree is skipped too.
        let spec = LayoutSpec::new().entry(
            "project",
            projection_entry(
                &src,
                &[
                    "AGENTS.md",
                    "skills",
                    ".agentscope-runtime",
                    ".agentscope-runtime/agents",
                    ".agentscope-runtime/journal.sqlite3-wal",
                ],
            ),
        );
        assert_eq!(
            WorkspaceProjectionApplier::build(&spec)
                .unwrap()
                .expect("projection")
                .file_count,
            2
        );

        // A projection whose source root is the journal tree (or anything inside it) yields
        // nothing, even if the include roots themselves look harmless.
        let journal_dir = src.join(".agentscope-runtime/agents/x");
        std::fs::write(journal_dir.join("leak.md"), "leak").unwrap();
        for root in [
            journal_dir.clone(),
            src.join(".agentscope-runtime"),
            src.join(".agentscope-runtime/journal.sqlite3-wal"),
        ] {
            let spec =
                LayoutSpec::new().entry("project", projection_entry(&root, &["leak.md", "x", "."]));
            assert!(
                WorkspaceProjectionApplier::build(&spec).unwrap().is_none(),
                "a journal tree must never be projected: {}",
                root.display()
            );
        }
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn runtime_predicates_match_the_java_rules() {
        let runtime = std::ffi::OsStr::new(".AgentScope-Runtime");
        assert!(is_runtime_directory(Some(runtime)));
        assert!(!is_runtime_directory(Some(std::ffi::OsStr::new("runtime"))));
        assert!(contains_runtime_directory(Path::new(
            "skills/.agentscope-runtime/secret"
        )));
        assert!(!contains_runtime_directory(Path::new(
            "skills/.agentscope-runtime-old"
        )));
        assert!(is_journal_tree(Path::new("/w/.agentscope-runtime")));
        assert!(is_journal_tree(Path::new(
            "/w/.agentscope-runtime/agents/abc"
        )));
        assert!(is_journal_tree(Path::new(
            "/w/.agentscope-runtime/journal.sqlite3"
        )));
        assert!(is_journal_tree(Path::new(
            "/w/.agentscope-runtime/journal.sqlite3-wal"
        )));
        assert!(!is_journal_tree(Path::new(
            "/w/.agentscope-runtime/snapshots/s1"
        )));
        assert!(!is_journal_tree(Path::new("/w/skills/demo")));
    }

    #[cfg(unix)]
    #[test]
    fn projection_excludes_symlinks_that_resolve_into_the_runtime_directory() {
        use std::os::unix::fs::symlink;
        let src = temp_projection_root("runtime_symlink");
        std::fs::create_dir_all(src.join("skills/demo")).unwrap();
        std::fs::create_dir_all(src.join(".agentscope-runtime/agents/j/sessions/s1")).unwrap();
        std::fs::write(src.join("skills/demo/SKILL.md"), "skill").unwrap();
        std::fs::write(
            src.join(".agentscope-runtime/agents/j/sessions/s1/head.json"),
            "secret",
        )
        .unwrap();
        // A file symlink into the runtime tree and a directory symlink to it.
        symlink(
            src.join(".agentscope-runtime/agents/j/sessions/s1/head.json"),
            src.join("skills/demo/leak.md"),
        )
        .unwrap();
        symlink(
            src.join(".agentscope-runtime/agents/j"),
            src.join("skills/leak-dir"),
        )
        .unwrap();
        // A symlink inside the tree pointing out to a regular file is still projected.
        symlink(
            src.join("skills/demo/SKILL.md"),
            src.join("skills/demo/alias.md"),
        )
        .unwrap();

        let spec = LayoutSpec::new().entry("project", projection_entry(&src, &["skills"]));
        let payload = WorkspaceProjectionApplier::build(&spec)
            .unwrap()
            .expect("projection");
        assert_eq!(payload.file_count, 2, "SKILL.md + alias.md only");
        let archive = String::from_utf8_lossy(&payload.tar_bytes).into_owned();
        assert!(!archive.contains(".agentscope-runtime"), "{archive}");
        assert!(!archive.contains("head.json"), "{archive}");
        assert!(!archive.contains("secret"), "{archive}");
        assert!(archive.contains("skills/demo/alias.md"), "{archive}");
        let _ = std::fs::remove_dir_all(&src);
    }
}
