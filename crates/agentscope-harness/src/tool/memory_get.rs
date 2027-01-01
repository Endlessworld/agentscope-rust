//! `MemoryGetTool` — reads specific lines from a long-term memory file, mirroring
//! `io.agentscope.harness.agent.tool.MemoryGetTool`.
use std::sync::Arc;

use agentscope_core::error::Result;
use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext};
use async_trait::async_trait;

use crate::agent::workspace::WorkspaceManager;
use crate::filesystem::validate_path;

use super::runtime_from_ctx;

/// Reads specific lines from a memory file (`MEMORY.md` or `memory/*.md`).
///
/// Paths are workspace-relative and read through the configured filesystem, so the
/// tool works across Local, Sandbox and Store backends.
pub struct MemoryGetTool {
    workspace: Arc<WorkspaceManager>,
}

impl MemoryGetTool {
    pub fn new(workspace: Arc<WorkspaceManager>) -> Self {
        Self { workspace }
    }

    /// Registers the tool into a toolkit.
    pub fn register(toolkit: &agentscope_core::tool::Toolkit, workspace: Arc<WorkspaceManager>) {
        toolkit.register_tool(Arc::new(Self::new(workspace)));
    }
}

fn int_arg(args: &JsonMap, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| v.as_i64())
}

#[async_trait]
impl Tool for MemoryGetTool {
    fn name(&self) -> &str {
        "memory_get"
    }

    fn description(&self) -> &str {
        "Read specific lines from a memory file. Use after memory_search to pull full \
         context around matched lines. Path is relative to the caller's memory namespace. \
         Follow returned continuation parameters. For a long line, use startLine=endLine and \
         charOffset to read consecutive segments."
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Relative path to the memory file (e.g., MEMORY.md or memory/2026-04-01.md)"},
                "startLine": {"type": "integer", "description": "Start line number (1-based, inclusive)"},
                "endLine": {"type": "integer", "description": "End line number (1-based, inclusive)"},
                "charOffset": {"type": "integer", "description": "Optional zero-based Unicode codepoint offset; only valid when startLine=endLine. Returns at most 2000 codepoints with nextCharOffset when more remain."}
            },
            "required": ["path", "startLine", "endLine"]
        })
    }

    async fn call(&self, args: JsonMap, ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        use agentscope_core::message::{ToolErrorKind, ToolResultBlock as Rb};

        let path = match args.get("path").and_then(|v| v.as_str()) {
            Some(p) if !p.trim().is_empty() => p.to_string(),
            _ => {
                return Ok(Rb::error("path is required")
                    .with_error_kind(ToolErrorKind::InvalidArgument, None))
            }
        };
        let start_line = int_arg(&args, "startLine").unwrap_or(0);
        let end_line = int_arg(&args, "endLine").unwrap_or(0);
        let char_offset = int_arg(&args, "charOffset");

        // Reject `..` traversal with the workspace manager's own rule: normalize separators and
        // strip leading whitespace/slashes first, so `  ../x` cannot smuggle the segment past
        // the check (its leading spaces survive a plain `validate_path`).
        let safe_path = path.replace('\\', "/");
        let safe_path = safe_path.trim_start().trim_start_matches('/').to_string();
        if validate_path(&safe_path).is_err() {
            return Ok(Rb::error(format!(
                "path must be a relative path inside the memory namespace (no leading '/' or \
                 '..' segments): {path}"
            ))
            .with_error_kind(ToolErrorKind::PermissionDenied, Some(path.trim())));
        }
        let path = safe_path;

        // The caller's identity drives the runtime-data namespace; a hand-built
        // `RuntimeContext::default()` resolved every path on the shared root.
        let rc = runtime_from_ctx(&ctx);
        let text = self.workspace.read_memory_file_utf8(&rc, &path).await;
        if text.trim().is_empty() {
            return Ok(Rb::error(format!(
                "Memory file not found or empty: {path}. Paths are relative to your memory \
                 namespace; use memory_search to locate the content, or read MEMORY.md."
            ))
            .with_error_kind(ToolErrorKind::NotFound, Some(&path)));
        }

        let lines: Vec<&str> = text.split('\n').collect();
        if start_line < 1 {
            return Ok(Rb::error(format!(
                "startLine must be >= 1 (1-based); got {start_line}."
            ))
            .with_error_kind(ToolErrorKind::InvalidArgument, Some(&path)));
        }
        if end_line < start_line {
            return Ok(Rb::error(format!(
                "endLine ({end_line}) must be >= startLine ({start_line}); memory_get uses \
                 1-based inclusive line numbers."
            ))
            .with_error_kind(ToolErrorKind::InvalidArgument, Some(&path)));
        }
        let start = (start_line - 1) as usize;
        let end = (end_line as usize).min(lines.len());
        if start >= lines.len() {
            return Ok(Rb::error(format!(
                "startLine {start_line} exceeds file length {}; retry with startLine <= {}.",
                lines.len(),
                lines.len()
            ))
            .with_error_kind(ToolErrorKind::InvalidArgument, Some(&path)));
        }

        // A long line is only a preview; the caller pages through it with `charOffset` on a
        // single-line range. One line must never consume the whole result budget.
        if let Some(offset) = char_offset {
            let line = lines[start];
            let total = line.chars().count();
            if start_line != end_line || !(0..=total as i64).contains(&offset) {
                return Ok(Rb::error(format!(
                    "charOffset requires startLine=endLine and must be between 0 and {total} \
                     Unicode codepoints (inclusive)."
                ))
                .with_error_kind(ToolErrorKind::InvalidArgument, Some(&path)));
            }
            let offset = offset as usize;
            let next = (offset + MAX_LINE_CHARS).min(total);
            let segment: String = line.chars().skip(offset).take(next - offset).collect();
            let mut out = format!("{start_line}|{segment}\n");
            if next < total {
                out.push_str(&format!(
                    "[nextCharOffset={next}; continue memory_get with the same path and \
                     startLine={start_line} endLine={start_line} charOffset={next}.]"
                ));
            }
            return Ok(Rb::success(out));
        }

        let mut sb = String::new();
        let mut last_included = start_line - 1;
        let mut page_truncated = false;
        let mut saw_long_line = false;
        for i in start..end {
            let line = &lines[i];
            let long_line = line.chars().count() > MAX_LINE_CHARS;
            let entry = format!("{}|{}\n", i + 1, bounded_line(line));
            let trailer = if i + 1 < end {
                page_trailer(&path, start_line, (i + 1) as i64, end_line)
            } else {
                String::new()
            };
            let recovery = if saw_long_line || long_line {
                long_line_trailer()
            } else {
                String::new()
            };
            if sb.len() + entry.len() > MAX_OUTPUT_CHARS - TRAILER_RESERVE
                || sb.len() + entry.len() + trailer.len() + recovery.len() > MAX_OUTPUT_CHARS
            {
                page_truncated = true;
                break;
            }
            sb.push_str(&entry);
            saw_long_line |= long_line;
            last_included = (i + 1) as i64;
        }
        if page_truncated {
            sb.push_str(&page_trailer(&path, start_line, last_included, end_line));
        }
        if saw_long_line {
            sb.push_str(&long_line_trailer());
        }
        Ok(Rb::success(sb))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_line_keeps_both_ends() {
        let line = format!("{}{}", "a".repeat(3_000), "b".repeat(3_000));
        let bounded = bounded_line(&line);
        assert_eq!(bounded.chars().count(), MAX_LINE_CHARS);
        assert!(bounded.contains("[truncated]"));
        assert!(bounded.starts_with('a'));
        assert!(bounded.ends_with('b'));
    }

    #[test]
    fn a_trailer_never_crowds_out_the_page() {
        let long_path = "memory/".to_string() + &"x".repeat(TRAILER_RESERVE);
        let trailer = page_trailer(&long_path, 1, 2, 4);
        assert!(trailer.len() <= TRAILER_RESERVE, "{trailer}");
        assert!(trailer.contains("using the same path"), "{trailer}");
    }
}

/// Total result budget, aligned with the session-search tools (codex's 10,000-byte policy
/// plus a 20% serialization allowance).
const MAX_OUTPUT_CHARS: usize = 12_000;

/// Per-line cap: one long ledger line must not consume the whole page.
const MAX_LINE_CHARS: usize = 2_000;

/// Room reserved for the continuation trailer.
const TRAILER_RESERVE: usize = 400;

fn page_trailer(path: &str, start: i64, last: i64, end: i64) -> String {
    let with_path = page_trailer_text(path, start, last, end);
    // Do not let a long path crowd out data or exceed the trailer allowance.
    if with_path.len() <= TRAILER_RESERVE {
        with_path
    } else {
        page_trailer_text("using the same path", start, last, end)
    }
}

fn page_trailer_text(path: &str, start: i64, last: i64, end: i64) -> String {
    format!(
        "[Output truncated: showing lines {start}-{last} of the requested {start}-{end}. \
         Continue with memory_get {path} startLine={} endLine={end}.]",
        last + 1
    )
}

fn long_line_trailer() -> String {
    "[Long lines are previews only. Recover each with memory_get using the same path, \
     startLine=endLine set to its line number and charOffset=0; continue with nextCharOffset \
     until absent.]"
        .to_string()
}

/// Keeps the head and tail of an oversized line so both ends stay visible.
fn bounded_line(line: &str) -> String {
    let total = line.chars().count();
    if total <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let marker = " ... [truncated] ... ";
    let body = MAX_LINE_CHARS - marker.len();
    let head = body / 2;
    let tail = body - head;
    let head_end = line
        .char_indices()
        .nth(head)
        .map(|(idx, _)| idx)
        .unwrap_or(line.len());
    let tail_start = line
        .char_indices()
        .nth(total - tail)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    format!("{}{}{}", &line[..head_end], marker, &line[tail_start..])
}
