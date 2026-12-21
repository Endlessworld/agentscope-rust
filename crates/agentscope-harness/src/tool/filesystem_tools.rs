//! Agent-callable filesystem tools backed by a `Filesystem`, mirroring `FilesystemTool`.
//! Registers `read_file`, `write_file`, `edit_file`, `grep_files`, `glob_files`, `list_files`.
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result;
use agentscope_core::message::JsonMap;
use agentscope_core::message::ToolResultBlock;
use agentscope_core::tool::{Tool, ToolExecutionContext, Toolkit};
use async_trait::async_trait;

use super::file_outline;
use super::omitted_arg_guard::reject_omitted_arg_placeholder;
use super::output_compact::CompactConfig;
use crate::agent::memory::compaction::TruncateArgsConfig;
use crate::filesystem::{FileInfo, Filesystem};

/// Metadata key carrying ACP file diffs (`[{path, old_text, new_text}]`) produced by
/// a write/edit tool, so the ACP event mapper can emit `ToolCallContent::Diff` for
/// clients that render inline diffs.
pub const METADATA_ACP_DIFFS: &str = "acp_diffs";

/// Largest combined `old_text` + `new_text` a diff entry carries.
///
/// Past it the entry reports the shape of the change (byte counts + `truncated`) instead of the
/// content: the payload is held from the tool call until a transport renders it, so one edit of a
/// large file would otherwise pin several copies of the whole file in memory.
const MAX_DIFF_TEXT_BYTES: usize = 256 * 1024;

/// Builds one ACP diff entry as JSON (`path`, optional `old_text`, `new_text`).
fn diff_entry(path: &str, old_text: Option<String>, new_text: String) -> serde_json::Value {
    let mut entry = serde_json::Map::new();
    entry.insert(
        "path".to_string(),
        serde_json::Value::String(path.to_string()),
    );
    let old_bytes = old_text.as_ref().map_or(0, |old| old.len());
    let new_bytes = new_text.len();
    if old_bytes.saturating_add(new_bytes) > MAX_DIFF_TEXT_BYTES {
        entry.insert("old_bytes".to_string(), serde_json::json!(old_bytes));
        entry.insert("new_bytes".to_string(), serde_json::json!(new_bytes));
        entry.insert("truncated".to_string(), serde_json::json!(true));
        return serde_json::Value::Object(entry);
    }
    if let Some(old) = old_text {
        entry.insert("old_text".to_string(), serde_json::Value::String(old));
    }
    entry.insert("new_text".to_string(), serde_json::Value::String(new_text));
    serde_json::Value::Object(entry)
}

/// Attaches ACP diff entries to a tool result's metadata (no-op when empty).
fn with_diffs(mut result: ToolResultBlock, diffs: Vec<serde_json::Value>) -> ToolResultBlock {
    if !diffs.is_empty() {
        result.metadata.insert(
            METADATA_ACP_DIFFS.to_string(),
            serde_json::Value::Array(diffs),
        );
    }
    result
}

/// Rebuilds the caller's storage identity from the tool call's runtime map.
///
/// `ToolExecutionContext` hands a tool only the flat runtime map (session / user / agent ids).
/// Building a fresh `RuntimeContext` instead resolved every path against the *anonymous*
/// namespace, so a file the caller wrote through this tool landed in
/// `agents/<agent>/users/<anonymous>/…` while the reply still showed the logical path — the
/// session that asked could never read it back.
fn runtime_from_ctx(ctx: &ToolExecutionContext) -> RuntimeContext {
    let mut rt = RuntimeContext::default();
    if let Some(session_id) = ctx.runtime.get("sessionId").and_then(|v| v.as_str()) {
        if !session_id.trim().is_empty() {
            rt = rt.with_session_id(session_id);
        }
    }
    if let Some(user_id) = ctx.runtime.get("userId").and_then(|v| v.as_str()) {
        if !user_id.trim().is_empty() {
            rt = rt.with_user_id(user_id);
        }
    }
    if let Some(agent_id) = ctx.runtime.get("agentId").and_then(|v| v.as_str()) {
        if !agent_id.trim().is_empty() {
            rt = rt.with_agent_id(agent_id);
        }
    }
    rt
}

/// Deserializes a field that may arrive either as a single value or as a list.
///
/// Models routinely send `filePath` as a bare string even though the schema
/// advertises an array; rejecting that only produced an unactionable serde error.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

fn de_path_list<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    Ok(match OneOrMany::<String>::deserialize(deserializer)? {
        OneOrMany::One(path) => vec![path],
        OneOrMany::Many(paths) => paths,
    })
}

/// Deserializes a line-count argument, clamping negatives to 0 instead of failing
/// the whole call (a negative offset means "from the start", a negative limit
/// means "to the end").
fn de_line_count<'de, D>(deserializer: D) -> std::result::Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    let value = Option::<i64>::deserialize(deserializer)?.unwrap_or(0);
    Ok(value.max(0) as usize)
}

/// Deserializes an optional line-count argument, clamping negatives to 0.
fn de_opt_line_count<'de, D>(deserializer: D) -> std::result::Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    Ok(Option::<i64>::deserialize(deserializer)?.map(|value| value.max(0) as usize))
}

/// Output shape requested from `read_file`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadMode {
    Outline,
    Content,
}

/// Read-file parameters, mirroring `ReadFileTool.FilesReader`.
/// `file_paths` supports batching multiple absolute paths.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadFileParams {
    /// Absolute path(s) to read; a single path or a batch is accepted.
    #[serde(rename = "filePath", deserialize_with = "de_path_list")]
    pub file_paths: Vec<String>,
    /// 0-indexed starting line offset (default: file start). Negative clamps to 0.
    #[serde(default, deserialize_with = "de_line_count")]
    pub offset: usize,
    /// Max lines to read per file when returning content (None = omitted; 0 = no
    /// limit; default 100). Negative clamps to 0.
    #[serde(default, deserialize_with = "de_opt_line_count")]
    pub limit: Option<usize>,
    /// Explicit output shape. Defaults to `Content` when `limit` is supplied,
    /// otherwise `Outline`.
    #[serde(default)]
    pub mode: Option<ReadMode>,
}

fn default_read_limit() -> usize {
    100
}

/// Prefixes every content line with its 1-based line number (`L{line}: `).
///
/// `offset` is the 0-indexed line the page starts at, so the first returned line is
/// numbered `offset + 1`; an empty page stays empty instead of growing a phantom line.
fn numbered_content(content: &str, offset: usize) -> String {
    if content.is_empty() {
        return String::new();
    }
    content
        .split('\n')
        .enumerate()
        .map(|(index, line)| format!("L{}: {line}", offset + index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A single write operation.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct WriteOperation {
    /// Target file path.
    pub path: String,
    /// File content to write.
    pub content: String,
}

/// Write-file parameters; `operations` supports batching multiple writes.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct WriteFileParams {
    /// Batch of write operations.
    pub operations: Vec<WriteOperation>,
}

/// A single edit operation.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct EditOperation {
    /// File to edit.
    pub path: String,
    /// Text to find.
    pub old_string: String,
    /// Replacement text.
    pub new_string: String,
    /// Replace all occurrences (default: false).
    #[serde(default)]
    pub replace_all: bool,
}

/// A single edit inside one entry of the `files` map.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct FileEdit {
    /// Text to find.
    pub old_string: String,
    /// Replacement text.
    pub new_string: String,
    /// Replace all occurrences (default: false).
    #[serde(default)]
    pub replace_all: Option<bool>,
}

/// Edit-file parameters. Three shapes are accepted and normalised by
/// [`EditFileParams::into_operations`]:
///
/// - file-grouped (advertised, preferred): `{"files": {path: [{old_string, new_string, replace_all?}, ...]}}`
/// - legacy batched: `{"operations": [{path, old_string, new_string, replace_all?}, ...]}`
/// - legacy flat single operation: `{path, old_string, new_string, replace_all?}`
///
/// The legacy shapes are kept in the deserializer only (not advertised by the schema
/// or description) so recorded tool calls and existing callers keep working.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct EditFileParams {
    /// File-grouped form (advertised, preferred): path → ordered edits.
    #[serde(default)]
    pub files: Option<std::collections::BTreeMap<String, Vec<FileEdit>>>,
    /// Legacy batch of edit operations.
    #[serde(default)]
    pub operations: Vec<EditOperation>,
    /// Legacy flat single-operation form: target file path.
    #[serde(default)]
    pub path: Option<String>,
    /// Legacy flat single-operation form: text to find.
    #[serde(default)]
    pub old_string: Option<String>,
    /// Legacy flat single-operation form: replacement text.
    #[serde(default)]
    pub new_string: Option<String>,
    /// Legacy flat single-operation form: replace all occurrences.
    #[serde(default)]
    pub replace_all: bool,
}

impl EditFileParams {
    /// Normalises the accepted shapes into a list of operations.
    ///
    /// `files` wins when present and non-empty; otherwise the legacy batch and flat
    /// forms are honoured. An empty result means no usable operation was supplied;
    /// the caller reports that explicitly instead of silently doing nothing.
    pub fn into_operations(self) -> Vec<EditOperation> {
        if let Some(files) = self.files.filter(|files| !files.is_empty()) {
            let mut operations = Vec::new();
            for (path, edits) in files {
                for edit in edits {
                    operations.push(EditOperation {
                        path: path.clone(),
                        old_string: edit.old_string,
                        new_string: edit.new_string,
                        replace_all: edit.replace_all.unwrap_or(false),
                    });
                }
            }
            return operations;
        }
        if !self.operations.is_empty() {
            return self.operations;
        }
        match (self.path, self.old_string, self.new_string) {
            (Some(path), Some(old_string), Some(new_string)) => vec![EditOperation {
                path,
                old_string,
                new_string,
                replace_all: self.replace_all,
            }],
            _ => Vec::new(),
        }
    }
}

/// A single filesystem tool; constructed via the factory methods below.
#[derive(Clone)]
pub struct FilesystemTool {
    fs: Arc<dyn Filesystem>,
    name: String,
    description: String,
    read_only: bool,
    schema: serde_json::Value,
    /// Compaction of `grep_files` output; unused by the other tools.
    compact: CompactConfig,
    /// Active argument truncation config used to reject echoed history-omission placeholders.
    truncate_args: Option<TruncateArgsConfig>,
}
impl FilesystemTool {
    /// Attaches the active argument-truncation config used by the write/edit placeholder guard.
    pub fn with_truncate_args(mut self, config: Option<TruncateArgsConfig>) -> Self {
        self.truncate_args = config;
        self
    }

    pub fn read_file(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            fs,
            name: "read_file".into(),
            description: "Read file content with line numbers (each line prefixed `L{line}: `), or its structural outline (markdown headings / source declarations, each with a 1-based line number, or a `Lstart-end` range for multi-line declarations whose closing line is known). Accepts a batch of absolute paths. `mode` picks \"outline\" or \"content\"; when omitted it defaults to \"outline\" if `limit` is not given, otherwise \"content\" (max `limit` lines, default 100; 0 = no limit, starting at `offset`). File types without a structural outline fall back to content. A directory path returns a listing of its subdirectories (with recursive file counts) and files (with line, character and byte counts) instead of content.".into(),
            read_only: true,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "filePath": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "要读取的文件或目录的绝对路径列表，支持批量传入多个路径"
                    },
                    "offset": {"type": "integer", "description": "起始行偏移行（从0开始计数），默认从文件开头读取", "default": 0},
                    "limit": {"type": "integer", "description": "读取内容时的最大行数（默认 100，0 = 不限）；传入 limit 时默认返回内容而非结构"},
                    "mode": {"type": "string", "enum": ["outline", "content"], "description": "输出形态：outline = 文件结构（md 标题 / 代码声明，带行号；多行声明为 `Lstart-end` 起止区间，单行为 `Lline`）；content = 内容行（每行以 `L{行号}: ` 开头，行号从 offset 对应行起算）。省略时：未传 limit 默认 outline，传了 limit 默认 content"}
                },
                "required": ["filePath"]
            }),
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    pub fn write_file(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            fs,
            name: "write_file".into(),
            description: "Write content to one or more files, creating parent directories if needed. Accepts a batch of write operations. This tool cannot overwrite existing files".into(),
            read_only: false,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "operations": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string", "description": "Target file path"},
                                "content": {"type": "string", "description": "File content to write"}
                            },
                            "required": ["path", "content"]
                        },
                        "description": "要写入的文件操作列表，支持批量写入多个文件"
                    }
                },
                "required": ["operations"]
            }),
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    pub fn edit_file(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            fs,
            name: "edit_file".into(),
            description: r#"Apply exact string replacements to one or more files in a single call.
                             The `files` argument maps each target file path to the ordered list of edits for that file. Put every file that needs changing into `files`; prefer one batched call over one call per file.
                             Example (two files, three edits): {"files":{"/a.rs":[{"old_string":"foo","new_string":"bar"},{"old_string":"baz","new_string":"qux"}],"/b.rs":[{"old_string":"x","new_string":"y"}]}}
                             Parameters:
                             - files (required): map from file path to its ordered list of edits.
                               - old_string (required): the exact text to replace (must not be empty).
                               - new_string (required): the replacement text.
                               - replace_all (optional, default false): when true, replace all occurrences; otherwise old_string must be unique in the file or no replacement is performed.
                             Usage requirements:
                             - All replacements are exact string matches (including newlines and indentation); edits are applied in order.
                             - Prefer at most 10 edits per call; split long new_string values across multiple calls to avoid oversized arguments.
                             - Think through which files and changes are needed first, then complete all edits in one go.
                             Returns: on success, each edit reports its file path with n replacement(s), and the output ends with a summary of Applied X/Y operation(s); on failure, the failing operation index is identified.
             "#.into(),
            read_only: false,
            // No top-level `required`: legacy `operations` / flat shapes stay accepted by
            // the validator (normalised in `EditFileParams`) while the model-facing schema
            // only advertises `files`.
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "files": {
                        "type": "object",
                        "minProperties": 1,
                        "description": "Map from target file path to the ordered list of edits for that file. Put every file that needs changing in this map; all files are edited in one call.",
                        "additionalProperties": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "old_string": {"type": "string", "description": "Exact text to find (must not be empty)"},
                                    "new_string": {"type": "string", "description": "Replacement text"},
                                    "replace_all": {"type": "boolean", "description": "Replace all occurrences (default: false)", "default": false}
                                },
                                "required": ["old_string", "new_string"]
                            }
                        }
                    }
                }
            }),
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    pub fn grep_files(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            fs,
            name: "grep_files".into(),
            description: "Search file contents with a regular expression pattern (supports inline flags like (?i); invalid regex falls back to literal substring matching). Returns at most 100 matches by default to keep tool output bounded.".into(),
            read_only: true,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "正则表达式（支持 (?i) 等内联 flag；非法正则会回退为字面量匹配）"},
                    "path": {"type": "string", "description": "Directory or file to search; defaults to the filesystem root"},
                    "glob": {"type": "string", "description": "Optional file filter glob. A pattern without / matches the file name at any depth (e.g. *.rs); a pattern containing / matches the path relative to path (e.g. src/**/*.java)"},
                    "ignore_case": {"type": "boolean", "description": "Case-insensitive pattern matching (default false)", "default": false},
                    "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "description": "content = matching lines (default); files_with_matches = paths only; count = matches per file", "default": "content"},
                    "type": {"type": "string", "description": "Optional file type name (rust, python, js, ts, go, java, c, cpp, markdown, json, toml, yaml, html, css, shell). Mutually exclusive with glob"},
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Optional list of files/dirs to search instead of path"},
                    "limit": {"type": "integer", "description": "Maximum matches to return (default/recommended: 100; hard maximum: 1000)", "default": 100}
                },
                "required": ["pattern"]
            }),
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    /// Creates `grep_files` with an explicit output-compaction configuration.
    ///
    /// `content` mode repeats the full path on every match line; compaction collapses such
    /// runs into per-path headings. It is on by default (`AGENTSCOPE_OUTPUT_COMPACT=0`
    /// switches the default off) and [`CompactConfig::disabled`] does the same per tool.
    pub fn grep_files_with_compaction(fs: Arc<dyn Filesystem>, compact: CompactConfig) -> Self {
        Self {
            compact,
            ..Self::grep_files(fs)
        }
    }

    pub fn glob_files(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            fs,
            name: "glob_files".into(),
            description: "Find files matching a glob pattern relative to the base path (supports *, ?, **, [abc], {a,b}). Returns at most 200 files by default to keep tool output bounded.".into(),
            read_only: true,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern, matched relative to the base path (e.g. *.java, **/*.java, src/**/*.rs)"},
                    "path": {"type": "string", "description": "Base directory to search from", "default": "/"},
                    "limit": {"type": "integer", "description": "Maximum files to return (default/recommended: 200; hard maximum: 1000)", "default": 200}
                },
                "required": ["pattern"]
            }),
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    pub fn list_files(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            fs,
            name: "list_files".into(),
            description: "List files and directories at the given path.".into(),
            read_only: true,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory path to list"}
                },
                "required": ["path"]
            }),
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    /// Registers all filesystem tools into a toolkit.
    pub fn register(toolkit: &Toolkit, fs: Arc<dyn Filesystem>) {
        Self::register_with_truncate_args(toolkit, fs, None);
    }

    /// Registers all filesystem tools with an active argument-truncation config.
    pub fn register_with_truncate_args(
        toolkit: &Toolkit,
        fs: Arc<dyn Filesystem>,
        truncate_args: Option<TruncateArgsConfig>,
    ) {
        for tool in [
            Self::read_file(fs.clone()),
            Self::write_file(fs.clone()),
            Self::edit_file(fs.clone()),
            Self::grep_files(fs.clone()),
            Self::glob_files(fs.clone()),
            Self::list_files(fs),
        ] {
            toolkit.register_tool(Arc::new(tool.with_truncate_args(truncate_args.clone())));
        }
    }
}
fn str_arg(args: &JsonMap, key: &str) -> Result<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| agentscope_core::Error::Tool(format!("Missing string argument: {key}")))
}

fn opt_str_arg(args: &JsonMap, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Addresses one immediate entry of `dir` by joining the entry's name onto the
/// caller-supplied directory path.
///
/// `ls` spells entry paths in the backend's display form (`/a/b` for local/remote,
/// relative for the sandbox), which does not necessarily resolve back the same way the
/// caller spelled the directory (`src`, `.`, `/`, ...). Rebuilding the child as
/// `<dir>/<name>` keeps the caller's spelling so every backend resolves it to the same
/// directory the listing came from.
fn child_path(dir: &str, entry_path: &str) -> String {
    let name = entry_path
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(entry_path);
    let base = dir.trim_end_matches(['/', '\\']);
    if base.is_empty() || base == "." {
        name.to_string()
    } else {
        format!("{base}/{name}")
    }
}

/// Decoded byte length of a base64 `FileData.content`.
fn binary_len(content: &str) -> usize {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(content.as_bytes())
        .map(|decoded| decoded.len())
        .unwrap_or(content.len())
}

/// Body for a failed `read_file`: lists the path as a directory when it is one,
/// otherwise renders the read error.
async fn read_error_body(
    fs: &Arc<dyn Filesystem>,
    rt: &RuntimeContext,
    path: &str,
    error: agentscope_core::Error,
) -> String {
    // A directory cannot be read as a file: list it instead. An empty `ls` only
    // proves a directory when the path also exists (remote and overlay backends
    // return an empty listing for missing paths).
    let listing = match fs.ls(rt, path).await {
        Ok(entries) if !entries.is_empty() || fs.exists(rt, path).await.unwrap_or(false) => {
            Some(render_directory(fs, rt, path, entries).await)
        }
        _ => None,
    };
    match listing {
        Some(listing) => listing,
        None => format!("ERROR: {error}"),
    }
}

/// Per-file details for a directory listing: line / character / byte counts for text,
/// or the decoded byte size for binary. Read through the same filesystem so every
/// backend reports the content it would serve to `read_file`.
async fn file_details(fs: &Arc<dyn Filesystem>, rt: &RuntimeContext, path: &str) -> String {
    match fs.read(rt, path, 0, 0).await {
        Ok(data) if data.encoding == "base64" => {
            format!("binary, bytes: {}", binary_len(&data.content))
        }
        Ok(data) => format!(
            "lines: {}, chars: {}, bytes: {}",
            data.content.lines().count(),
            data.content.chars().count(),
            data.content.len()
        ),
        Err(e) => format!("unreadable: {e}"),
    }
}

/// Renders a directory listing for `read_file`: subdirectories (with how many files
/// live beneath each, via the same `glob("**")` recursion `glob_files` uses) followed
/// by the files with their content statistics.
async fn render_directory(
    fs: &Arc<dyn Filesystem>,
    rt: &RuntimeContext,
    dir: &str,
    entries: Vec<FileInfo>,
) -> String {
    let mut dirs: Vec<&FileInfo> = entries.iter().filter(|e| e.is_directory).collect();
    let mut files: Vec<&FileInfo> = entries.iter().filter(|e| !e.is_directory).collect();
    dirs.sort_by(|a, b| a.path.cmp(&b.path));
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if dirs.is_empty() && files.is_empty() {
        return format!("Empty directory: {dir}");
    }
    let mut lines = vec![format!(
        "Directory: {dir} ({} subdirectories, {} files)",
        dirs.len(),
        files.len()
    )];
    for entry in dirs {
        let path = child_path(dir, &entry.path);
        let display = entry.path.trim_end_matches(['/', '\\']);
        let count = match fs.glob(rt, "**", &path).await {
            Ok(found) => format!("{} files", found.iter().filter(|f| !f.is_directory).count()),
            Err(_) => "file count unavailable".to_string(),
        };
        lines.push(format!("[DIR]  {display}/ ({count})"));
    }
    for entry in files {
        let path = child_path(dir, &entry.path);
        let details = file_details(fs, rt, &path).await;
        lines.push(format!("[FILE] {} ({details})", entry.path));
    }
    lines.join("\n")
}

/// Resolves a search-tool `limit` argument: missing → `default_limit`, present →
/// clamped to `max_limit`. Returns an error when the caller passes a value < 1.
fn search_limit(
    args: &JsonMap,
    key: &str,
    default_limit: usize,
    max_limit: usize,
) -> Result<usize> {
    match args.get(key).and_then(|v| v.as_u64()) {
        None => Ok(default_limit),
        Some(0) => Err(agentscope_core::Error::Tool(format!(
            "{key} must be greater than 0"
        ))),
        Some(u) => Ok((u as usize).min(max_limit)),
    }
}

/// Appends a truncation notice when `total` exceeds `limit`, mirroring the Java
/// `FilesystemTool#appendTruncationNotice`.
pub(super) fn append_truncation_notice(
    output: String,
    total: usize,
    limit: usize,
    result_label: &str,
) -> String {
    if total <= limit {
        return output;
    }
    let mut out = output;
    out.push_str(&format!(
        "\n\n(Truncated: showing {} of {} {result_label}. Narrow the path/pattern or increase limit to see more.)",
        limit, total
    ));
    out
}
#[async_trait]
impl Tool for FilesystemTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.schema.clone()
    }

    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let rt = runtime_from_ctx(&ctx);
        let output = match self.name.as_str() {
            "read_file" => {
                let params: ReadFileParams =
                    serde_json::from_value(serde_json::Value::Object(args.clone())).map_err(
                        |e| agentscope_core::Error::Tool(format!("Invalid read_file params: {e}")),
                    )?;
                let mode = params.mode.unwrap_or(if params.limit.is_some() {
                    ReadMode::Content
                } else {
                    ReadMode::Outline
                });
                let offset = params.offset;
                let limit = params.limit.unwrap_or_else(default_read_limit);
                let mut outputs = Vec::new();
                for path in &params.file_paths {
                    if mode == ReadMode::Outline && file_outline::supports(path) {
                        let body = match self.fs.read(&rt, path, 0, 0).await {
                            Ok(d) if d.encoding == "base64" => {
                                format!(
                                    "(binary file, {} bytes; no outline available)",
                                    binary_len(&d.content)
                                )
                            }
                            Ok(d) => file_outline::render(path, &d.content),
                            Err(e) => read_error_body(&self.fs, &rt, path, e).await,
                        };
                        outputs.push(format!("### {path}\n{body}"));
                        continue;
                    }
                    let body = match self.fs.read(&rt, path, offset, limit).await {
                        Ok(d) if d.encoding != "base64" => numbered_content(&d.content, offset),
                        Ok(d) => d.content,
                        Err(e) => read_error_body(&self.fs, &rt, path, e).await,
                    };
                    outputs.push(format!("### {path}\n{body}"));
                }
                if outputs.is_empty() {
                    "No files to read".to_string()
                } else {
                    outputs.join("\n\n")
                }
            }
            "write_file" => {
                let params: WriteFileParams =
                    serde_json::from_value(serde_json::Value::Object(args.clone())).map_err(
                        |e| agentscope_core::Error::Tool(format!("Invalid write_file params: {e}")),
                    )?;
                for op in &params.operations {
                    if let Some(error) = reject_omitted_arg_placeholder(
                        &op.content,
                        self.truncate_args.as_ref(),
                        "write_file",
                        "content",
                        Some(&op.path),
                        "Read the file from workspace, reissue with the complete unabbreviated content, or write it in smaller chunks.",
                    ) {
                        return Ok(error);
                    }
                }
                let mut outputs = Vec::new();
                let mut diffs = Vec::new();
                for op in &params.operations {
                    // Capture the pre-write content (None for a new file) so the ACP
                    // client can render a proper diff. A failed read is non-fatal.
                    let before = self
                        .fs
                        .read(&rt, &op.path, 0, 0)
                        .await
                        .ok()
                        .map(|d| d.content);
                    match self.fs.write(&rt, &op.path, &op.content).await {
                        Ok(()) => {
                            outputs.push(format!(" {} Written", op.path));
                            diffs.push(diff_entry(&op.path, before, op.content.clone()));
                        }
                        Err(e) => outputs.push(format!(" {}\nERROR: {e}", op.path)),
                    }
                }
                let text = if outputs.is_empty() {
                    "No operations to write".to_string()
                } else {
                    outputs.join("\n\n")
                };
                return Ok(with_diffs(ToolResultBlock::text(text), diffs));
            }
            "edit_file" => {
                let params: EditFileParams =
                    serde_json::from_value(serde_json::Value::Object(args.clone())).map_err(
                        |e| agentscope_core::Error::Tool(format!("Invalid edit_file params: {e}")),
                    )?;
                let operations = params.into_operations();
                if operations.is_empty() {
                    return Ok(ToolResultBlock::text(
                        "No operations provided: pass `files: {path: [{old_string, new_string}]}`.",
                    ));
                }
                for op in &operations {
                    if let Some(error) = reject_omitted_arg_placeholder(
                        &op.new_string,
                        self.truncate_args.as_ref(),
                        "edit_file",
                        "new_string",
                        Some(&op.path),
                        "Read the file from workspace, reissue with the complete unabbreviated content, or apply edits in smaller chunks.",
                    ) {
                        return Ok(error);
                    }
                }
                let total = operations.len();
                let mut outputs = Vec::new();
                let mut diffs = Vec::new();
                let mut applied = 0usize;
                for (i, op) in operations.iter().enumerate() {
                    let before = self
                        .fs
                        .read(&rt, &op.path, 0, 0)
                        .await
                        .ok()
                        .map(|d| d.content);
                    match self
                        .fs
                        .edit(
                            &rt,
                            &op.path,
                            &op.old_string,
                            &op.new_string,
                            op.replace_all,
                        )
                        .await
                    {
                        Ok(n) => {
                            applied += 1;
                            outputs.push(format!("{} {n} replacement(s)", op.path));
                            if let Some(old) = before {
                                let new = self
                                    .fs
                                    .read(&rt, &op.path, 0, 0)
                                    .await
                                    .ok()
                                    .map(|d| d.content)
                                    .unwrap_or_default();
                                diffs.push(diff_entry(&op.path, Some(old), new));
                            }
                        }
                        Err(e) => {
                            outputs.push(format!("{}\nERROR (operation #{}): {e}", op.path, i + 1))
                        }
                    }
                }
                let text = format!(
                    "{}\n\nApplied {applied}/{total} operation(s)",
                    outputs.join("\n\n")
                );
                return Ok(with_diffs(ToolResultBlock::text(text), diffs));
            }
            "grep_files" => {
                let pattern = super::grep_options::pattern(&args)?;
                let glob = super::grep_options::glob(&args)?;
                let limit = search_limit(&args, "limit", 100, 1000)?;
                let mode = opt_str_arg(&args, "output_mode").unwrap_or_else(|| "content".into());
                let mut matches = Vec::new();
                for target in super::grep_options::targets(&args) {
                    let found = match self
                        .fs
                        .grep(&rt, &pattern, Some(&target), glob.as_deref())
                        .await
                    {
                        Ok(found) => found,
                        Err(e) => return Ok(ToolResultBlock::error(e.to_string())),
                    };
                    matches.extend(found);
                }
                let report =
                    super::grep_options::format_matches(&matches, limit, &mode, &self.compact);
                if report.compacted {
                    tracing::debug!(
                        saved_chars = report.saved_chars,
                        hoisted_files = report.hoisted_files,
                        hoisted_lines = report.hoisted_lines,
                        "grep output compacted"
                    );
                }
                let mut metadata = JsonMap::new();
                report.record_metadata(&mut metadata);
                let mut block = ToolResultBlock::text(report.text);
                block.metadata = metadata;
                return Ok(block);
            }
            "glob_files" => {
                let pattern = str_arg(&args, "pattern")?;
                let path = opt_str_arg(&args, "path").unwrap_or_else(|| "/".into());
                let limit = search_limit(&args, "limit", 200, 1000)?;
                match self.fs.glob(&rt, &pattern, &path).await {
                    Ok(files) if files.is_empty() => "No matching files found".to_string(),
                    Ok(files) => {
                        let total = files.len();
                        let output = files
                            .iter()
                            .take(limit)
                            .map(|f| {
                                if f.is_directory {
                                    format!("{}/", f.path)
                                } else {
                                    format!("{} ({} bytes)", f.path, f.size)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        append_truncation_notice(output, total, limit, "files")
                    }
                    Err(e) => return Ok(ToolResultBlock::error(e.to_string())),
                }
            }
            "list_files" => {
                let path = str_arg(&args, "path")?;
                match self.fs.ls(&rt, &path).await {
                    Ok(entries) if entries.is_empty() => {
                        format!("Empty directory: {path}")
                    }
                    Ok(entries) => entries
                        .iter()
                        .map(|f| {
                            let prefix = if f.is_directory { "[DIR]  " } else { "[FILE] " };
                            let suffix = if f.is_directory {
                                String::new()
                            } else {
                                format!(" ({} bytes)", f.size)
                            };
                            format!("{prefix}{}{suffix}", f.path)
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(e) => return Ok(ToolResultBlock::error(e.to_string())),
                }
            }
            other => {
                return Err(agentscope_core::Error::Tool(format!(
                    "unknown operation: {other}"
                )))
            }
        };
        Ok(ToolResultBlock::text(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::remote::store::{InMemoryStore, NamespaceFactory};
    use crate::filesystem::remote::RemoteFilesystem;

    /// Mirrors the harness namespace layout: agent → user.
    struct UserNamespace;

    impl NamespaceFactory for UserNamespace {
        fn get_namespace(&self, ctx: &RuntimeContext) -> Vec<String> {
            vec![
                "agents".to_string(),
                ctx.agent_id().unwrap_or("anon").to_string(),
                "users".to_string(),
                ctx.user_id().unwrap_or("_default").to_string(),
            ]
        }
    }

    fn tool_ctx(user: &str) -> ToolExecutionContext {
        let mut ctx = ToolExecutionContext::default();
        ctx.runtime
            .insert("agentId".to_string(), serde_json::json!("a1"));
        ctx.runtime
            .insert("userId".to_string(), serde_json::json!(user));
        ctx.runtime
            .insert("sessionId".to_string(), serde_json::json!("s1"));
        ctx
    }

    fn args(value: serde_json::Value) -> JsonMap {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn a_diff_entry_past_the_size_budget_carries_only_its_shape() {
        // The payload is held from the tool call until a transport renders it, so a large file
        // is reported by size instead of by content.
        let big = "x".repeat(MAX_DIFF_TEXT_BYTES);
        let entry = diff_entry("big.txt", Some("y".repeat(1024)), big.clone());
        assert_eq!(entry["path"], "big.txt");
        assert_eq!(entry["truncated"], serde_json::json!(true));
        assert_eq!(entry["old_bytes"], serde_json::json!(1024));
        assert_eq!(entry["new_bytes"], serde_json::json!(big.len()));
        assert!(
            entry.get("new_text").is_none(),
            "the content must not be carried past the budget"
        );

        let small = diff_entry("a.txt", Some("old".to_string()), "new".to_string());
        assert_eq!(small["new_text"], "new");
        assert!(small.get("truncated").is_none());
    }

    #[tokio::test]
    async fn reads_and_writes_stay_in_the_callers_namespace() {
        let fs: Arc<dyn Filesystem> = Arc::new(RemoteFilesystem::new(
            Arc::new(InMemoryStore::new()),
            Arc::new(UserNamespace),
        ));
        let write = FilesystemTool::write_file(fs.clone());
        let read = FilesystemTool::read_file(fs);

        write
            .call(
                args(serde_json::json!({
                    "operations": [{"path": "/notes.md", "content": "hello"}]
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("write");

        // The same caller context resolves to the same namespace, so it reads its own write.
        let own = read
            .call(
                args(serde_json::json!({"filePath": "/notes.md", "mode": "content"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read");
        assert!(
            own.text_content().contains("hello"),
            "unexpected result: {}",
            own.text_content()
        );

        // A different user must not see it: the write went to alice's namespace, not the
        // anonymous one.
        let other = read
            .call(
                args(serde_json::json!({"filePath": "/notes.md"})),
                tool_ctx("bob"),
            )
            .await
            .expect("read");
        assert!(
            other.text_content().contains("ERROR"),
            "bob must not read alice's file: {}",
            other.text_content()
        );
    }

    #[tokio::test]
    async fn read_file_defaults_to_outline_without_limit_and_limit_selects_content() {
        let dir = std::env::temp_dir().join(format!(
            "fs_tool_outline_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("doc.md"), "# Title\n\nbody\n\n## Section\n").unwrap();
        std::fs::write(dir.join("main.rs"), "pub struct Foo;\npub fn bar() {}\n").unwrap();
        std::fs::write(dir.join("note.txt"), "plain\ntext").unwrap();
        let fs: Arc<dyn Filesystem> = Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let tool = FilesystemTool::read_file(fs);

        // No limit -> outline for markdown (line numbers are 1-based).
        let out = tool
            .call(
                args(serde_json::json!({"filePath": "/doc.md"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read outline");
        assert_eq!(
            out.text_content(),
            "### /doc.md\nOUTLINE (5 lines; use offset/limit or mode=\"content\" to read content)\nL1-5: # Title\nL5: ## Section"
        );

        // A supplied limit selects content, as before.
        let out = tool
            .call(
                args(serde_json::json!({"filePath": "/doc.md", "limit": 2})),
                tool_ctx("alice"),
            )
            .await
            .expect("read content");
        assert_eq!(out.text_content(), "### /doc.md\nL1: # Title\nL2: ");

        // Paged content keeps the file's real 1-based line numbers (blank lines included).
        let out = tool
            .call(
                args(serde_json::json!({"filePath": "/doc.md", "offset": 2, "limit": 2})),
                tool_ctx("alice"),
            )
            .await
            .expect("read offset content");
        assert_eq!(out.text_content(), "### /doc.md\nL3: body\nL4: ");

        // Explicit mode wins over the limit-derived default.
        let out = tool
            .call(
                args(serde_json::json!({"filePath": "/main.rs", "mode": "outline", "limit": 1})),
                tool_ctx("alice"),
            )
            .await
            .expect("read outline");
        assert_eq!(
            out.text_content(),
            "### /main.rs\nOUTLINE (2 lines; use offset/limit or mode=\"content\" to read content)\nL1: struct Foo\nL2: fn bar"
        );

        // File types without an outline fall back to content.
        let out = tool
            .call(
                args(serde_json::json!({"filePath": "/note.txt"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read fallback");
        assert_eq!(out.text_content(), "### /note.txt\nL1: plain\nL2: text");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn read_file_lists_a_directory_with_subdirectory_counts_and_file_stats() {
        let dir = std::env::temp_dir().join(format!(
            "fs_tool_read_dir_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("sub/nested")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\nworld").unwrap();
        std::fs::write(dir.join("sub/b.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.join("sub/nested/c.txt"), "c").unwrap();
        std::fs::write(dir.join("bin.dat"), "ab\0cd").unwrap();
        let fs: Arc<dyn Filesystem> = Arc::new(crate::filesystem::LocalFilesystem::sandboxed(&dir));
        let tool = FilesystemTool::read_file(fs);

        let out = tool
            .call(
                args(serde_json::json!({"filePath": "/"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read dir");
        assert_eq!(
            out.text_content(),
            "### /\nDirectory: / (2 subdirectories, 2 files)\n\
             [DIR]  /empty/ (0 files)\n\
             [DIR]  /sub/ (2 files)\n\
             [FILE] /a.txt (lines: 2, chars: 11, bytes: 11)\n\
             [FILE] /bin.dat (binary, bytes: 5)"
        );

        // A relative directory path keeps the caller's spelling while addressing children.
        let relative = tool
            .call(
                args(serde_json::json!({"filePath": "sub"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read relative dir");
        assert_eq!(
            relative.text_content(),
            "### sub\nDirectory: sub (1 subdirectories, 1 files)\n\
             [DIR]  /sub/nested/ (1 files)\n\
             [FILE] /sub/b.txt (lines: 3, chars: 14, bytes: 14)"
        );

        // An empty directory is still a directory listing.
        let empty = tool
            .call(
                args(serde_json::json!({"filePath": "/empty"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read empty dir");
        assert_eq!(empty.text_content(), "### /empty\nEmpty directory: /empty");

        // A missing path keeps the pre-directory error shape.
        let missing = tool
            .call(
                args(serde_json::json!({"filePath": "/nope"})),
                tool_ctx("alice"),
            )
            .await
            .expect("read missing");
        assert!(
            missing.text_content().starts_with("### /nope\nERROR: "),
            "{}",
            missing.text_content()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn read_file_lists_a_remote_directory() {
        let fs: Arc<dyn Filesystem> = Arc::new(RemoteFilesystem::new(
            Arc::new(InMemoryStore::new()),
            Arc::new(UserNamespace),
        ));
        let write = FilesystemTool::write_file(fs.clone());
        let read = FilesystemTool::read_file(fs);
        write
            .call(
                args(serde_json::json!({
                    "operations": [
                        {"path": "/notes/a.md", "content": "line1\nline2"},
                        {"path": "/notes/sub/b.md", "content": "x"}
                    ]
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("write");

        let out = read
            .call(
                args(serde_json::json!({"filePath": ["/notes"]})),
                tool_ctx("alice"),
            )
            .await
            .expect("read remote dir");
        assert_eq!(
            out.text_content(),
            "### /notes\nDirectory: /notes (1 subdirectories, 1 files)\n\
             [DIR]  /notes/sub/ (1 files)\n\
             [FILE] /notes/a.md (lines: 2, chars: 11, bytes: 11)"
        );

        // A missing remote path has no store entry and no children: it must stay an ERROR,
        // not be mistaken for an empty virtual directory.
        let missing = read
            .call(
                args(serde_json::json!({"filePath": ["/missing"]})),
                tool_ctx("alice"),
            )
            .await
            .expect("read missing remote path");
        assert!(
            missing.text_content().starts_with("### /missing\nERROR: "),
            "{}",
            missing.text_content()
        );
    }

    fn in_memory_fs() -> Arc<dyn Filesystem> {
        Arc::new(RemoteFilesystem::new(
            Arc::new(InMemoryStore::new()),
            Arc::new(UserNamespace),
        ))
    }

    fn tool_runtime() -> RuntimeContext {
        RuntimeContext::default()
            .with_session_id("s1")
            .with_user_id("alice")
            .with_agent_id("a1")
    }

    fn assert_omission_refusal(result: &ToolResultBlock, tool: &str, param: &str, scope: &str) {
        use agentscope_core::message::{ToolErrorMetadata, ToolResultState};

        assert_eq!(result.final_state(), ToolResultState::Error);
        let text = result.text_content();
        assert!(
            text.contains(&format!("Refusing to execute '{tool}'")),
            "{text}"
        );
        assert!(text.contains(&format!("parameter '{param}'")), "{text}");
        assert!(
            text.contains("history compaction omission placeholder"),
            "{text}"
        );
        assert_eq!(
            result.metadata.get(ToolErrorMetadata::ERROR_KIND),
            Some(&serde_json::json!("invalid_argument"))
        );
        assert_eq!(
            result.metadata.get(ToolErrorMetadata::ERROR_SCOPE),
            Some(&serde_json::json!(scope)),
            "the error scope must identify the target path"
        );
    }

    #[tokio::test]
    async fn write_file_rejects_a_history_omission_sentinel_before_touching_the_filesystem() {
        let fs = in_memory_fs();
        let write = FilesystemTool::write_file(fs.clone())
            .with_truncate_args(Some(TruncateArgsConfig::default()));
        let content = format!("# Report\n\n{}", TruncateArgsConfig::OMITTED_ARG_SENTINEL);
        let result = write
            .call(
                args(serde_json::json!({
                    "operations": [{"path": "/report.md", "content": content}]
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("guard returns an error block");
        assert_omission_refusal(&result, "write_file", "content", "/report.md");

        // The guard ran before any write: the file must not exist.
        let read = FilesystemTool::read_file(fs)
            .call(
                args(serde_json::json!({"filePath": ["/report.md"]})),
                tool_ctx("alice"),
            )
            .await
            .expect("read");
        assert!(
            read.text_content().contains("ERROR"),
            "{}",
            read.text_content()
        );
    }

    #[tokio::test]
    async fn edit_file_rejects_a_sentinel_new_string_but_allows_cleaning_a_sentinel_old_string() {
        let fs = in_memory_fs();
        fs.write(
            &tool_runtime(),
            "/notes.md",
            &format!("begin {} end", TruncateArgsConfig::OMITTED_ARG_SENTINEL),
        )
        .await
        .expect("seed the file directly");
        let edit = FilesystemTool::edit_file(fs.clone())
            .with_truncate_args(Some(TruncateArgsConfig::default()));

        // A placeholder echoed into new_string is refused.
        let rejected = edit
            .call(
                args(serde_json::json!({
                    "files": {"/notes.md": [{
                        "old_string": "begin",
                        "new_string": TruncateArgsConfig::OMITTED_ARG_SENTINEL
                    }]}
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("guard returns an error block");
        assert_omission_refusal(&rejected, "edit_file", "new_string", "/notes.md");
        let still = fs
            .read(&tool_runtime(), "/notes.md", 0, 0)
            .await
            .unwrap()
            .content;
        assert!(still.starts_with("begin "), "{still}");

        // The same placeholder in old_string is the text being cleaned up: allowed.
        let cleaned = edit
            .call(
                args(serde_json::json!({
                    "files": {"/notes.md": [{
                        "old_string": format!("begin {} end", TruncateArgsConfig::OMITTED_ARG_SENTINEL),
                        "new_string": "clean"
                    }]}
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("edit");
        assert_eq!(
            cleaned.final_state(),
            agentscope_core::message::ToolResultState::Success
        );
        let after = fs
            .read(&tool_runtime(), "/notes.md", 0, 0)
            .await
            .unwrap()
            .content;
        assert_eq!(after, "clean");
    }

    #[tokio::test]
    async fn a_configured_custom_truncation_text_is_rejected_but_ordinary_content_is_allowed() {
        let fs = in_memory_fs();
        let custom_marker = "[custom-history-note-that-is-long-enough]";
        let custom_cfg = TruncateArgsConfig::builder()
            .truncation_text(custom_marker)
            .build();
        let guarded = FilesystemTool::write_file(fs.clone()).with_truncate_args(Some(custom_cfg));
        let rejected = guarded
            .call(
                args(serde_json::json!({
                    "operations": [{"path": "/custom.md", "content": format!("body {custom_marker}")}]
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("guard returns an error block");
        assert_omission_refusal(&rejected, "write_file", "content", "/custom.md");

        // Without that configuration the same text is ordinary content.
        let default_cfg = FilesystemTool::write_file(fs.clone())
            .with_truncate_args(Some(TruncateArgsConfig::default()));
        let allowed = default_cfg
            .call(
                args(serde_json::json!({
                    "operations": [{"path": "/custom.md", "content": format!("body {custom_marker}")}]
                })),
                tool_ctx("alice"),
            )
            .await
            .expect("write");
        assert_eq!(
            allowed.final_state(),
            agentscope_core::message::ToolResultState::Success
        );
        let stored = fs
            .read(&tool_runtime(), "/custom.md", 0, 0)
            .await
            .unwrap()
            .content;
        assert_eq!(stored, format!("body {custom_marker}"));
    }

    #[tokio::test]
    async fn grep_files_can_still_search_for_the_history_omission_sentinel() {
        let fs = in_memory_fs();
        fs.write(
            &tool_runtime(),
            "/report.md",
            &format!("marker: {}", TruncateArgsConfig::OMITTED_ARG_SENTINEL),
        )
        .await
        .expect("seed the file directly");
        let grep =
            FilesystemTool::grep_files(fs).with_truncate_args(Some(TruncateArgsConfig::default()));
        let out = grep
            .call(
                args(serde_json::json!({"pattern": TruncateArgsConfig::OMITTED_ARG_SENTINEL})),
                tool_ctx("alice"),
            )
            .await
            .expect("grep");
        assert_eq!(
            out.final_state(),
            agentscope_core::message::ToolResultState::Success
        );
        assert!(
            out.text_content().contains("report.md"),
            "{}",
            out.text_content()
        );
    }
}
