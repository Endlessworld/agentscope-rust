//! Routes file operations to different `Filesystem` stores by path prefix, mirroring
//! `CompositeFilesystem` (unified non-sandbox view blending local + remote stores).
use std::collections::BTreeMap;
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::{Error, Result};
use async_trait::async_trait;
use globset::GlobMatcher;

use super::local::build_glob_matcher;
use super::{FileData, FileInfo, Filesystem, GrepMatch};

/// Routes file operations by path prefix (longest prefix wins), falling back to a default store.
pub struct CompositeFilesystem {
    default_backend: Arc<dyn Filesystem>,
    routes: Vec<(String, Arc<dyn Filesystem>)>,
}

struct Route {
    backend: Arc<dyn Filesystem>,
    backend_path: String,
    prefix: Option<String>,
}

impl Route {
    /// Directory routes (trailing `/`) match their children; exact-file routes are taken
    /// literally when selected (Java `matchesChildren`).
    fn matches_children(&self) -> bool {
        self.prefix
            .as_deref()
            .map_or(true, |prefix| prefix.ends_with('/'))
    }
}

/// One route selected by a scoped lookup: the selected route or a descendant mount.
struct ScopedRoute {
    backend: Arc<dyn Filesystem>,
    backend_path: String,
    prefix: Option<String>,
    matches_children: bool,
    descendant: bool,
}

fn strip_leading_slash(s: &str) -> &str {
    s.trim_start_matches('/')
}

/// Canonical logical form of an agent path.
///
/// Agent paths are workspace-relative, so a leading `/` is a separator of the logical tree and
/// not the host root: `/memory/x`, `./memory/x` and `memory//x/` all name the same entry. The
/// empty string is the workspace root (#3378).
fn normalize_logical_path(path: &str) -> String {
    let unified = path.replace('\\', "/");
    let mut segments: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        if !segment.is_empty() && segment != "." {
            segments.push(segment);
        }
    }
    segments.join("/")
}

/// Whether `path` is spelled as a host path (`C:\x`, `\\server\share`) instead of a
/// workspace path.
///
/// A leading `/` is deliberately *not* treated as host-specific: agent paths are
/// workspace-relative, so `/knowledge/x` is the logical path `knowledge/x` (#2690).
fn is_host_spelled(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive_rooted = bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic();
    drive_rooted || path.starts_with("\\\\")
}

/// Canonical logical path of a route mount (no leading or trailing separator).
fn mount_path(prefix: &str) -> String {
    normalize_logical_path(prefix)
}

fn is_root_scope(path: &str) -> bool {
    normalize_logical_path(path).is_empty()
}

/// Scope directory form of `path`: empty for the root, otherwise `dir/`.
fn scope_directory(path: &str) -> String {
    if is_root_scope(path) {
        return String::new();
    }
    let scope = normalize_logical_path(path);
    if scope.is_empty() {
        String::new()
    } else {
        format!("{scope}/")
    }
}

/// Backend path addressing an exact-file route.
fn exact_backend_path(prefix: &str) -> String {
    format!("/{}", mount_path(prefix))
}

/// Distinctness key for mutation guards: backslashes unified, drive prefix dropped, and no
/// leading/trailing slash, empty or `.` segments (Java `comparableMutationPath`).
fn comparable_mutation_path(path: &str) -> String {
    let unified = path.replace('\\', "/");
    let bytes = unified.as_bytes();
    let stripped = if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'/'
    {
        &unified[3..]
    } else {
        unified.as_str()
    };
    normalize_logical_path(stripped)
}

/// Whether a backend `ls` failure only says the path does not exist (or is not a directory),
/// which scoped listings tolerate so nested mounts can still be exposed.
///
/// This relies on the message prefixes the filesystem backends produce
/// (`Path does not exist:` / `Not a directory:`); keep both in sync when a backend
/// rewords its missing-path error.
fn is_missing_path_error(error: &Error) -> bool {
    matches!(error, Error::Tool(message)
        if message.starts_with("Path does not exist:") || message.starts_with("Not a directory:"))
}

/// The nearest ancestor directory (or exact file) exposed for a descendant mount at `prefix`
/// when listing `directory`.
fn mounted_entry(prefix: &str, directory: &str) -> FileInfo {
    let stripped = strip_leading_slash(prefix);
    let leading = prefix.len() - stripped.len();
    if let Some(relative) = stripped.strip_prefix(directory) {
        if let Some(slash) = relative.find('/') {
            if let Some(display) = prefix.get(..leading + directory.len() + slash + 1) {
                return FileInfo::dir(display.to_string());
            }
        }
    }
    let leading_slashes = &prefix[..leading];
    let mount = mount_path(prefix);
    if prefix.ends_with('/') {
        FileInfo::dir(format!("{leading_slashes}{mount}/"))
    } else {
        FileInfo::file(format!("{leading_slashes}{mount}"), 0)
    }
}

/// Narrows `pattern` to a mount-root-relative prefilter a backend can match (Java
/// `globPatternForMount`): backends may match basenames only, so a narrower pattern is kept
/// only when it cannot exclude a workspace match; the composite verifies the full path.
fn glob_pattern_for_mount(pattern: &str) -> String {
    let relative = strip_leading_slash(pattern);
    let relative = relative.strip_prefix("**/").unwrap_or(relative);
    let has_special = relative
        .chars()
        .any(|c| matches!(c, '[' | '{' | '\\' | '"'));
    let Some(slash) = relative.rfind('/') else {
        if relative.is_empty() || relative.contains("**") || has_special {
            return "**/*".to_string();
        }
        return pattern.to_string();
    };
    let name = &relative[slash + 1..];
    if name.is_empty() || name.contains("**") || has_special {
        return "**/*".to_string();
    }
    name.to_string()
}

fn matches_glob(matcher: Option<&GlobMatcher>, path: &str) -> bool {
    matcher.is_some_and(|matcher| matcher.is_match(path))
}

impl CompositeFilesystem {
    pub fn new(
        default_backend: Arc<dyn Filesystem>,
        routes: Vec<(String, Arc<dyn Filesystem>)>,
    ) -> Self {
        let mut routes = routes;
        routes.sort_by_key(|r| std::cmp::Reverse(r.0.len()));
        Self {
            default_backend,
            routes,
        }
    }

    fn route_for_path(&self, path: &str) -> Route {
        let logical = normalize_logical_path(path);
        if is_host_spelled(path) {
            // A host-spelled path is not a workspace path: it must not be captured by a route
            // whose prefix merely happens to appear in it (#2690).
            tracing::warn!(
                path = %path,
                "filesystem path is spelled as a host path; routing it to the default backend"
            );
            return Route {
                backend: self.default_backend.clone(),
                backend_path: path.to_string(),
                prefix: None,
            };
        }
        for (prefix, backend) in &self.routes {
            let canonical = strip_leading_slash(prefix);
            let prefix_no_slash = canonical.strip_suffix('/').unwrap_or(canonical);
            if logical == prefix_no_slash {
                let backend_path = if canonical.ends_with('/') {
                    "/".to_string()
                } else {
                    format!("/{logical}")
                };
                return Route {
                    backend: backend.clone(),
                    backend_path,
                    prefix: Some(prefix.clone()),
                };
            }
            let normalized = if canonical.ends_with('/') {
                canonical.to_string()
            } else {
                format!("{canonical}/")
            };
            if let Some(suffix) = logical.strip_prefix(&normalized) {
                let backend_path = if suffix.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{suffix}")
                };
                return Route {
                    backend: backend.clone(),
                    backend_path,
                    prefix: Some(prefix.clone()),
                };
            }
        }
        Route {
            backend: self.default_backend.clone(),
            // The default backend always receives a workspace-relative logical path: a bare
            // "/" made an unrestricted local backend enumerate (and `grep`/`glob` walk) the
            // host filesystem root, and "." is how a local backend names its own root
            // (#3253/#770).
            backend_path: if logical.is_empty() {
                ".".to_string()
            } else {
                logical
            },
            prefix: None,
        }
    }

    fn remap(&self, prefix: &str, path: &str) -> String {
        if !prefix.ends_with('/') {
            return prefix.to_string();
        }
        let base = &prefix[..prefix.len() - 1];
        if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }

    /// Routes whose mount lies strictly below the scope directory of `path`.
    fn descendant_routes(&self, path: &str) -> Vec<(String, Arc<dyn Filesystem>)> {
        let directory = scope_directory(path);
        self.routes
            .iter()
            .filter(|(prefix, _)| {
                let mount = mount_path(prefix);
                !mount.is_empty() && mount.starts_with(&directory) && mount != directory
            })
            .map(|(prefix, backend)| (prefix.clone(), Arc::clone(backend)))
            .collect()
    }

    /// Whether a result at `path` belongs to the selected route rather than a shorter route
    /// shadowed by a nested mount.
    fn is_visible_from(&self, path: &str, route_prefix: Option<&str>) -> bool {
        self.route_for_path(path).prefix.as_deref() == route_prefix
    }

    fn is_directory_mount_root(&self, path: &str, route: &Route) -> bool {
        let Some(prefix) = &route.prefix else {
            return false;
        };
        prefix.ends_with('/') && scope_directory(path) == strip_leading_slash(prefix)
    }

    async fn mounted_entry_visible(
        &self,
        ctx: &RuntimeContext,
        prefix: &str,
        backend: &Arc<dyn Filesystem>,
    ) -> bool {
        if prefix.ends_with('/') {
            return true;
        }
        backend
            .exists(ctx, &exact_backend_path(prefix))
            .await
            .unwrap_or(false)
    }

    /// The selected route followed by every descendant mount inside the scope.
    fn scoped_search_routes(&self, path: &str) -> Vec<ScopedRoute> {
        let selected = self.route_for_path(if is_root_scope(path) { "/" } else { path });
        let selected_prefix = selected.prefix.clone();
        let mut routes = vec![ScopedRoute {
            matches_children: selected.matches_children(),
            backend: selected.backend,
            backend_path: selected.backend_path,
            prefix: selected.prefix,
            descendant: false,
        }];
        for (prefix, backend) in self.descendant_routes(path) {
            if selected_prefix.as_deref() == Some(prefix.as_str()) {
                continue;
            }
            let matches_children = prefix.ends_with('/');
            let backend_path = if matches_children {
                "/".to_string()
            } else {
                exact_backend_path(&prefix)
            };
            routes.push(ScopedRoute {
                backend,
                backend_path,
                prefix: Some(prefix),
                matches_children,
                descendant: true,
            });
        }
        routes
    }

    /// Whether mutating `path` on `route` would touch (or be shadowed by) another logical route,
    /// including nested mounts and equivalent spellings.
    fn mutation_touches_another_route(&self, path: &str, route: &Route) -> bool {
        let workspace_path = comparable_mutation_path(path);
        let target = if let Some(prefix) = &route.prefix {
            if route.matches_children() {
                let mount = comparable_mutation_path(prefix);
                let relative = comparable_mutation_path(&route.backend_path);
                if relative.is_empty() {
                    mount
                } else if mount.is_empty() {
                    relative
                } else {
                    format!("{mount}/{relative}")
                }
            } else {
                workspace_path
            }
        } else {
            workspace_path
        };
        self.path_touches_another_route(&target, route.prefix.as_deref())
    }

    fn path_touches_another_route(&self, target: &str, route_prefix: Option<&str>) -> bool {
        if self.route_for_path(target).prefix.as_deref() != route_prefix {
            return true;
        }
        let directory = if target.is_empty() {
            String::new()
        } else {
            format!("{target}/")
        };
        self.routes.iter().any(|(prefix, _)| {
            if Some(prefix.as_str()) == route_prefix {
                return false;
            }
            let mount = comparable_mutation_path(prefix);
            mount.starts_with(&directory) || mount == target
        })
    }

    async fn scoped_ls(&self, ctx: &RuntimeContext, path: &str) -> Result<Vec<FileInfo>> {
        let root = is_root_scope(path);
        let route = self.route_for_path(if root { "/" } else { path });
        let mut entries: BTreeMap<String, FileInfo> = BTreeMap::new();
        let mut missing: Option<Error> = None;
        match route.backend.ls(ctx, &route.backend_path).await {
            Ok(files) => {
                for mut file in files {
                    if let Some(prefix) = &route.prefix {
                        file.path = self.remap(prefix, &file.path);
                    }
                    if self.is_visible_from(&file.path, route.prefix.as_deref()) {
                        entries.insert(strip_leading_slash(&file.path).to_string(), file);
                    }
                }
            }
            Err(error) => {
                // Root listing has always degraded a missing default root to empty.
                if !root {
                    if is_missing_path_error(&error) {
                        missing = Some(error);
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        let directory = scope_directory(path);
        for (prefix, backend) in self.descendant_routes(path) {
            if !self.mounted_entry_visible(ctx, &prefix, &backend).await {
                continue;
            }
            let entry = mounted_entry(&prefix, &directory);
            entries.insert(strip_leading_slash(&entry.path).to_string(), entry);
        }
        if entries.is_empty() {
            if let Some(error) = missing {
                if !self.is_directory_mount_root(path, &route) {
                    return Err(error);
                }
            }
        }
        Ok(entries.into_values().collect())
    }

    async fn scoped_grep(
        &self,
        ctx: &RuntimeContext,
        pattern: &str,
        path: Option<&str>,
        glob: Option<&str>,
    ) -> Result<Vec<GrepMatch>> {
        let effective = path.unwrap_or("/");
        let selected_prefix = self
            .route_for_path(if is_root_scope(effective) {
                "/"
            } else {
                effective
            })
            .prefix;
        let mut matches = Vec::new();
        for route in self.scoped_search_routes(effective) {
            let exact_descendant =
                route.descendant && route.prefix.is_some() && !route.matches_children;
            if exact_descendant
                && route.prefix != selected_prefix
                && !route
                    .backend
                    .exists(ctx, &route.backend_path)
                    .await
                    .unwrap_or(false)
            {
                continue;
            }
            let found = match route
                .backend
                .grep(ctx, pattern, Some(&route.backend_path), glob)
                .await
            {
                Ok(found) => found,
                // A mount whose directory does not exist yet must not fail the whole search.
                Err(error) if route.descendant && is_missing_path_error(&error) => continue,
                Err(error) => return Err(error),
            };
            for m in found {
                if exact_descendant
                    && route.prefix != selected_prefix
                    && strip_leading_slash(&m.path) != strip_leading_slash(&route.backend_path)
                {
                    continue;
                }
                let remapped = match &route.prefix {
                    Some(prefix) => GrepMatch {
                        path: self.remap(prefix, &m.path),
                        line: m.line,
                        text: m.text,
                    },
                    None => m,
                };
                if self.is_visible_from(&remapped.path, route.prefix.as_deref()) {
                    matches.push(remapped);
                }
            }
        }
        matches.sort_by(|a, b| strip_leading_slash(&a.path).cmp(strip_leading_slash(&b.path)));
        Ok(matches)
    }

    async fn scoped_glob(
        &self,
        ctx: &RuntimeContext,
        pattern: &str,
        path: &str,
    ) -> Result<Vec<FileInfo>> {
        let effective_pattern = strip_leading_slash(pattern);
        let full_pattern = if effective_pattern.starts_with("**") {
            effective_pattern.to_string()
        } else {
            format!("**/{effective_pattern}")
        };
        let direct_pattern = if let Some(rest) = effective_pattern.strip_prefix("**/") {
            rest.to_string()
        } else if effective_pattern == "**" {
            "*".to_string()
        } else {
            effective_pattern.to_string()
        };
        let full_matcher = build_glob_matcher(&full_pattern);
        let direct_matcher = build_glob_matcher(&direct_pattern);
        let directory = scope_directory(path);
        let mut matches = Vec::new();
        for route in self.scoped_search_routes(path) {
            if route.descendant {
                let Some(prefix) = &route.prefix else {
                    continue;
                };
                let mount = mount_path(prefix);
                let relative_route = mount.strip_prefix(&directory).unwrap_or(mount.as_str());
                if !route.matches_children {
                    let matched = matches_glob(full_matcher.as_ref(), relative_route)
                        || matches_glob(direct_matcher.as_ref(), relative_route);
                    if matched
                        && route
                            .backend
                            .exists(ctx, &route.backend_path)
                            .await
                            .unwrap_or(false)
                    {
                        matches.push(FileInfo::file(prefix.clone(), 0));
                    }
                    continue;
                }
            }
            let route_pattern = if route.descendant {
                glob_pattern_for_mount(pattern)
            } else {
                pattern.to_string()
            };
            let found = match route
                .backend
                .glob(ctx, &route_pattern, &route.backend_path)
                .await
            {
                Ok(found) => found,
                // A mount whose directory does not exist yet must not fail the whole search.
                Err(error) if route.descendant && is_missing_path_error(&error) => continue,
                Err(error) => return Err(error),
            };
            for mut file in found {
                if let Some(prefix) = &route.prefix {
                    file.path = self.remap(prefix, &file.path);
                }
                if !self.is_visible_from(&file.path, route.prefix.as_deref()) {
                    continue;
                }
                if route.descendant {
                    let canonical = strip_leading_slash(&file.path);
                    let Some(tail) = canonical.strip_prefix(&directory) else {
                        continue;
                    };
                    if !(matches_glob(full_matcher.as_ref(), tail)
                        || matches_glob(direct_matcher.as_ref(), tail))
                    {
                        continue;
                    }
                }
                matches.push(file);
            }
        }
        matches.sort_by(|a, b| strip_leading_slash(&a.path).cmp(strip_leading_slash(&b.path)));
        Ok(matches)
    }
}

#[async_trait]
impl Filesystem for CompositeFilesystem {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn kind(&self) -> super::FilesystemKind {
        super::FilesystemKind::Composite
    }

    async fn ls(&self, ctx: &RuntimeContext, path: &str) -> Result<Vec<FileInfo>> {
        self.scoped_ls(ctx, path).await
    }

    async fn read(
        &self,
        ctx: &RuntimeContext,
        path: &str,
        offset: usize,
        limit: usize,
    ) -> Result<FileData> {
        let route = self.route_for_path(path);
        route
            .backend
            .read(ctx, &route.backend_path, offset, limit)
            .await
    }

    async fn write(&self, ctx: &RuntimeContext, path: &str, content: &str) -> Result<()> {
        let route = self.route_for_path(path);
        route.backend.write(ctx, &route.backend_path, content).await
    }

    async fn write_bytes(&self, ctx: &RuntimeContext, path: &str, content: &[u8]) -> Result<()> {
        let route = self.route_for_path(path);
        route
            .backend
            .write_bytes(ctx, &route.backend_path, content)
            .await
    }

    async fn edit(
        &self,
        ctx: &RuntimeContext,
        path: &str,
        old: &str,
        new: &str,
        replace_all: bool,
    ) -> Result<usize> {
        let route = self.route_for_path(path);
        route
            .backend
            .edit(ctx, &route.backend_path, old, new, replace_all)
            .await
    }

    async fn grep(
        &self,
        ctx: &RuntimeContext,
        pattern: &str,
        path: Option<&str>,
        glob: Option<&str>,
    ) -> Result<Vec<GrepMatch>> {
        self.scoped_grep(ctx, pattern, path, glob).await
    }

    async fn glob(&self, ctx: &RuntimeContext, pattern: &str, path: &str) -> Result<Vec<FileInfo>> {
        self.scoped_glob(ctx, pattern, path).await
    }

    async fn delete(&self, ctx: &RuntimeContext, path: &str) -> Result<()> {
        let route = self.route_for_path(path);
        if self.mutation_touches_another_route(path, &route) {
            return Err(Error::Tool(format!(
                "Cannot delete across routes: '{path}'"
            )));
        }
        route.backend.delete(ctx, &route.backend_path).await
    }

    async fn move_path(&self, ctx: &RuntimeContext, from: &str, to: &str) -> Result<()> {
        let src = self.route_for_path(from);
        let dst = self.route_for_path(to);
        if self.mutation_touches_another_route(from, &src)
            || self.mutation_touches_another_route(to, &dst)
        {
            return Err(Error::Tool(format!(
                "Cannot move across routes: '{from}' to '{to}'"
            )));
        }
        if src.prefix != dst.prefix {
            return Err(Error::Tool(format!(
                "Cannot move across routes: '{from}' to '{to}'"
            )));
        }
        // A move of a missing path is an error, not a silent no-op: the backend reported the
        // missing source even when both sides named the same path.
        if !src
            .backend
            .exists(ctx, &src.backend_path)
            .await
            .unwrap_or(false)
        {
            return Err(Error::Tool(format!("Source not found: {from}")));
        }
        // A move onto the same logical path is a no-op, including across equivalent spellings.
        if comparable_mutation_path(from) == comparable_mutation_path(to) {
            return Ok(());
        }
        src.backend
            .move_path(ctx, &src.backend_path, &dst.backend_path)
            .await
    }

    async fn exists(&self, ctx: &RuntimeContext, path: &str) -> Result<bool> {
        let route = self.route_for_path(path);
        route.backend.exists(ctx, &route.backend_path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::LocalFilesystem;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fs_composite_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Workspace (default backend) + `memory/` route (its own directory), both sandboxed.
    fn composite(tag: &str) -> (CompositeFilesystem, std::path::PathBuf, std::path::PathBuf) {
        let root = temp_dir(tag);
        let workspace = root.join("workspace");
        let shared = root.join("shared");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        let fs = CompositeFilesystem::new(
            Arc::new(LocalFilesystem::sandboxed(&workspace)),
            vec![(
                "memory/".to_string(),
                Arc::new(LocalFilesystem::sandboxed(&shared)),
            )],
        );
        (fs, workspace, shared)
    }

    #[tokio::test]
    async fn relative_spellings_route_to_the_same_backend() {
        let (fs, _workspace, shared) = composite("spellings");
        let ctx = RuntimeContext::default();
        fs.write(&ctx, "./memory/notes.md", "note").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(shared.join("notes.md")).unwrap(),
            "note",
            "a ./ spelling must reach the routed backend, not the default one"
        );
        for path in [
            "memory/notes.md",
            "/memory/notes.md",
            "memory//notes.md",
            "/./memory/notes.md",
        ] {
            assert_eq!(
                fs.read(&ctx, path, 0, 0).await.unwrap().content,
                "note",
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn listing_the_root_stays_inside_the_workspace() {
        let root = temp_dir("root_ls");
        let workspace = root.join("workspace");
        let shared = root.join("shared");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(workspace.join("a.txt"), "a").unwrap();
        let fs = CompositeFilesystem::new(
            // An unrestricted default backend used to turn `ls("/")` into a listing of the
            // host filesystem root (#3253/#770).
            Arc::new(LocalFilesystem::new(&workspace)),
            vec![(
                "memory/".to_string(),
                Arc::new(LocalFilesystem::sandboxed(&shared)),
            )],
        );
        let ctx = RuntimeContext::default();
        for path in ["/", ".", "", "./"] {
            let mut paths: Vec<String> = fs
                .ls(&ctx, path)
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.path)
                .collect();
            paths.sort();
            assert_eq!(
                paths,
                vec!["/a.txt".to_string(), "memory/".to_string()],
                "{path}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_host_spelled_path_is_not_captured_by_a_route() {
        let (fs, _workspace, _shared) = composite("host_path");
        let ctx = RuntimeContext::default();
        fs.write(&ctx, "memory/notes.md", "note").await.unwrap();
        // A drive/UNC-spelled path stays on the default backend: the routed prefix inside it
        // must not redirect it to the shared store (#2690).
        let error = fs
            .read(&ctx, "C:/memory/notes.md", 0, 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("C:/memory/notes.md"), "got: {error}");
    }

    /// A move between logical routes is rejected before either backend changes: no partial
    /// copy or delete is performed (Java bd308edb1).
    #[tokio::test]
    async fn a_cross_route_move_is_rejected_before_mutation() {
        let (fs, workspace, shared) = composite("move");
        let ctx = RuntimeContext::default();
        fs.write(&ctx, "note.md", "body").await.unwrap();
        fs.write(&ctx, "memory/notes.md", "shared").await.unwrap();

        let error = fs
            .move_path(&ctx, "note.md", "memory/note.md")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Cannot move across routes: 'note.md' to 'memory/note.md'"),
            "got: {error}"
        );
        assert_eq!(
            fs.read(&ctx, "note.md", 0, 0).await.unwrap().content,
            "body"
        );
        assert!(!fs.exists(&ctx, "memory/note.md").await.unwrap());
        assert_eq!(
            std::fs::read_to_string(shared.join("notes.md")).unwrap(),
            "shared"
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.md")).unwrap(),
            "body"
        );

        let error = fs
            .move_path(&ctx, "memory/notes.md", "uploads/notes.md")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Cannot move across routes"), "got: {error}");
        assert_eq!(
            fs.read(&ctx, "memory/notes.md", 0, 0)
                .await
                .unwrap()
                .content,
            "shared"
        );
        assert!(!fs.exists(&ctx, "uploads/notes.md").await.unwrap());

        // A same-route move stays on its backend.
        fs.move_path(&ctx, "memory/notes.md", "memory/moved.md")
            .await
            .unwrap();
        assert_eq!(
            fs.read(&ctx, "memory/moved.md", 0, 0)
                .await
                .unwrap()
                .content,
            "shared"
        );
        assert!(!fs.exists(&ctx, "memory/notes.md").await.unwrap());

        // A move onto the same path is a no-op success, including equivalent spellings.
        fs.move_path(&ctx, "memory/moved.md", "./memory//moved.md")
            .await
            .unwrap();
        assert_eq!(
            fs.read(&ctx, "memory/moved.md", 0, 0)
                .await
                .unwrap()
                .content,
            "shared"
        );
    }

    /// Nested mounts show up as their nearest ancestor directory in parent listings, and
    /// scoped grep/glob merge the selected route with its descendant mounts sorted.
    #[tokio::test]
    async fn nested_mounts_are_listed_and_scoped_searches_merge_routes() {
        let root = temp_dir("nested");
        let workspace = root.join("workspace");
        let memory = root.join("memory_backend");
        let archive = root.join("archive_backend");
        std::fs::create_dir_all(&workspace).unwrap();
        let fs = CompositeFilesystem::new(
            Arc::new(LocalFilesystem::sandboxed(&workspace)),
            vec![
                (
                    "memory/".to_string(),
                    Arc::new(LocalFilesystem::sandboxed(&memory)),
                ),
                (
                    "memory/archive/".to_string(),
                    Arc::new(LocalFilesystem::sandboxed(&archive)),
                ),
            ],
        );
        let ctx = RuntimeContext::default();
        fs.write(&ctx, "memory/b.md", "needle shared")
            .await
            .unwrap();
        fs.write(&ctx, "memory/archive/a.md", "needle nested")
            .await
            .unwrap();
        fs.write(&ctx, "memory/archive/c.txt", "other")
            .await
            .unwrap();

        // The nested mount shows up as its nearest ancestor directory without enumerating
        // the mounted backend's contents.
        let listed: Vec<String> = fs
            .ls(&ctx, "memory")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(
            listed,
            vec!["memory/archive/".to_string(), "memory/b.md".to_string()]
        );

        // Root listing exposes only the immediate ancestor of the nested mount.
        let root_listed: Vec<String> = fs
            .ls(&ctx, "/")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(root_listed, vec!["memory/".to_string()]);

        // Scoped grep/glob merge the selected route and its descendant mounts, sorted.
        let mut grep_paths: Vec<String> = fs
            .grep(&ctx, "needle", Some("memory"), None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.path)
            .collect();
        grep_paths.sort();
        assert_eq!(
            grep_paths,
            vec!["memory/archive/a.md".to_string(), "memory/b.md".to_string()]
        );
        let mut glob_paths: Vec<String> = fs
            .glob(&ctx, "**/*.md", "memory")
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        glob_paths.sort();
        assert_eq!(
            glob_paths,
            vec!["memory/archive/a.md".to_string(), "memory/b.md".to_string()]
        );

        // Deleting the parent of a nested mount is rejected before changing anything.
        let error = fs.delete(&ctx, "memory").await.unwrap_err().to_string();
        assert!(
            error.contains("Cannot delete across routes: 'memory'"),
            "got: {error}"
        );
        assert_eq!(
            fs.read(&ctx, "memory/b.md", 0, 0).await.unwrap().content,
            "needle shared"
        );
        assert_eq!(
            fs.read(&ctx, "memory/archive/a.md", 0, 0)
                .await
                .unwrap()
                .content,
            "needle nested"
        );

        // Moving out of a nested mount crosses into the parent route: rejected.
        let error = fs
            .move_path(&ctx, "memory/archive/a.md", "memory/a.md")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Cannot move across routes: 'memory/archive/a.md' to 'memory/a.md'"),
            "got: {error}"
        );
        assert_eq!(
            fs.read(&ctx, "memory/archive/a.md", 0, 0)
                .await
                .unwrap()
                .content,
            "needle nested"
        );
        assert!(!fs.exists(&ctx, "memory/a.md").await.unwrap());

        // The mount's own root can still be deleted.
        fs.delete(&ctx, "memory/archive/").await.unwrap();
        assert!(!fs.exists(&ctx, "memory/archive/a.md").await.unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A parent directory missing from the default backend still exposes its nested mount's
    /// nearest ancestor, and equivalent spellings cannot delete or move across the mount.
    #[tokio::test]
    async fn a_missing_parent_still_exposes_the_nested_mount_ancestor() {
        let root = temp_dir("missing_parent");
        let workspace = root.join("workspace");
        let mounted = root.join("mounted");
        std::fs::create_dir_all(&workspace).unwrap();
        let fs = CompositeFilesystem::new(
            Arc::new(LocalFilesystem::sandboxed(&workspace)),
            vec![(
                "docs/nested/".to_string(),
                Arc::new(LocalFilesystem::sandboxed(&mounted)),
            )],
        );
        let ctx = RuntimeContext::default();

        let listed: Vec<String> = fs
            .ls(&ctx, "docs")
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(listed, vec!["docs/nested/".to_string()]);

        fs.write(&ctx, "docs/nested/keep.md", "keep").await.unwrap();

        // Equivalent spellings of the mount's ancestor are rejected before mutation.
        let error = fs.delete(&ctx, "docs//").await.unwrap_err().to_string();
        assert!(
            error.contains("Cannot delete across routes: 'docs//'"),
            "got: {error}"
        );
        let error = fs
            .move_path(&ctx, "docs/./", "docs/archive")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Cannot move across routes: 'docs/./' to 'docs/archive'"),
            "got: {error}"
        );
        assert_eq!(
            fs.read(&ctx, "docs/nested/keep.md", 0, 0)
                .await
                .unwrap()
                .content,
            "keep"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn moving_a_missing_source_is_reported_as_not_found() {
        let (fs, _workspace, _shared) = composite("move_missing");
        let ctx = RuntimeContext::default();
        for (from, to) in [("missing.md", "dst.md"), ("missing.md", "./missing.md")] {
            let error = fs.move_path(&ctx, from, to).await.unwrap_err().to_string();
            assert!(
                error.contains("Source not found: missing.md"),
                "{from} -> {to}: got {error}"
            );
        }
        assert!(!fs.exists(&ctx, "dst.md").await.unwrap());
    }

    /// A scope whose default directory does not exist yet still searches its descendant mounts.
    #[tokio::test]
    async fn descendant_mount_searches_tolerate_a_missing_parent_directory() {
        let root = temp_dir("missing_parent_search");
        let workspace = root.join("workspace");
        let mounted = root.join("mounted");
        std::fs::create_dir_all(&workspace).unwrap();
        let fs = CompositeFilesystem::new(
            Arc::new(LocalFilesystem::sandboxed(&workspace)),
            vec![(
                "docs/nested/".to_string(),
                Arc::new(LocalFilesystem::sandboxed(&mounted)),
            )],
        );
        let ctx = RuntimeContext::default();
        fs.write(&ctx, "docs/nested/keep.md", "needle")
            .await
            .unwrap();

        let grep_paths: Vec<String> = fs
            .grep(&ctx, "needle", Some("docs"), None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.path)
            .collect();
        assert_eq!(grep_paths, vec!["docs/nested/keep.md".to_string()]);

        let glob_paths: Vec<String> = fs
            .glob(&ctx, "**/*.md", "docs")
            .await
            .unwrap()
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(glob_paths, vec!["docs/nested/keep.md".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn dot_root_spellings_scope_searches_over_every_route() {
        let (fs, _workspace, _shared) = composite("dot_root_search");
        let ctx = RuntimeContext::default();
        fs.write(&ctx, "workspace.md", "needle workspace")
            .await
            .unwrap();
        fs.write(&ctx, "memory/shared.md", "needle shared")
            .await
            .unwrap();
        for scope in ["/", ".", "./", ""] {
            let mut grep_paths: Vec<String> = fs
                .grep(&ctx, "needle", Some(scope), None)
                .await
                .unwrap()
                .into_iter()
                .map(|m| m.path.trim_start_matches('/').to_string())
                .collect();
            grep_paths.sort();
            assert_eq!(
                grep_paths,
                vec!["memory/shared.md".to_string(), "workspace.md".to_string()],
                "grep scope {scope:?}"
            );
            let mut glob_paths: Vec<String> = fs
                .glob(&ctx, "**/*.md", scope)
                .await
                .unwrap()
                .into_iter()
                .map(|file| file.path.trim_start_matches('/').to_string())
                .collect();
            glob_paths.sort();
            assert_eq!(
                glob_paths,
                vec!["memory/shared.md".to_string(), "workspace.md".to_string()],
                "glob scope {scope:?}"
            );
        }
    }
}
