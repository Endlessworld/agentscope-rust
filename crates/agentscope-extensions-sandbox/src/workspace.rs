//! Workspace-spec bridging helpers shared by the remote backends.
//!
//! A [`crate::WorkspaceSpec`]-equivalent (harness [`WorkspaceSpec`]) must be projected
//! onto each remote filesystem using shell commands, because the remote APIs only expose
//! exec + file transfer. These pure helpers build the shell command sequences and
//! resolve remote paths; they are unit-testable without any network access.

use std::collections::BTreeMap;

use agentscope_harness::agent::sandbox::{ExecResult, WorkspaceSpec};

/// Resolves a workspace-relative path into an absolute remote path.
///
/// Mirrors `WorkspaceSpec.resolve` but normalizes redundant slashes and rejects
/// empty/absolute relative inputs by returning the root unchanged only for `"."`.
pub fn resolve_remote_path(root: &str, relative: &str) -> String {
    let rel = relative.trim();
    if rel.is_empty() || rel == "." {
        return root.trim_end_matches('/').to_string();
    }
    if rel.starts_with('/') {
        return rel.to_string();
    }
    format!(
        "{}/{}",
        root.trim_end_matches('/'),
        rel.trim_start_matches('/')
    )
}

/// Quotes a path for safe interpolation into a POSIX shell command.
pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%_+=:,./-".contains(c))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Builds the shell command that materializes a workspace spec on the remote host.
///
/// The generated script:
/// 1. `mkdir -p` the workspace root (and any declared directories),
/// 2. writes each file via a heredoc into `cat > path`,
/// 3. `cd`s nowhere — the applier returns the commands so the caller can chain `cd`.
///
/// The result is deterministic for a given spec so it can be asserted in tests.
pub fn build_workspace_setup_script(spec: &WorkspaceSpec) -> String {
    let root = spec.root.to_string_lossy().replace('\\', "/");
    let mut lines: Vec<String> = Vec::new();
    lines.push("set -e".to_string());
    lines.push(format!("mkdir -p {}", shell_quote(&root)));

    for dir in &spec.directories {
        let path = resolve_remote_path(&root, dir);
        lines.push(format!("mkdir -p {}", shell_quote(&path)));
    }

    if let Some(cwd) = &spec.working_directory {
        let path = resolve_remote_path(&root, cwd);
        lines.push(format!("mkdir -p {}", shell_quote(&path)));
    }

    // BTreeMap iteration order is stable -> deterministic script.
    let files: BTreeMap<&String, &String> = spec.files.iter().collect();
    for (rel, content) in files {
        let path = resolve_remote_path(&root, rel);
        if let Some(parent) = parent_dir(&path) {
            lines.push(format!("mkdir -p {}", shell_quote(&parent)));
        }
        let delimiter = format!("AGENTSCOPE_EOF_{}", short_hash(rel));
        lines.push(format!(
            "cat > {} <<'{}'\n{}\n{}",
            shell_quote(&path),
            delimiter,
            content.trim_end_matches('\n'),
            delimiter
        ));
    }

    lines.join("\n")
}

/// Extracts the parent directory of an absolute POSIX path.
pub fn parent_dir(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => None,
        Some(idx) => Some(trimmed[..idx].to_string()),
        None => None,
    }
}

/// A tiny stable hash used to derive unique heredoc delimiters (FNV-1a).
pub fn short_hash(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in value.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Wraps a remote exec result into command output diagnostics on failure.
///
/// Returns `Ok(())` when the command exited 0; otherwise produces an
/// [`crate::SandboxExtensionError`] carrying the combined output.
pub fn ensure_success(
    context: &str,
    result: &ExecResult,
) -> std::result::Result<(), crate::SandboxExtensionError> {
    if result.is_success() && !result.truncated {
        return Ok(());
    }
    // A truncated capture is incomplete even at exit code 0; Java carries the flag on
    // `ExecException` (#4743), Rust keeps it in the message text.
    let truncation = if result.truncated {
        "sandbox output was truncated; "
    } else {
        ""
    };
    Err(crate::SandboxExtensionError::Runtime(
        crate::error::SandboxErrorCode::CommandExecutionError,
        format!(
            "{truncation}{context} failed with exit code {}: {}",
            result.exit_code,
            result.combined_output()
        ),
    ))
}

/// Normalizes a POSIX workspace root the way Java
/// `WorkspaceMountSupport#normalizeVirtualPath` does: trim, unify backslashes, collapse repeated
/// slashes and drop a trailing slash; an empty result is `/`.
pub fn normalize_virtual_path(raw: &str) -> String {
    let unified = raw.trim().replace('\\', "/");
    let mut collapsed = String::with_capacity(unified.len());
    let mut previous_was_slash = false;
    for ch in unified.chars() {
        if ch == '/' {
            if previous_was_slash {
                continue;
            }
            previous_was_slash = true;
        } else {
            previous_was_slash = false;
        }
        collapsed.push(ch);
    }
    if collapsed.chars().count() > 1 && collapsed.ends_with('/') {
        collapsed.pop();
    }
    if collapsed.is_empty() {
        "/".to_string()
    } else {
        collapsed
    }
}

/// Container-local lock file serializing workspace extraction for one root.
///
/// Mirrors Java `KubernetesSandbox#lockPathHash`: the first 8 SHA-256 bytes of the normalized
/// root, hex-encoded. Equivalent spellings such as `/workspace` and `/workspace/` share a lock.
pub fn hydrate_lock_path(root: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(normalize_virtual_path(root).as_bytes());
    let hash: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("/tmp/.agentscope-hydrate-{hash}.lock")
}

/// Builds the shell command extracting `tar_path` into `root`, serialized per container-local
/// lock when `flock` is available (Java `KubernetesSandbox#extractArchive`, #5279).
///
/// Concurrent hydrates on one pod race inside GNU `tar`; the kernel releases the lock when the
/// command exits or is killed on timeout.
pub fn hydrate_extract_command(tar_path: &str, root: &str) -> String {
    let tar_cmd = format!("tar -xf {} -C {}", shell_quote(tar_path), shell_quote(root));
    let lock = hydrate_lock_path(root);
    format!(
        "if command -v flock >/dev/null 2>&1; then {{ flock 9 && {tar_cmd}; }} 9>>{}; else {tar_cmd}; fi",
        shell_quote(&lock)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_relative_paths() {
        assert_eq!(
            resolve_remote_path("/workspace", "src/main.rs"),
            "/workspace/src/main.rs"
        );
        assert_eq!(
            resolve_remote_path("/workspace/", "./file.txt"),
            "/workspace/./file.txt"
        );
        assert_eq!(resolve_remote_path("/workspace", "."), "/workspace");
        assert_eq!(resolve_remote_path("/workspace", "/abs/path"), "/abs/path");
    }

    #[test]
    fn shell_quote_escapes_spaces_and_quotes() {
        assert_eq!(shell_quote("simple"), "simple");
        assert_eq!(shell_quote("with space"), "'with space'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn normalize_virtual_path_collapses_and_strips() {
        assert_eq!(normalize_virtual_path("//mnt//data//"), "/mnt/data");
        assert_eq!(normalize_virtual_path("/mnt/data"), "/mnt/data");
        assert_eq!(normalize_virtual_path("  /mnt/data/  "), "/mnt/data");
        assert_eq!(normalize_virtual_path("/"), "/");
        assert_eq!(normalize_virtual_path(""), "/");
    }

    #[test]
    fn hydrate_extraction_serializes_per_root_with_a_normalized_lock() {
        let command =
            hydrate_extract_command("/workspace/.agentscope-tmp/ws-hydrate-1.tar", "/workspace");
        assert!(
            command.contains("if command -v flock >/dev/null 2>&1; then {"),
            "{command}"
        );
        assert!(command.contains("flock 9 && tar -xf "), "{command}");
        assert!(
            command.contains("9>>/tmp/.agentscope-hydrate-"),
            "{command}"
        );
        assert!(command.contains("; else tar -xf "), "{command}");
        assert!(command.ends_with("; fi"), "{command}");

        let lock = hydrate_lock_path("/workspace");
        assert_eq!(lock, hydrate_lock_path("/workspace/"));
        assert_ne!(lock, hydrate_lock_path("/workspace-alt"));
        let hash = lock
            .trim_start_matches("/tmp/.agentscope-hydrate-")
            .trim_end_matches(".lock");
        assert_eq!(
            hash.len(),
            16,
            "lock hash is the first 8 SHA-256 bytes: {lock}"
        );
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{lock}");
    }

    #[test]
    fn parent_dir_extraction() {
        assert_eq!(
            parent_dir("/workspace/a/b.txt"),
            Some("/workspace/a".to_string())
        );
        assert_eq!(parent_dir("/file.txt"), None);
        assert_eq!(parent_dir("file.txt"), None);
    }

    #[test]
    fn setup_script_is_deterministic_and_complete() {
        let spec = WorkspaceSpec::new("/workspace")
            .with_directory("src")
            .with_file("README.md", "# Title")
            .with_file("src/main.rs", "fn main() {}")
            .with_working_directory("src");
        let script = build_workspace_setup_script(&spec);
        assert!(script.starts_with("set -e"));
        assert!(script.contains("mkdir -p /workspace"));
        assert!(script.contains("mkdir -p /workspace/src"));
        assert!(script.contains("cat > /workspace/README.md"));
        assert!(script.contains("cat > /workspace/src/main.rs"));
        // Deterministic across calls.
        assert_eq!(script, build_workspace_setup_script(&spec));
    }

    #[test]
    fn short_hash_is_stable() {
        assert_eq!(short_hash("abc"), short_hash("abc"));
        assert_ne!(short_hash("abc"), short_hash("abd"));
    }

    fn result(exit_code: i32, stdout: &str, truncated: bool) -> ExecResult {
        ExecResult {
            stdout: stdout.to_string(),
            stderr: String::new(),
            exit_code,
            truncated,
        }
    }

    #[test]
    fn ensure_success_reports_truncated_output_as_failure() {
        let err = ensure_success("ls", &result(0, "partial", true))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sandbox output was truncated"), "{err}");
        assert!(err.contains("ls failed with exit code 0: partial"), "{err}");

        assert!(ensure_success("ls", &result(0, "ok", false)).is_ok());
        let failed = ensure_success("cat", &result(2, "boom", false))
            .unwrap_err()
            .to_string();
        assert!(
            failed.contains("cat failed with exit code 2: boom"),
            "{failed}"
        );
        assert!(!failed.contains("truncated"), "{failed}");
    }
}
