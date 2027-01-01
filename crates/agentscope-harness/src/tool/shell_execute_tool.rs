//! Shell execution tool backed by a `SandboxFilesystem`, mirroring `ShellExecuteTool`.
use std::borrow::Cow;
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result;
use agentscope_core::message::{
    JsonMap, ToolErrorKind, ToolErrorMetadata, ToolExecutionDetails, ToolExecutionOutcome,
    ToolResultBlock, ToolResultState,
};
use agentscope_core::tool::{
    is_dangerous_command, Tool, ToolExecutionContext, Toolkit, TOOL_CALL_ID_CONTEXT_KEY,
};
use async_trait::async_trait;

use super::omitted_arg_guard::reject_omitted_arg_placeholder;
use super::output_compact::{compact_grep_like, CompactConfig};
use crate::agent::memory::compaction::TruncateArgsConfig;
use crate::filesystem::SandboxFilesystem;

/// Executes a shell command in the sandbox and returns combined output + exit code.
pub struct ShellExecuteTool {
    sandbox: Arc<dyn SandboxFilesystem>,
    compact: CompactConfig,
    truncate_args: Option<TruncateArgsConfig>,
}

impl ShellExecuteTool {
    pub const NAME: &'static str = "execute";

    /// Creates the tool with shell-output compaction enabled (see [`CompactConfig`]).
    pub fn new(sandbox: Arc<dyn SandboxFilesystem>) -> Self {
        Self {
            sandbox,
            compact: CompactConfig::from_env(),
            truncate_args: None,
        }
    }

    /// Creates the tool with an explicit compaction configuration.
    pub fn with_output_compaction(
        sandbox: Arc<dyn SandboxFilesystem>,
        compact: CompactConfig,
    ) -> Self {
        Self {
            sandbox,
            compact,
            truncate_args: None,
        }
    }

    /// Attaches the active `truncateArgs` configuration so a command echo of a history
    /// omission placeholder is refused before the sandbox runs it.
    pub fn with_truncate_args(mut self, truncate_args: Option<TruncateArgsConfig>) -> Self {
        self.truncate_args = truncate_args;
        self
    }

    pub fn register(toolkit: &Toolkit, sandbox: Arc<dyn SandboxFilesystem>) {
        toolkit.register_tool(Arc::new(Self::new(sandbox)));
    }
}
fn opt_str_arg(args: &JsonMap, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Rebuilds the call-scoped identity the runtime hands to tools.
///
/// `ToolExecutionContext` carries session / user as plain runtime entries; a sandbox
/// filesystem needs them to resolve the isolation-scoped working directory, so the tool
/// must forward them instead of passing `RuntimeContext::default()` (which loses the
/// identity and pins every caller to the shared root).
fn runtime_context(runtime: &JsonMap) -> RuntimeContext {
    let mut rt = RuntimeContext::default();
    if let Some(session) = runtime.get("sessionId").and_then(|value| value.as_str()) {
        rt = rt.with_session_id(session);
    }
    if let Some(user) = runtime.get("userId").and_then(|value| value.as_str()) {
        rt = rt.with_user_id(user);
    }
    rt
}

/// Renders a finished command into the tool result the model sees.
///
/// Kept separate from [`Tool::call`] so the output shaping (exit-code header,
/// compaction, truncation notice, metadata counters) is testable without a sandbox.
///
/// `exit_code` is `None` when the execution path could not confirm the process outcome
/// (Java `ExecuteResponse.exitCode` `null`): the header says `Exit code: null`, the execution
/// details carry `outcome = UNKNOWN` with no exit code, and the result is an `internal_error`.
/// Mirrors Java `ShellExecuteTool#execute`: a confirmed timeout is a `timeout` error, a
/// non-zero exit a `command_failed` error whose scope is the best-effort executable name, and a
/// successful run carries no error metadata at all.
pub(crate) fn format_execute_output(
    exit_code: Option<i32>,
    output: &str,
    truncated: bool,
    timed_out: bool,
    cancelled: bool,
    command: &str,
    compact: &CompactConfig,
) -> ToolResultBlock {
    // A command can print a binary file (`cat logo.png`, `head -c 200 /dev/zero`), and
    // `String::from_utf8_lossy` keeps the NUL bytes because they are valid UTF-8. The durable
    // record format refuses `U+0000` (PostgreSQL `jsonb` cannot store it), so a single such byte
    // refuses the whole session commit and fails the run. The tool result is where it stops.
    let output = without_nul(output);
    // A client-cancelled command is not a process result: saying "cancelled" keeps the model
    // (and the UI) from reading the kill signal as a failure it should retry.
    let mut text = if cancelled {
        "Command cancelled by the client.\n".to_string()
    } else {
        // Java appends the nullable `Integer` exit code, so an unknown outcome renders `null`.
        let rendered = exit_code.map_or_else(|| "null".to_string(), |code| code.to_string());
        format!("Exit code: {rendered}\n")
    };
    if timed_out {
        text.push_str("Timed out: true\n");
    }
    let mut metadata = JsonMap::new();
    if !output.trim().is_empty() {
        text.push('\n');
        let report = compact_grep_like(&output, compact);
        if report.compacted {
            tracing::debug!(
                saved_chars = report.saved_chars,
                hoisted_files = report.hoisted_files,
                hoisted_lines = report.hoisted_lines,
                "shell output compacted"
            );
        }
        report.record_metadata(&mut metadata);
        text.push_str(&report.text);
    }
    if truncated && !timed_out {
        // A timeout already implies the output is incomplete; the timeout line says why.
        text.push_str("\n(output was truncated)");
    }
    // Mirrors Java `ExecuteResponse.isSuccess`: a confirmed timeout is never success, even when
    // the runtime reported exit code 0 alongside the flag.
    let is_success = !timed_out && exit_code == Some(0);
    // Producer-supplied execution facts (mirrors Java `ShellExecuteTool`): a successful
    // process is not a verified task, and an exit code is the only process-level evidence.
    // An absent exit code means unknown, never zero.
    let outcome = match exit_code {
        None => ToolExecutionOutcome::Unknown,
        Some(_) if is_success => ToolExecutionOutcome::Succeeded,
        Some(_) => ToolExecutionOutcome::Failed,
    };
    let mut details = ToolExecutionDetails::new("shell", outcome).with_output_truncated(truncated);
    if let Some(code) = exit_code {
        details = details.with_exit_code(code);
    }
    let mut block = ToolResultBlock::text(text)
        .with_execution_details(details)
        .with_state(if is_success {
            ToolResultState::Success
        } else {
            ToolResultState::Error
        });
    // Merge, not replace: the compaction counters and the execution details share the
    // attribute map.
    block.metadata.extend(metadata);
    if !is_success {
        let kind = if timed_out {
            ToolErrorKind::Timeout
        } else if exit_code.is_none() {
            ToolErrorKind::InternalError
        } else {
            ToolErrorKind::CommandFailed
        };
        let scope = executable_scope(command);
        block.metadata.extend(ToolErrorMetadata::of(
            kind,
            scope.as_deref(),
            Some(kind == ToolErrorKind::Timeout),
        ));
    }
    block
}

/// Best-effort failure classification, not a shell parser or a security boundary.
///
/// Mirrors Java `ShellExecuteTool.executableScope`: recognizes simple cd/assignment/launcher
/// prefixes so a failed command's error scope names the executable without leaking its
/// arguments; ambiguous shell syntax has no scope.
pub(crate) fn executable_scope(command: &str) -> Option<String> {
    let chars: Vec<char> = command.chars().collect();
    let tokens = shell_tokens(&chars)?;
    if tokens.is_empty() {
        return None;
    }
    let mut index = 0usize;
    while index < tokens.len() {
        while index < tokens.len() && tokens[index].assignment {
            index += 1;
        }
        if index == tokens.len() || tokens[index].separator {
            return None;
        }
        if tokens[index].text != "cd" {
            break;
        }
        let mut separator = index + 1;
        while separator < tokens.len() && !tokens[separator].separator {
            separator += 1;
        }
        if separator == tokens.len() {
            return Some("cd".to_string());
        }
        let mut directory = index + 1;
        if directory < separator
            && ["/d", "--", "-P", "-L"].contains(&tokens[directory].text.as_str())
        {
            directory += 1;
        }
        if directory + 1 != separator {
            return None;
        }
        let text = &tokens[directory].text;
        if text.trim().is_empty() || (text.starts_with('-') && text != "-") {
            return None;
        }
        index = separator + 1;
    }
    // Other command chains/pipelines cannot be attributed to a single executable.
    if tokens[index..].iter().any(|token| token.separator) {
        return None;
    }
    while index < tokens.len() {
        let executable = executable_basename(&tokens[index].text)?;
        if !["env", "command", "exec"].contains(&executable.as_str()) {
            return Some(executable);
        }
        index = skip_launcher(&tokens, index + 1, &executable)?;
    }
    None
}

/// Advances past the options of a launcher (`env`/`command`/`exec`); `None` when an option
/// argument may hold data that must not be exposed as scope, or the launcher has no target.
fn skip_launcher(tokens: &[ShellToken], mut index: usize, launcher: &str) -> Option<usize> {
    let mut options = true;
    while index < tokens.len() {
        let text = tokens[index].text.as_str();
        if launcher == "env" && is_assignment(text) {
            // env options precede assignments; after an assignment, a leading '-' is
            // the executable, not an option whose argument may be exposed as scope.
            options = false;
            index += 1;
        } else if options && text == "--" {
            options = false;
            index += 1;
        } else if options
            && ((launcher == "env" && ["-i", "--ignore-environment"].contains(&text))
                || (launcher == "command" && text == "-p")
                || (launcher == "exec" && ["-c", "-l"].contains(&text)))
        {
            index += 1;
        } else if options
            && ((launcher == "env" && ["-u", "--unset"].contains(&text))
                || (launcher == "exec" && text == "-a"))
        {
            if index + 1 >= tokens.len() || tokens[index + 1].text.is_empty() {
                return None;
            }
            index += 2;
        } else if options
            && launcher == "env"
            && ((text.starts_with("-u") && text.len() > 2)
                || (text.starts_with("--unset=") && text.len() > 8))
        {
            index += 1;
        } else {
            return if text.starts_with('-') {
                None
            } else {
                Some(index)
            };
        }
    }
    Some(index)
}

/// Reduces a token to its executable basename, rejecting shell words that are not executable
/// names (keywords, expansions, assignments-like text).
fn executable_basename(token: &str) -> Option<String> {
    const REJECTED_WORDS: [&str; 16] = [
        "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
        "function", "select", "time", "!",
    ];
    if token.trim().is_empty()
        || token.starts_with('-')
        || token.chars().any(|c| "=$`*?[]{}%!".contains(c))
        || REJECTED_WORDS.contains(&token)
    {
        return None;
    }
    let chars: Vec<char> = token.chars().collect();
    let slash = chars
        .iter()
        .rposition(|c| *c == '/' || *c == '\\')
        .map_or(0, |position| position + 1);
    let base: String = chars[slash..].iter().collect();
    if base.trim().is_empty() {
        None
    } else {
        Some(base)
    }
}

fn is_assignment(token: &str) -> bool {
    let Some(equals) = token.find('=') else {
        return false;
    };
    if equals == 0 {
        return false;
    }
    let name = &token[..equals];
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct ShellToken {
    text: String,
    separator: bool,
    assignment: bool,
}

/// Best-effort shell tokenizer kept deliberately conservative: any syntax that could hide the
/// real executable (redirection, subshell, expansion, multi-line input, unpaired quotes) yields
/// `None`, so no argument is ever exposed as the error scope.
fn shell_tokens(command: &[char]) -> Option<Vec<ShellToken>> {
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < command.len() {
        let c = command[index];
        if c == '\n' || c == '\r' {
            return None;
        }
        if c.is_whitespace() {
            index += 1;
            continue;
        }
        if c == ';' || (c == '&' && command.get(index + 1) == Some(&'&')) {
            let separator = if c == ';' { ';' } else { '&' };
            tokens.push(ShellToken {
                text: if separator == ';' {
                    ";".to_string()
                } else {
                    "&&".to_string()
                },
                separator: true,
                assignment: false,
            });
            index += if separator == ';' { 1 } else { 2 };
            continue;
        }
        let start = index;
        let mut quote: Option<char> = None;
        let mut text = String::new();
        while index < command.len() {
            let c = command[index];
            if quote.is_none() && (c.is_whitespace() || c == ';' || c == '&') {
                break;
            }
            if (c == '\'' || c == '"') && (quote.is_none() || quote == Some(c)) {
                quote = if quote.is_none() { Some(c) } else { None };
                index += 1;
                continue;
            }
            if c == '\\' && quote != Some('\'') && index + 1 < command.len() {
                let next = command[index + 1];
                if (quote.is_none() && (next == '\'' || next == '"' || next.is_whitespace()))
                    || (quote == Some('"') && next == '"')
                {
                    text.push(next);
                    index += 2;
                    continue;
                }
            }
            if (quote.is_none() && "|&<>(){}#".contains(c))
                || (quote != Some('\'') && (c == '$' || c == '`'))
            {
                return None;
            }
            text.push(c);
            index += 1;
        }
        if quote.is_some() || index == start {
            return None;
        }
        let raw: String = command[start..index].iter().collect();
        tokens.push(ShellToken {
            text,
            separator: false,
            assignment: is_assignment(&raw),
        });
    }
    Some(tokens)
}

/// Replaces NUL bytes with `U+FFFD`.
///
/// Only the model-facing text is rewritten; the store's refusal of `U+0000` stays as it is (a
/// durable record must never be silently rewritten). Borrowed when the output has no NUL, so
/// the common case costs nothing.
fn without_nul(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', "\u{FFFD}"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Default command timeout in seconds, mirroring Java `ShellExecuteTool`.
const DEFAULT_TIMEOUT_SECONDS: u32 = 30;

/// Reads the `background` flag.
///
/// A background command outlives the turn that started it, so it must not be cut by the 30
/// second default: it gets the same ceiling as an explicit `timeout`.
fn background_arg(args: &JsonMap) -> bool {
    args.get("background")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Longest single command this tool accepts.
///
/// A command past this budget used to be accepted (`timeout: 1200`) but was silently cut at
/// core's 300s tool-execution ceiling, so the model believed it had hours of headroom that
/// never existed. The host now offloads slow tool calls to the background instead
/// (`AsyncToolMiddleware`), which needs a bounded ceiling on the command itself.
const MAX_TIMEOUT_SECONDS: u32 = 1800;

/// The one rejection message, so the model learns both bounds.
fn invalid_timeout_message() -> String {
    format!("timeout must be a positive number of seconds no greater than {MAX_TIMEOUT_SECONDS}.")
}

/// Reads the `timeout` argument, rejecting unsupported values before execution.
///
/// Mirrors Java: a non-positive timeout used to be silently replaced by the default, which made
/// an explicit `timeout: 0` look like a 30 second run. It is now an error the model can fix.
fn timeout_arg(args: &JsonMap, background: bool) -> std::result::Result<u32, String> {
    match args.get("timeout") {
        None | Some(serde_json::Value::Null) => Ok(if background {
            MAX_TIMEOUT_SECONDS
        } else {
            DEFAULT_TIMEOUT_SECONDS
        }),
        Some(value) => match value.as_u64() {
            Some(seconds) if (1..=MAX_TIMEOUT_SECONDS as u64).contains(&seconds) => {
                Ok(seconds as u32)
            }
            _ => Err(invalid_timeout_message()),
        },
    }
}

/// Prefixes `command` with a `cd` into `working_directory`.
pub fn command_with_working_directory(working_directory: &str, command: &str) -> String {
    if cfg!(windows) {
        // 执行器是 pwsh（见 filesystem/sandbox.rs build_windows_command），不能用 cmd 的 `cd /d` 语法。
        // pwsh 中 `cd /d "path"` 会被解析为 `Set-Location /d <path>` 而报 "A positional parameter cannot be found"。
        // 改用 pwsh 原生 `Set-Location -LiteralPath`，并用 `;` 分隔（pwsh 7 虽支持 `&&`，但 `;` 更稳妥）。
        format!(
            "Set-Location -LiteralPath '{}' ; {}",
            working_directory.replace('\'', "''"),
            command
        )
    } else {
        format!(
            "cd '{}' && {}",
            working_directory.replace('\'', "'\\\\''"),
            command
        )
    }
}

#[async_trait]
impl Tool for ShellExecuteTool {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        // Windows 下命令由 PowerShell (pwsh) 执行（见 filesystem/sandbox.rs build_windows_command），
        // 而 pwsh 把 `$` 当变量/插值前缀：未定义的 `$5`/`$1` 会展开为空串而“消失”。
        // 把该语义提示写进 description，避免模型按 cmd/bash 直觉写命令导致 `$` 被吞。
        // 同理：pwsh 不为原生 exe 展开通配符（Linux bash 会先展开），而 rg 的路径位置参数本身
        // 也不做 glob，于是 `rg pat src/*.rs` 会把 `*.rs` 当字面路径 → `os error 123`。
        if cfg!(windows) {
            "Execute a shell command and return combined output + exit code. Use for git, npm, build, test, and other terminal operations. If a dedicated tool exists (e.g., read_file, write_file), you MUST use it instead of shell commands. Note: on Windows the command runs in PowerShell (pwsh), not cmd or bash. PowerShell treats `$` as a variable/interpolation prefix, so an unquoted or double-quoted `$` is expanded and silently eaten (e.g. `echo price is $5` prints `price is `; `awk {print $1}` loses `$1`). Always wrap any literal `$` in SINGLE quotes: `echo 'price is $5'`, `awk '{print $1}'`, `git log --format='%h %s'`. Single quotes keep text verbatim in pwsh; the same applies to other PowerShell metacharacters such as backtick (escape char), `@(...)` (array splat) and `#` (comment). PowerShell also does NOT expand wildcards for native executables, and rg never globs its path arguments, so `rg pat src/*.rs` passes *.rs literally and fails with 'os error 123'. Put file filters in the tool's own flag instead: `rg <pattern> <dir> -g '*.rs'`, and a -g glob containing / must be cwd-relative (`rg -g 'crates/x/src/*.rs' .`). For plain content/file search prefer the grep_files and glob_files tools over shell rg."
        } else {
            "Execute a shell command and return combined output + exit code. Use for git, npm, build, test, and other terminal operations. If a dedicated tool exists (e.g., read_file, write_file), you MUST use it instead of shell commands."
        }
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to execute"},
                "title": {"type": "string", "description": "Required. A short human-readable title for this command, shown on the tool card in the UI\ninstead of the raw command. Aim for 1-5 words and at most 40 characters, e.g.\n'Run workspace tests', 'Install npm dependencies', 'Check git status'.\nWrite an intent-level summary in plain language (match the user's language);\ndo not paste the command or its arguments, and do not just repeat the tool name."},
                "working_directory": {"type": "string", "description": "Working directory (relative to workspace root, optional)"},
                "timeout": {"type": "integer", "description": "Positive timeout in seconds (default: 30, max: 1800). Values outside that range are rejected before execution."}
            },
            "required": ["command", "title"]
        })
    }

    async fn call(&self, args: JsonMap, _ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        let mut rt = runtime_context(&_ctx.runtime);
        // The sandbox registers the child process under this id so a client cancel can
        // kill it and its output can be streamed back.
        if let Some(call) = _ctx.tool_call.as_ref() {
            rt.set_extension(TOOL_CALL_ID_CONTEXT_KEY, call.id.clone());
        }
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                agentscope_core::Error::Tool("Missing string argument: command".into())
            })?;
        if let Some(error) = reject_omitted_arg_placeholder(
            &command,
            self.truncate_args.as_ref(),
            Self::NAME,
            "command",
            None,
            "Reissue the call with the complete shell command or split the work into smaller steps.",
        ) {
            return Ok(error);
        }
        if is_dangerous_command(&command) {
            return Ok(ToolResultBlock::error(
                "Command contains a dangerous fragment (e.g. 'rm -rf', 'dd', 'mkfs', 'chmod 777', 'kill -9'). Refuse to execute without explicit approval.",
            ));
        }
        let wd = opt_str_arg(&args, "working_directory");
        let background = background_arg(&args);
        let timeout = match timeout_arg(&args, background) {
            Ok(seconds) => seconds,
            Err(message) => return Ok(ToolResultBlock::error(message)),
        };

        let effective_command = if let Some(wd) = wd {
            let wd = wd.trim();
            if wd.is_empty() {
                command.clone()
            } else if wd.starts_with('/') || wd.starts_with('~') || wd.contains("..") {
                return Ok(ToolResultBlock::error(
                    "working_directory must be a relative path within the workspace (absolute paths, '~', and '..' are not allowed).",
                ));
            } else {
                command_with_working_directory(wd, &command)
            }
        } else {
            command.clone()
        };

        let started = std::time::Instant::now();
        tracing::info!(
            command = %effective_command,
            timeout_s = timeout,
            "shell execute start"
        );
        let result = self.sandbox.execute(&rt, &effective_command, timeout).await;
        tracing::info!(
            command = %effective_command,
            elapsed_ms = started.elapsed().as_millis() as u64,
            ok = result.is_ok(),
            "shell execute done"
        );
        let result = result?;
        let mut block = format_execute_output(
            result.exit_code,
            &result.output,
            result.truncated,
            result.timed_out(),
            result.cancelled(),
            &command,
            &self.compact,
        );
        if result.cancelled() {
            // v1 has no cancelled status: the protocol layer reads this flag to report
            // `cancelled` instead of `failed`.
            block
                .metadata
                .insert("cancelled".to_string(), serde_json::Value::Bool(true));
        }
        Ok(block)
    }
}

#[cfg(test)]
mod tests {
    use super::{command_with_working_directory, format_execute_output, timeout_arg};
    use crate::tool::CompactConfig;

    #[test]
    fn windows_uses_pwsh_syntax() {
        let s = command_with_working_directory("src/foo bar", "git status");
        if cfg!(windows) {
            assert!(s.starts_with("Set-Location -LiteralPath '"));
            assert!(s.contains("src/foo bar"));
            assert!(s.ends_with(" ; git status"));
            assert!(!s.contains("cd /d"));
        } else {
            assert!(s.starts_with("cd '"));
            assert!(s.ends_with(" && git status"));
        }
    }

    #[test]
    fn windows_escapes_single_quote() {
        let s = command_with_working_directory("a'b", "echo hi");
        if cfg!(windows) {
            assert!(s.contains("'a''b'"));
        } else {
            assert!(s.contains("a'\\''b"));
        }
    }

    fn grep_like_output() -> String {
        let mut out = String::new();
        for line in [25usize, 65, 122, 298, 310, 402, 455] {
            out.push_str(&format!(
                "crates/agentscope-harness/src/agent/session/storage.rs:{line}:    fn temp_dir(tag: &str) -> std::path::PathBuf {{\n"
            ));
        }
        out.trim_end().to_string()
    }

    #[test]
    fn nul_bytes_in_output_are_replaced() {
        // `cat` on a binary file yields NUL inside otherwise valid UTF-8, which
        // `String::from_utf8_lossy` keeps; the durable session record cannot store `U+0000`, so
        // the tool result must not carry it.
        let block = format_execute_output(
            Some(0),
            "before\u{0}after\n",
            false,
            false,
            false,
            "cat logo.png",
            &CompactConfig::default(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert!(!text.contains('\u{0}'), "{text:?}");
        assert!(text.contains("before\u{FFFD}after"), "{text:?}");
    }

    #[test]
    fn execute_output_is_compacted_and_counted() {
        let block = format_execute_output(
            Some(0),
            &grep_like_output(),
            false,
            false,
            false,
            "rg hit src",
            &CompactConfig::default(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.starts_with("Exit code: 0\n\n[paths grouped"));
        assert!(text.contains("\ncrates/agentscope-harness/src/agent/session/storage.rs\n25:"));
        assert_eq!(
            block.metadata.get("agentscope.output_compact.hoistedFiles"),
            Some(&serde_json::Value::from(1u64))
        );
        assert_eq!(
            block.metadata.get("agentscope.output_compact.hoistedLines"),
            Some(&serde_json::Value::from(7u64))
        );
    }

    #[test]
    fn execute_output_compaction_can_be_switched_off() {
        let raw = grep_like_output();
        let block = format_execute_output(
            Some(0),
            &raw,
            false,
            false,
            false,
            "rg hit src",
            &CompactConfig::disabled(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, format!("Exit code: 0\n\n{raw}"));
        // No compaction counters; the producer execution details are the only attribute.
        assert_eq!(block.metadata.len(), 1);
        assert!(block
            .metadata
            .contains_key(agentscope_core::message::ToolResultBlock::METADATA_EXECUTION_DETAILS));
    }

    #[test]
    fn powershell_select_string_output_is_compacted() {
        // The obvious Windows search command produces a `> ` / `  ` gutter in front of
        // every `path:line:text`; the path still repeats, so it must be hoisted.
        let path = r"crates\agentscope-harness\src\tool\grep_options.rs";
        let raw = [
            format!("  {path}:108:"),
            format!("> {path}:109:pub(crate) fn format_matches("),
            format!("  {path}:110:    let text = match mode {{"),
            format!("  {path}:111:        \"count\" => {{"),
        ]
        .join("\n");
        let block = format_execute_output(
            Some(0),
            &raw,
            false,
            false,
            false,
            "Select-String pattern",
            &CompactConfig::default(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            text.starts_with(&format!(
                "Exit code: 0\n\n[paths grouped; N:<text> = line N of the path above]\n{path}\n  108:\n> 109:pub(crate) fn format_matches("
            )),
            "{text}"
        );
        assert_eq!(
            block.metadata.get("agentscope.output_compact.hoistedLines"),
            Some(&serde_json::Value::from(4u64))
        );
    }

    #[test]
    fn plain_command_output_is_untouched() {
        let block = format_execute_output(
            Some(0),
            "hello\nworld",
            false,
            false,
            false,
            "echo hello",
            &CompactConfig::default(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "Exit code: 0\n\nhello\nworld");
        // No compaction counters; the producer execution details are the only attribute.
        assert_eq!(block.metadata.len(), 1);
        assert!(block
            .metadata
            .contains_key(agentscope_core::message::ToolResultBlock::METADATA_EXECUTION_DETAILS));
    }

    #[test]
    fn a_successful_run_carries_shell_execution_details() {
        use agentscope_core::message::{ToolExecutionDetails, ToolExecutionOutcome};

        let block = format_execute_output(
            Some(0),
            "hello",
            false,
            false,
            false,
            "echo hello",
            &CompactConfig::disabled(),
        );
        let details = block.execution_details().expect("shell execution details");
        assert_eq!(details.kind, "shell");
        assert_eq!(details.outcome, ToolExecutionOutcome::Succeeded);
        assert_eq!(details.exit_code, Some(0));
        assert!(!details.output_truncated);

        // The attribute round-trips, so the observation side reads the same facts.
        let raw = block
            .metadata
            .get(agentscope_core::message::ToolResultBlock::METADATA_EXECUTION_DETAILS)
            .expect("the wire attribute");
        let decoded: ToolExecutionDetails = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(decoded, details);
    }

    #[test]
    fn a_nonzero_exit_code_is_a_failed_execution() {
        use agentscope_core::message::ToolExecutionOutcome;

        let block = format_execute_output(
            Some(2),
            "boom",
            true,
            false,
            false,
            "test",
            &CompactConfig::disabled(),
        );
        let details = block.execution_details().expect("shell execution details");
        assert_eq!(details.kind, "shell");
        assert_eq!(details.outcome, ToolExecutionOutcome::Failed);
        assert_eq!(details.exit_code, Some(2));
        assert!(details.output_truncated);
    }

    #[test]
    fn truncation_notice_lands_after_the_compacted_body() {
        let block = format_execute_output(
            Some(1),
            &grep_like_output(),
            true,
            false,
            false,
            "rg hit src",
            &CompactConfig::default(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.starts_with("Exit code: 1\n\n[paths grouped"));
        assert!(text.ends_with("\n(output was truncated)"));
    }

    #[test]
    fn a_confirmed_timeout_is_reported_to_the_model() {
        use agentscope_core::message::ToolExecutionOutcome;

        let block = format_execute_output(
            Some(124),
            "Command timed out after 1 seconds.",
            true,
            true,
            false,
            "sleep 60",
            &CompactConfig::disabled(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            text.starts_with("Exit code: 124\nTimed out: true\n\n"),
            "{text}"
        );
        assert!(
            text.contains("Command timed out after 1 seconds."),
            "{text}"
        );
        // A timeout already explains the missing output; a second notice only adds noise.
        assert!(!text.contains("output was truncated"), "{text}");

        let details = block.execution_details().expect("shell execution details");
        assert_eq!(details.outcome, ToolExecutionOutcome::Failed);
        assert_eq!(details.exit_code, Some(124));
        // Java `exposesConfirmedTimeoutToTheModel`: the failure is classified as a timeout
        // whose scope is the executable, retriable, and the result state is an explicit error.
        use agentscope_core::message::{ToolErrorKind, ToolErrorMetadata, ToolResultState};
        assert_eq!(block.final_state(), ToolResultState::Error);
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_KIND),
            Some(&serde_json::json!(ToolErrorKind::Timeout.as_str()))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_SCOPE),
            Some(&serde_json::json!("sleep"))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::RETRIABLE),
            Some(&serde_json::json!(true))
        );
    }

    #[test]
    fn a_missing_exit_code_is_not_success_and_reports_an_unknown_outcome() {
        use agentscope_core::message::{
            ToolErrorKind, ToolErrorMetadata, ToolExecutionOutcome, ToolResultState,
        };

        let block = format_execute_output(
            None,
            "unknown",
            false,
            false,
            false,
            "test",
            &CompactConfig::disabled(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        // Java `missingExitCodeIsNotSuccess`: the nullable exit code renders as `null`.
        assert_eq!(text, "Exit code: null\n\nunknown");
        assert_eq!(block.final_state(), ToolResultState::Error);
        let details = block.execution_details().expect("shell execution details");
        assert_eq!(details.kind, "shell");
        assert_eq!(details.outcome, ToolExecutionOutcome::Unknown);
        assert_eq!(details.exit_code, None);
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_KIND),
            Some(&serde_json::json!(ToolErrorKind::InternalError.as_str()))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_SCOPE),
            Some(&serde_json::json!("test"))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::RETRIABLE),
            Some(&serde_json::json!(false))
        );
    }

    #[test]
    fn a_nonzero_exit_classifies_the_failure_as_command_failed() {
        use agentscope_core::message::{
            ToolErrorKind, ToolErrorMetadata, ToolExecutionOutcome, ToolResultState,
        };

        let block = format_execute_output(
            Some(2),
            "failed",
            true,
            false,
            false,
            "test",
            &CompactConfig::disabled(),
        );
        // Java `preservesFailureAndTruncationAsFacts`.
        assert_eq!(block.final_state(), ToolResultState::Error);
        let details = block.execution_details().expect("shell execution details");
        assert_eq!(details.outcome, ToolExecutionOutcome::Failed);
        assert_eq!(details.exit_code, Some(2));
        assert!(details.output_truncated);
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_KIND),
            Some(&serde_json::json!(ToolErrorKind::CommandFailed.as_str()))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_SCOPE),
            Some(&serde_json::json!("test"))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::RETRIABLE),
            Some(&serde_json::json!(false))
        );
    }

    #[test]
    fn a_timed_out_run_is_not_success_even_when_the_runtime_reported_exit_zero() {
        use agentscope_core::message::{ToolErrorKind, ToolErrorMetadata, ToolResultState};

        // Java `executeResponseThreeAndFourArgumentConstructorsRemainCompatible`.
        let block = format_execute_output(
            Some(0),
            "partial",
            false,
            true,
            false,
            "python script.py",
            &CompactConfig::disabled(),
        );
        let text = block
            .output
            .iter()
            .filter_map(|b| match b {
                agentscope_core::message::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            text.starts_with("Exit code: 0\nTimed out: true\n"),
            "{text}"
        );
        assert_eq!(block.final_state(), ToolResultState::Error);
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_KIND),
            Some(&serde_json::json!(ToolErrorKind::Timeout.as_str()))
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_SCOPE),
            Some(&serde_json::json!("python"))
        );
    }

    #[test]
    fn exit_zero_with_traceback_output_is_an_explicit_success() {
        use agentscope_core::message::{ToolErrorMetadata, ToolExecutionOutcome, ToolResultState};

        // Java `exitZeroWithTracebackIsStillSuccess`.
        let block = format_execute_output(
            Some(0),
            "Traceback (most recent call last):\nValueError: demonstration",
            false,
            false,
            false,
            "python example.py",
            &CompactConfig::disabled(),
        );
        assert_eq!(block.final_state(), ToolResultState::Success);
        let details = block.execution_details().expect("shell execution details");
        assert_eq!(details.outcome, ToolExecutionOutcome::Succeeded);
        assert_eq!(details.exit_code, Some(0));
        assert!(block.metadata.get(ToolErrorMetadata::ERROR_KIND).is_none());
        assert!(block.metadata.get(ToolErrorMetadata::RETRIABLE).is_none());
    }

    #[test]
    fn failure_scope_recognizes_simple_prefixes_without_including_arguments() {
        use agentscope_core::message::{ToolErrorKind, ToolErrorMetadata};

        // Java `ShellExecuteToolTest.executableScopes` parameter table.
        let cases: [(&str, &str); 21] = [
            ("git status --token secret", "git"),
            ("/usr/bin/git status", "git"),
            (
                "\"/opt/tools with spaces/my executable\" --token secret",
                "my executable",
            ),
            ("'C:\\Program Files\\Git\\bin\\git.exe' status", "git.exe"),
            (
                "\"C:\\Program Files\\Python\\python.exe\" script.py",
                "python.exe",
            ),
            ("/opt/my\\ tools/git status", "git"),
            ("cd 'project dir' && git diff", "git"),
            ("cd project; python -m pytest", "python"),
            ("cd /d \"C:\\work dir\" && git status", "git"),
            ("cd -- project && cd nested; command -p git diff", "git"),
            ("cd 'a; b && c' && git status", "git"),
            ("cd 'a'\\''b' && git status", "git"),
            ("VAR=x MODE='secret value' /usr/bin/python -V", "python"),
            ("env KEY=value python script.py", "python"),
            ("env -u HOME -i -- TOKEN='top secret' git status", "git"),
            (
                "/usr/bin/env --unset=HOME -uPATH VAR=x command -- git status",
                "git",
            ),
            ("command -p -- /bin/git diff", "git"),
            ("exec -- /bin/python -V", "python"),
            ("exec -a 'do not leak me' -c /bin/python -V", "python"),
            ("env -i command -p exec -- /usr/bin/git status", "git"),
            ("cd", "cd"),
        ];
        for (command, expected) in cases {
            assert_eq!(
                super::executable_scope(command).as_deref(),
                Some(expected),
                "{command}"
            );
            let block = format_execute_output(
                Some(1),
                "failed",
                false,
                false,
                false,
                command,
                &CompactConfig::disabled(),
            );
            assert_eq!(
                block.metadata.get(ToolErrorMetadata::ERROR_KIND),
                Some(&serde_json::json!(ToolErrorKind::CommandFailed.as_str())),
                "{command}"
            );
            assert_eq!(
                block.metadata.get(ToolErrorMetadata::ERROR_SCOPE),
                Some(&serde_json::json!(expected)),
                "{command}"
            );
        }
    }

    #[test]
    fn env_options_after_assignments_do_not_expose_arguments_in_failure_metadata() {
        use agentscope_core::message::ToolErrorMetadata;

        assert_eq!(super::executable_scope("env X=1 -u HOME secret"), None);
        let block = format_execute_output(
            Some(127),
            "failed",
            false,
            false,
            false,
            "env X=1 -u HOME secret",
            &CompactConfig::disabled(),
        );
        assert_eq!(
            block.metadata.get(ToolErrorMetadata::ERROR_KIND),
            Some(&serde_json::json!("command_failed"))
        );
        assert!(block.metadata.get(ToolErrorMetadata::ERROR_SCOPE).is_none());
        assert!(!block
            .metadata
            .values()
            .any(|value| value.as_str() == Some("secret")));
    }

    #[test]
    fn failure_scope_is_none_for_ambiguous_or_unsupported_syntax() {
        // Java `ShellExecuteToolTest.ambiguousCommands` parameter table.
        let commands: [&str; 25] = [
            "",
            "  ",
            "VAR=secret",
            "\"VAR=secret\" git",
            "env VAR=secret",
            "env X=1 -u HOME secret",
            "env -u",
            "env -u HOME",
            "env --unknown secret git",
            "env -S 'git status'",
            "command -v git",
            "exec -a",
            "cd dir &&",
            "cd one two && git",
            "cd -X && git",
            "cd dir || git",
            "git status && python script.py",
            "git status | tee output.txt",
            "if true; then git; fi",
            "$(executable) --token secret",
            "$EXECUTABLE --token secret",
            "%EXECUTABLE% --token secret",
            "'unterminated executable",
            "git status\npython script.py",
            "git status; python script.py",
        ];
        for command in commands {
            assert_eq!(super::executable_scope(command), None, "{command}");
        }
    }

    async fn call_execute(
        tool: &super::ShellExecuteTool,
        command: &str,
    ) -> agentscope_core::message::ToolResultBlock {
        use agentscope_core::tool::Tool;

        let mut args = agentscope_core::message::JsonMap::new();
        args.insert("command".to_string(), serde_json::json!(command));
        args.insert("title".to_string(), serde_json::json!("run a command"));
        tool.call(args, agentscope_core::tool::ToolExecutionContext::default())
            .await
            .expect("the guard answers with an error block, not a transport error")
    }

    fn temp_sandbox(
        tag: &str,
    ) -> (
        std::path::PathBuf,
        std::sync::Arc<dyn crate::filesystem::SandboxFilesystem>,
    ) {
        use crate::filesystem::{Filesystem, LocalFilesystem, SandboxBackedFilesystem};

        let dir =
            std::env::temp_dir().join(format!("asr_shell_guard_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sandbox: std::sync::Arc<dyn crate::filesystem::SandboxFilesystem> =
            std::sync::Arc::new(SandboxBackedFilesystem::new(
                std::sync::Arc::new(LocalFilesystem::sandboxed(&dir))
                    as std::sync::Arc<dyn Filesystem>,
                dir.clone(),
            ));
        (dir, sandbox)
    }

    #[tokio::test]
    async fn execute_refuses_a_history_omission_sentinel_without_running_the_sandbox() {
        use crate::agent::memory::compaction::TruncateArgsConfig;
        use agentscope_core::message::ToolResultState;

        let (dir, sandbox) = temp_sandbox("sentinel");
        let marker = dir.join("should_not_exist.txt");
        let command = format!(
            "echo {} > {}",
            TruncateArgsConfig::OMITTED_ARG_SENTINEL,
            marker.display()
        );
        let tool = super::ShellExecuteTool::new(sandbox)
            .with_truncate_args(Some(TruncateArgsConfig::default()));
        let result = call_execute(&tool, &command).await;

        assert_eq!(result.final_state(), ToolResultState::Error);
        let text = result.text_content();
        assert!(text.contains("Refusing to execute 'execute'"), "{text}");
        assert!(text.contains("parameter 'command'"), "{text}");
        assert!(
            text.contains("history compaction omission placeholder"),
            "{text}"
        );
        assert!(!marker.exists(), "the guard must run before the sandbox");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn execute_refuses_a_configured_custom_omission_marker() {
        use crate::agent::memory::compaction::TruncateArgsConfig;
        use agentscope_core::message::ToolResultState;

        let (dir, sandbox) = temp_sandbox("custom");
        let config = TruncateArgsConfig::builder()
            .truncation_text("[custom-history-note-that-is-long-enough]")
            .build();
        let tool = super::ShellExecuteTool::new(sandbox).with_truncate_args(Some(config));
        let result = call_execute(&tool, "echo [custom-history-note-that-is-long-enough]").await;

        assert_eq!(result.final_state(), ToolResultState::Error);
        assert!(result
            .text_content()
            .contains("history compaction omission placeholder"));

        // A guard configured with a custom marker still lets ordinary commands through to the
        // regular validation: a dangerous command is refused by the dangerous-fragment check,
        // not by the omission guard, and the sandbox is never reached.
        let result = call_execute(&tool, "rm -rf /tmp/whatever").await;
        assert_eq!(result.final_state(), ToolResultState::Error);
        let text = result.text_content();
        assert!(text.contains("dangerous fragment"), "{text}");
        assert!(!text.contains("omission placeholder"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_arguments_must_be_positive_and_bounded() {
        use agentscope_core::message::JsonMap;

        let args = |value: Option<serde_json::Value>| {
            let mut map = JsonMap::new();
            if let Some(value) = value {
                map.insert("timeout".to_string(), value);
            }
            map
        };

        assert_eq!(timeout_arg(&args(None), false).unwrap(), 30);
        // A background command outlives the turn, so the 30s default would cut it.
        assert_eq!(timeout_arg(&args(None), true).unwrap(), 1800);
        assert_eq!(
            timeout_arg(&args(Some(serde_json::json!(90))), false).unwrap(),
            90
        );
        // An explicit timeout wins in background mode too.
        assert_eq!(
            timeout_arg(&args(Some(serde_json::json!(90))), true).unwrap(),
            90
        );
        // The longest accepted budget is the host's background-offload ceiling.
        assert_eq!(
            timeout_arg(&args(Some(serde_json::json!(1800))), false).unwrap(),
            1800
        );
        for rejected in [
            serde_json::json!(0),
            serde_json::json!(-1),
            // Above the ceiling the old code accepted the value and core cut the run short.
            serde_json::json!(1801),
            serde_json::json!(12000),
        ] {
            assert_eq!(
                timeout_arg(&args(Some(rejected)), false).unwrap_err(),
                "timeout must be a positive number of seconds no greater than 1800."
            );
        }
    }
}
