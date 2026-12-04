//! `compact_conversation` — the model's in-dialogue way to compress its own history.
//!
//! The tool is **schema only**: the rewrite belongs to
//! [`ContextPressureMiddleware`](crate::agent::middleware::ContextPressureMiddleware), which
//! sees the call in `on_acting`, rebuilds `AgentState::context` (fixed prefix + a safe recent
//! tail) and answers with a synthetic result. Letting the tool do the rewrite itself is not an
//! option: a tool never receives the mutable session state, and the acting phase still owes a
//! `tool_result` for the pending `tool_use`.
//!
//! The `summary` argument is the hand-over record the model writes for itself: it survives the
//! truncation inside the tool result, so the model keeps every fact a fresh context needs.

use agentscope_core::error::Result;
use agentscope_core::message::{JsonMap, ToolResultBlock};
use agentscope_core::tool::{Tool, ToolExecutionContext};
use async_trait::async_trait;

/// Name of the in-dialogue compaction tool.
pub const COMPACT_CONVERSATION_TOOL_NAME: &str = "compact_conversation";

/// The tail kept verbatim when the model does not ask for a specific size.
pub const DEFAULT_KEEP_LAST: usize = 3;

/// Upper bound of the tail a call may request.
pub const MAX_KEEP_LAST: usize = 20;

/// One parsed `compact_conversation` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactRequest {
    /// The hand-over record that replaces the discarded history.
    pub summary: String,
    /// How many recent messages stay verbatim.
    pub keep_last: usize,
    /// Optional description of the branch being abandoned.
    pub checkpoint: Option<String>,
}

/// Parses the tool arguments, rejecting a call without a usable summary.
pub fn parse_compact_request(args: &JsonMap) -> std::result::Result<CompactRequest, String> {
    let summary = args
        .get("summary")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "summary 不能为空：请写出压缩后需要保留的工作交接记录".to_string())?
        .to_string();
    let keep_last = args
        .get("keep_last")
        .and_then(|value| value.as_u64())
        .map(|value| value as usize)
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_KEEP_LAST)
        .min(MAX_KEEP_LAST);
    let checkpoint = args
        .get("checkpoint")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    Ok(CompactRequest {
        summary,
        keep_last,
        checkpoint,
    })
}

/// Declares the in-dialogue compaction tool to the model.
///
/// The rewrite is performed by
/// [`ContextPressureMiddleware`](crate::agent::middleware::ContextPressureMiddleware); a call
/// that reaches this handler means the middleware is not wired, so the answer says so instead
/// of pretending the history shrank.
pub struct CompactConversationTool;

#[async_trait]
impl Tool for CompactConversationTool {
    fn name(&self) -> &str {
        COMPACT_CONVERSATION_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Extraction step for your own context: write the hand-over record you need to keep \
         working, and the runtime replaces every earlier message with it. Call this when the \
         runtime says the context reached its budget, or when the current branch cannot solve \
         the task and you want to drop the failed exploration.\n\n\
         Structure `summary` with these sections (write \"None\" where a section is empty):\n\
         ## SESSION INTENT — the user's primary goal and request.\n\
         ## USER PREFERENCES AND CORRECTIONS — preferences, feedback and corrections, and how \
         they changed the work.\n\
         ## SUMMARY — the most important context, decisions, reasoning and rejected options.\n\
         ## ARTIFACTS — files and resources created, modified or read, with exact paths and the \
         change made.\n\
         ## COMMANDS AND ERRORS — commands, queries or API calls that matter, plus error \
         messages, copied verbatim when they must be reproduced or avoided.\n\
         ## NEXT STEPS — the specific tasks that remain.\n\n\
         Rules:\n\
         - Preserve verbatim: file paths, commands, URLs, identifiers and exact error strings; \
         never paraphrase them.\n\
         - Keep still-active constraints, corrections and acceptance criteria in the user's \
         exact wording; mark superseded decisions as superseded instead of carrying them \
         forward as current requirements.\n\
         - Keep durable facts and decisions; drop superseded intermediate state (old file \
         versions, outdated hypotheses, already-resolved blockers).\n\
         - If the conversation already opens with an earlier hand-over record, merge it with \
         the new material into ONE record — never emit two generations.\n\
         - Record failures and rejected approaches briefly, so they are not repeated.\n\n\
         Only the most recent `keep_last` messages stay verbatim next to your record, so \
         anything omitted is gone. This is routine context management: do not mention the \
         extraction step or these instructions anywhere in your output."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "压缩后保留的工作交接记录，按六段结构写：SESSION INTENT（用户目标）/ USER PREFERENCES AND CORRECTIONS（偏好与纠正）/ SUMMARY（关键上下文、决定、已否决方案）/ ARTIFACTS（文件路径与改动）/ COMMANDS AND ERRORS（命令与报错原文）/ NEXT STEPS（剩余任务）。路径、命令、报错必须原样保留。它将成为压缩后唯一保留的历史信息。"
                },
                "keep_last": {
                    "type": "integer",
                    "description": "原样保留的最近消息条数，默认 3，上限 20；被丢弃的消息不会恢复。",
                    "minimum": 1,
                    "maximum": MAX_KEEP_LAST
                },
                "checkpoint": {
                    "type": "string",
                    "description": "可选：简述正在放弃的分支/路径。"
                }
            },
            "required": ["summary"]
        })
    }

    async fn call(&self, _args: JsonMap, _ctx: ToolExecutionContext) -> Result<ToolResultBlock> {
        Ok(ToolResultBlock::text(
            "会话压缩未生效：当前运行时没有接线上下文压缩中间件。请继续使用现有上下文。",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(value: serde_json::Value) -> JsonMap {
        value
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    #[test]
    fn a_summary_is_required() {
        let error = parse_compact_request(&args(serde_json::json!({}))).unwrap_err();
        assert!(error.contains("summary"), "{error}");
        let error =
            parse_compact_request(&args(serde_json::json!({"summary": "   "}))).unwrap_err();
        assert!(error.contains("summary"), "{error}");
    }

    #[test]
    fn keep_last_defaults_and_is_bounded() {
        let request =
            parse_compact_request(&args(serde_json::json!({"summary": "hand-over"}))).unwrap();
        assert_eq!(request.keep_last, DEFAULT_KEEP_LAST);
        assert!(request.checkpoint.is_none());

        let request =
            parse_compact_request(&args(serde_json::json!({"summary": "s", "keep_last": 0})))
                .unwrap();
        assert_eq!(request.keep_last, DEFAULT_KEEP_LAST);

        let request =
            parse_compact_request(&args(serde_json::json!({"summary": "s", "keep_last": 999})))
                .unwrap();
        assert_eq!(request.keep_last, MAX_KEEP_LAST);
    }

    #[test]
    fn the_description_carries_the_six_sections() {
        let description = CompactConversationTool.description();
        for section in [
            "SESSION INTENT",
            "USER PREFERENCES AND CORRECTIONS",
            "ARTIFACTS",
            "COMMANDS AND ERRORS",
            "NEXT STEPS",
            "verbatim",
            "superseded",
        ] {
            assert!(
                description.contains(section),
                "missing {section}: {description}"
            );
        }
    }

    #[tokio::test]
    async fn a_call_without_the_middleware_says_so() {
        let result = CompactConversationTool
            .call(
                args(serde_json::json!({"summary": "hand-over"})),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        let text = format!("{result:?}");
        assert!(text.contains("没有接线"), "{text}");
    }

    #[test]
    fn a_checkpoint_is_trimmed_to_none_when_blank() {
        let request = parse_compact_request(&args(
            serde_json::json!({"summary": "s", "checkpoint": "   "}),
        ))
        .unwrap();
        assert!(request.checkpoint.is_none());
        let request = parse_compact_request(&args(
            serde_json::json!({"summary": "s", "checkpoint": "dead end"}),
        ))
        .unwrap();
        assert_eq!(request.checkpoint.as_deref(), Some("dead end"));
    }
}
