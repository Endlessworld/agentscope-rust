//! Conversion between AgentScope [`Msg`]/[`ToolSchema`] and DashScope DTOs.
//!
//! Mirrors `DashScopeChatFormatter` + `DashScopeMessageConverter` +
//! `DashScopeToolsHelper` + `DashScopeMediaConverter`.
//!
//! DashScope has two wire shapes:
//! * the *generation* API sends `content` as a plain string;
//! * the *multimodal* API sends `content` as a list of content parts, using
//!   `data:` URLs for local/base64 media (DashScope cannot read local files).

use agentscope_core::{
    convert_tool_result_to_string, determine_media_type, extract_text_content, file_to_base64,
    has_media_content, is_local_file, resolve_mime_type, validate_audio_extension,
    validate_image_extension, validate_video_extension, ContentBlock, DataBlock, GenerateOptions,
    ImageBlock, Msg, MsgRole, Result, Source, ToolChoice, ToolSchema, VideoBlock,
};

use super::dto::{
    CacheControl, DashScopeContent, DashScopeContentPart, DashScopeFunction, DashScopeInput,
    DashScopeMessage, DashScopeParameters, DashScopeRequest, DashScopeTool, DashScopeToolCall,
    DashScopeToolFunction,
};
use crate::common::multi_agent::{
    agent_name, group_messages, GroupType, HISTORY_END_TAG, HISTORY_START_TAG,
};

/// Maximum number of `cache_control` markers DashScope accepts per request.
pub const MAX_CACHE_MARKERS: usize = 4;

/// The `{"type": "ephemeral"}` marker used for automatic cache marking.
pub fn ephemeral_cache_control() -> CacheControl {
    let mut map = CacheControl::new();
    map.insert("type".to_string(), "ephemeral".to_string());
    map
}

/// Places a `cache_control` marker on the final content part of `message`,
/// converting string content into a single text part when required.
///
/// Mirrors `DashScopeChatFormatter#setCacheControlOnContent`: an existing marker
/// on the target part is preserved (never overwritten).
fn set_cache_control_on_content(message: &mut DashScopeMessage) {
    let marker = ephemeral_cache_control();
    match message.content.as_mut() {
        Some(DashScopeContent::Text(text)) => {
            // An empty string has no cacheable content: do not turn it into a marked part.
            if text.is_empty() {
                return;
            }
            let mut part = DashScopeContentPart::text(text.clone());
            part.cache_control = Some(marker);
            message.content = Some(DashScopeContent::Parts(vec![part]));
        }
        Some(DashScopeContent::Parts(parts)) => {
            let Some(part) = parts.iter_mut().rev().find(|part| part_is_cacheable(part)) else {
                return;
            };
            if part.cache_control.is_none() {
                part.cache_control = Some(marker);
            }
        }
        None => {}
    }
}

/// A content part can carry `cache_control` unless it is an empty text part.
fn part_is_cacheable(part: &DashScopeContentPart) -> bool {
    match &part.text {
        Some(text) => !text.is_empty(),
        None => true,
    }
}

/// Whether a converted message carries anything a cache marker could attach to.
fn has_cacheable_content(message: &DashScopeMessage) -> bool {
    match &message.content {
        Some(DashScopeContent::Text(text)) => !text.is_empty(),
        Some(DashScopeContent::Parts(parts)) => parts.iter().rev().any(part_is_cacheable),
        None => false,
    }
}

/// Whether `message` already carries at least one content-level cache marker.
fn has_cache_marker(message: &DashScopeMessage) -> bool {
    match &message.content {
        Some(DashScopeContent::Parts(parts)) => parts.iter().any(|p| p.cache_control.is_some()),
        _ => false,
    }
}

/// Applies the automatic cache policy: when `options.cache_control == Some(true)`
/// the final message and every system message (that is not already explicitly
/// marked) receive a marker, capped at [`MAX_CACHE_MARKERS`] total markers.
///
/// Mirrors `DashScopeChatFormatter#applyAutomaticCacheControl`.
pub fn apply_automatic_cache_control(messages: &mut [DashScopeMessage], options: &GenerateOptions) {
    apply_automatic_cache_control_excluding(messages, options, &[], &[]);
}

/// Same as [`apply_automatic_cache_control`], but `skip[i] == true` marks a
/// message that must never receive an automatic marker (the `fileid://`
/// directives injected for document blocks). Java keeps the injected messages out
/// of automatic placement with a parallel directive list, so the remaining
/// boundaries stay aligned.
///
/// `directives[i]` is the message-level `_cache_control` directive (mirrors Java
/// `applyAutomaticCacheControl(messages, directives, options)`, #4555).
pub fn apply_automatic_cache_control_excluding(
    messages: &mut [DashScopeMessage],
    options: &GenerateOptions,
    skip: &[bool],
    directives: &[Option<bool>],
) {
    if messages.is_empty() || options.cache_control != Some(true) {
        return;
    }
    let skipped = |index: usize| skip.get(index).copied().unwrap_or(false);
    let directive = |index: usize| directives.get(index).copied().flatten();
    let mut marker_count = messages
        .iter()
        .enumerate()
        .filter(|(index, m)| !skipped(*index) && has_cache_marker(m))
        .count();
    if marker_count > MAX_CACHE_MARKERS {
        return;
    }
    // Walk backwards from the tail: system messages, injected messages, messages with no
    // cacheable content and messages explicitly marked `_cache_control = false` (e.g. harness
    // trailing projections) are skipped; an explicit `true` stops the walk because the
    // breakpoint already sits there; otherwise the last durable message is marked so the
    // cached prefix stays reusable across turns (#4555).
    let mut candidates: Vec<usize> = Vec::new();
    for index in (0..messages.len()).rev() {
        if skipped(index) {
            continue;
        }
        let message = &messages[index];
        if message.role.as_deref() == Some("system") {
            continue;
        }
        if !has_cacheable_content(message) {
            continue;
        }
        match directive(index) {
            Some(true) => break,
            Some(false) => continue,
            None => {
                candidates.push(index);
                break;
            }
        }
    }
    for (i, m) in messages.iter().enumerate() {
        if !skipped(i)
            && m.role.as_deref() == Some("system")
            && directive(i).is_none()
            && has_cacheable_content(m)
        {
            candidates.push(i);
        }
    }
    for index in candidates {
        if marker_count >= MAX_CACHE_MARKERS {
            break;
        }
        if has_cache_marker(&messages[index]) || directive(index).is_some() {
            continue;
        }
        set_cache_control_on_content(&mut messages[index]);
        marker_count += 1;
    }
}

/// Whether `msg` explicitly requests caching via its `CACHE_CONTROL` metadata.
fn metadata_cache_directive(msg: &Msg) -> Option<bool> {
    msg.metadata
        .get(agentscope_core::metadata_keys::CACHE_CONTROL)
        .and_then(|v| v.as_bool())
}

/// Provider name a DashScope document file id must belong to.
const DASHSCOPE_PROVIDER: &str = "dashscope";
/// Scheme DashScope's `qwen-long` document contract uses.
const FILE_ID_SCHEME: &str = "fileid://";

/// Builds the system messages DashScope's document contract expects.
///
/// `qwen-long` reads documents from a `fileid://` reference carried by a system
/// message placed before the turn that asks about them, not from a content part.
/// Each DashScope file-id document therefore contributes one system message
/// ahead of its own message (Java `DashScopeChatFormatter#appendDocumentMessages`).
///
/// URL documents need no injection: `qwen-doc-turbo` reads them from a `doc_url`
/// content part inside the user turn itself, which [`multimodal_parts`] emits.
/// Base64 payloads and file ids issued by another provider have no DashScope
/// channel: they become a text reference, because a formatter that throws on a
/// source it cannot deliver would break every later turn of the session.
fn document_messages(msg: &Msg) -> Result<Vec<DashScopeMessage>> {
    if msg.role != MsgRole::User {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for block in msg.content.iter() {
        let ContentBlock::Document(document) = block else {
            continue;
        };
        let Source::FileId(file) = &document.source else {
            continue;
        };
        if file.provider != DASHSCOPE_PROVIDER {
            crate::common::diagnostics::warn(
                "unsupported_document_source",
                "content.document",
                &format!(
                    "file id issued by '{}' cannot reach DashScope; rendered as a text reference",
                    file.provider
                ),
            );
            continue;
        }
        out.push(DashScopeMessage {
            role: Some("system".to_string()),
            content: Some(DashScopeContent::Text(format!(
                "{FILE_ID_SCHEME}{}",
                file.file_id
            ))),
            ..Default::default()
        });
    }
    Ok(out)
}

/// Metadata key selecting the parsing strategy of a URL document.
const FILE_PARSING_STRATEGY_KEY: &str = "file_parsing_strategy";
/// Parsing strategies the DashScope API accepts.
const FILE_PARSING_STRATEGIES: [&str; 3] = ["auto", "text_only", "text_and_images"];
/// `qwen-doc-turbo` accepts at most 10 document URLs per request.
const MAX_DOCUMENT_URLS: usize = 10;

/// Resolves the `file_parsing_strategy` configured on a document block.
fn file_parsing_strategy(document: &agentscope_core::DocumentBlock) -> Option<String> {
    let value = document.metadata.as_ref()?.get(FILE_PARSING_STRATEGY_KEY)?;
    let strategy = match value {
        serde_json::Value::String(strategy) => strategy.clone(),
        other => other.to_string(),
    };
    if FILE_PARSING_STRATEGIES.contains(&strategy.as_str()) {
        Some(strategy)
    } else {
        crate::common::diagnostics::warn(
            "unsupported_document_parsing_strategy",
            "content.document",
            &format!(
                "unknown file_parsing_strategy '{strategy}'; expected one of {FILE_PARSING_STRATEGIES:?}"
            ),
        );
        None
    }
}

/// Resolves the public URL of a document block for a `doc_url` part.
///
/// DashScope fetches the document itself, so the URL must be publicly reachable
/// over http(s); a local `file://` reference would fail server-side.
fn document_url(document: &agentscope_core::DocumentBlock) -> Result<String> {
    let Source::Url(url) = &document.source else {
        return Err(agentscope_core::Error::Other(
            "DashScope doc_url requires a URL source".to_string(),
        ));
    };
    let value = url.url.trim();
    if value.starts_with("http://") || value.starts_with("https://") {
        Ok(value.to_string())
    } else {
        Err(agentscope_core::Error::Other(format!(
            "DashScope doc_url requires a publicly reachable http(s) URL, got '{value}'"
        )))
    }
}

/// Converts a document block into the content part DashScope can consume for the
/// given role: a `doc_url` part on a user turn, a text reference otherwise.
fn document_part(document: &agentscope_core::DocumentBlock) -> DashScopeContentPart {
    match document_url(document) {
        Ok(url) => DashScopeContentPart::doc_url(vec![url], file_parsing_strategy(document)),
        Err(e) => {
            crate::common::diagnostics::warn(
                "unsupported_document_source",
                "content.document",
                &format!("document part omitted; replaced with a reference: {e}"),
            );
            DashScopeContentPart::text(crate::common::document::render(document))
        }
    }
}

/// DashScope native text-generation endpoint.
pub const TEXT_GENERATION_ENDPOINT: &str = "/api/v1/services/aigc/text-generation/generation";
/// DashScope native multimodal-generation endpoint.
pub const MULTIMODAL_GENERATION_ENDPOINT: &str =
    "/api/v1/services/aigc/multimodal-generation/generation";
/// Default DashScope base URL (native protocol, **not** the `compatible-mode` gateway).
pub const DEFAULT_BASE_URL: &str = "https://dashscope.aliyuncs.com";

/// Maps an AgentScope role to a DashScope role string (`lowercase` of the enum name).
pub fn role_str(role: MsgRole) -> &'static str {
    match role {
        MsgRole::System => "system",
        MsgRole::User => "user",
        MsgRole::Assistant => "assistant",
        MsgRole::Tool => "tool",
    }
}

/// Detects whether a model requires the multimodal-generation endpoint
/// (mirrors `DashScopeHttpClient#isMultimodalModel`).
pub fn is_multimodal_model(model_name: &str) -> bool {
    let lower = model_name.to_lowercase();
    // Reverse exclusions: text-only models whose prefix would otherwise match.
    if lower == "qwen3.6-max-preview"
        || lower.starts_with("qwen3.7-max")
        || lower.contains("kimi-k2-thinking")
        || lower.contains("moonshot-kimi-k2-instruct")
        || lower.starts_with("qwen3.8-2.4t-a95b")
    {
        return false;
    }
    lower.starts_with("qvq")
        || lower.contains("-vl")
        || lower.contains("-asr")
        || lower.starts_with("qwen3.5")
        || lower.starts_with("qwen3.6")
        || lower.starts_with("qwen3.7")
        || lower.starts_with("qwen3.8")
        // Prefix match, so `qwen-4-max` (with an extra hyphen) stays text-only, exactly
        // like the qwen3.7/qwen3.8 rules (Java #4348).
        || lower.starts_with("qwen4")
        || lower.contains("kimi-k")
}

fn base64_data_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

/// Resolves a media [`Source`] to the URL DashScope expects.
///
/// Local files are inlined as `data:` URLs because the HTTP API cannot read the
/// client filesystem; remote URLs are forwarded verbatim.
///
/// A declared MIME type (a `URLSource.mimeType` hint) is authoritative and wins
/// over the file extension: signed CDN links and `?format=png` endpoints carry no
/// usable extension, so checking it first rejected URLs whose type was already
/// known (the extension check is the fallback).
fn source_url(source: &Source, validate: fn(&str) -> Result<()>) -> Result<String> {
    match source {
        Source::Base64(b) => Ok(base64_data_url(&b.media_type, &b.data)),
        Source::Url(u) => {
            let declared = u.mime_type.as_deref().filter(|mime| !mime.trim().is_empty());
            if declared.is_none() {
                validate(&u.url)?;
            }
            if is_local_file(&u.url) {
                let path = u.url.strip_prefix("file://").unwrap_or(&u.url);
                let mime = declared
                    .map(str::to_string)
                    .unwrap_or_else(|| determine_media_type(path));
                let data = file_to_base64(path)?;
                Ok(base64_data_url(&mime, &data))
            } else {
                Ok(u.url.clone())
            }
        }
        Source::FileId(file) => Err(agentscope_core::Error::Other(format!(
            "provider file id '{}' cannot be used as a media URL; upload the document and use a DocumentBlock",
            file.file_id
        ))),
    }
}

fn image_part(block: &ImageBlock) -> DashScopeContentPart {
    match source_url(&block.source, validate_image_extension) {
        Ok(url) => DashScopeContentPart {
            image: Some(url),
            min_pixels: block.min_pixels,
            max_pixels: block.max_pixels,
            ..Default::default()
        },
        Err(e) => DashScopeContentPart::text(format!("[Image - processing failed: {e}]")),
    }
}

fn audio_part(block: &agentscope_core::AudioBlock) -> DashScopeContentPart {
    match source_url(&block.source, validate_audio_extension) {
        Ok(url) => DashScopeContentPart::audio(url),
        Err(e) => DashScopeContentPart::text(format!("[Audio - processing failed: {e}]")),
    }
}

fn video_part(block: &VideoBlock) -> DashScopeContentPart {
    match source_url(&block.source, validate_video_extension) {
        Ok(url) => DashScopeContentPart {
            video: Some(serde_json::Value::String(url)),
            fps: block.fps,
            max_frames: block.max_frames,
            min_pixels: block.min_pixels,
            max_pixels: block.max_pixels,
            total_pixels: block.total_pixels,
            ..Default::default()
        },
        Err(e) => DashScopeContentPart::text(format!("[Video - processing failed: {e}]")),
    }
}

/// Maps a [`DataBlock`] onto the closest DashScope content part, using the MIME
/// type to pick image / audio / video.
fn data_part(block: &DataBlock) -> DashScopeContentPart {
    let mime = resolve_mime_type(&block.source).unwrap_or_default();
    if mime.starts_with("image/") {
        match source_url(&block.source, validate_image_extension) {
            Ok(url) => DashScopeContentPart::image(url),
            Err(e) => DashScopeContentPart::text(format!("[Media - processing failed: {e}]")),
        }
    } else if mime.starts_with("video/") {
        match source_url(&block.source, validate_video_extension) {
            Ok(url) => DashScopeContentPart::video(url),
            Err(e) => DashScopeContentPart::text(format!("[Media - processing failed: {e}]")),
        }
    } else if mime.starts_with("audio/") {
        match source_url(&block.source, validate_audio_extension) {
            Ok(url) => DashScopeContentPart::audio(url),
            Err(e) => DashScopeContentPart::text(format!("[Media - processing failed: {e}]")),
        }
    } else {
        DashScopeContentPart::text(format!("[Media - unsupported MIME type: {mime}]"))
    }
}

fn tool_call_args(tool_use: &agentscope_core::ToolUseBlock) -> String {
    if let Some(raw) = &tool_use.content {
        if !raw.trim().is_empty() {
            return raw.clone();
        }
    }
    serde_json::Value::Object(tool_use.input.clone()).to_string()
}

/// Converts `ToolUseBlock`s into DashScope tool calls.
pub fn to_dashscope_tool_calls(msg: &Msg) -> Vec<DashScopeToolCall> {
    msg.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse(t) => Some(DashScopeToolCall {
                id: Some(t.id.clone()),
                tool_type: Some("function".to_string()),
                function: Some(DashScopeFunction::of(t.name.clone(), tool_call_args(t))),
                index: None,
            }),
            _ => None,
        })
        .collect()
}

/// Concatenates the message text (text/hint blocks plus tool-result text) and appends one
/// reference per document the message carries, so an attachment that DashScope cannot deliver
/// still stays visible in the history (Java `DashScopeMessageConverter#extractTextContent`).
fn simple_text(msg: &Msg) -> String {
    crate::common::document::append(&extract_text_content(msg), msg)
}

/// Whether the message carries a URL document on a user turn.
///
/// DashScope sends URL documents as `doc_url` parts inside the user message, so such a turn needs
/// the content-part shape even when it holds no other media. File-id documents are excluded: they
/// ride on the injected `fileid://` system message (Java `DashScopeChatFormatter#hasMediaContent`).
fn has_url_document_on_user_turn(msg: &Msg) -> bool {
    msg.role == MsgRole::User
        && msg.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Document(document) if matches!(document.source, Source::Url(_))
            )
        })
}

fn multimodal_parts(blocks: &[ContentBlock], role: MsgRole) -> Vec<DashScopeContentPart> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => parts.push(DashScopeContentPart::text(t.text.clone())),
            ContentBlock::Hint(h) => parts.push(DashScopeContentPart::text(
                h.hint.clone().unwrap_or_default(),
            )),
            ContentBlock::Image(i) => parts.push(image_part(i)),
            ContentBlock::Audio(a) => parts.push(audio_part(a)),
            ContentBlock::Video(v) => parts.push(video_part(v)),
            ContentBlock::Data(d) => parts.push(data_part(d)),
            ContentBlock::ToolResult(tr) => {
                let text = convert_tool_result_to_string(&tr.output);
                if !text.is_empty() {
                    parts.push(DashScopeContentPart::text(text));
                }
            }
            // Thinking blocks are never sent back to the model.
            ContentBlock::Thinking(_) => {}
            ContentBlock::ToolUse(_) => {}
            // Documents travel as a `doc_url` part on a user turn (qwen-doc-turbo
            // reads them there) and as a text reference everywhere else.
            ContentBlock::Document(document) => parts.push(if role == MsgRole::User {
                document_part(document)
            } else {
                DashScopeContentPart::text(crate::common::document::render(document))
            }),
        }
    }
    if parts.is_empty() {
        parts.push(DashScopeContentPart::text(""));
    }
    // Document-capable models validate the type discriminator of every part of a
    // turn that carries `doc_url` parts ("User content type must be one of
    // [doc_url,text]"). Only document turns are touched so other models keep
    // their exact request shape.
    if parts.iter().any(|part| part.doc_url.is_some()) {
        for part in parts.iter_mut() {
            if part.doc_url.is_none() && part.text.is_some() && part.part_type.is_none() {
                part.part_type = Some(super::dto::PART_TYPE_TEXT.to_string());
            }
        }
    }
    parts
}

/// Concatenates a message's thinking blocks into the provider's
/// `reasoning_content`.
///
/// Qwen3 thinking mode rejects/ignores a multi-turn history whose assistant
/// turns dropped their reasoning, so the text is replayed verbatim (mirroring the
/// OpenAI path's `inject_reasoning_content`) when `preserve_thinking` is opted in.
fn reasoning_text(msg: &Msg) -> Option<String> {
    let text = msg
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking(thinking) => Some(thinking.thinking.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Builds a `tool` message for a tool result.
///
/// DashScope's chat template requires **both** `name` and `tool_call_id` on a
/// `tool` message; one without them is rejected as a template error
/// (`'dict object' has no attribute 'name'`), so an incomplete pair is refused
/// here instead of being sent.
fn tool_message(
    tr: &agentscope_core::ToolResultBlock,
    content: DashScopeContent,
) -> Result<DashScopeMessage> {
    let id = tr
        .id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| missing_tool_identity(tr))?;
    let name = tr
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| missing_tool_identity(tr))?;
    Ok(DashScopeMessage {
        role: Some("tool".to_string()),
        tool_call_id: Some(id),
        name: Some(name),
        content: Some(content),
        ..Default::default()
    })
}

fn missing_tool_identity(tr: &agentscope_core::ToolResultBlock) -> agentscope_core::Error {
    agentscope_core::Error::Other(format!(
        "DashScope requires name and tool_call_id on every tool message, but this tool result \
         carries name={:?} and tool_call_id={:?}; fill them in (the assistant tool call owns both) \
         before sending the history",
        tr.name, tr.id
    ))
}

/// Error for a `tool`-role message that has no tool result to name.
fn tool_message_without_result() -> agentscope_core::Error {
    agentscope_core::Error::Other(
        "a tool-role message without a ToolResultBlock has no name or tool_call_id, which \
         DashScope requires for the 'tool' role; convert it to a text message instead"
            .to_string(),
    )
}

fn simple_message(msg: &Msg, preserve_thinking: bool) -> Result<DashScopeMessage> {
    // A tool-role (or system) message carrying a tool result is sent as `tool`.
    if let Some(tr) = msg.content.iter().find_map(|b| match b {
        ContentBlock::ToolResult(tr) => Some(tr),
        _ => None,
    }) {
        if matches!(msg.role, MsgRole::Tool | MsgRole::System) {
            return tool_message(
                tr,
                DashScopeContent::Text(convert_tool_result_to_string(&tr.output)),
            );
        }
    }

    let mut out = DashScopeMessage {
        role: Some(role_str(msg.role).to_string()),
        ..Default::default()
    };
    if msg.role == MsgRole::Tool {
        // Same rejection as the multimodal path: a tool message without a
        // name/tool_call_id pair is not a shape DashScope accepts.
        return Err(tool_message_without_result());
    }
    if msg.role == MsgRole::Assistant {
        out.reasoning_content = if preserve_thinking {
            reasoning_text(msg)
        } else {
            None
        };
        let calls = to_dashscope_tool_calls(msg);
        if !calls.is_empty() {
            let text = simple_text(msg);
            out.content = Some(DashScopeContent::Text(text));
            out.tool_calls = Some(calls);
            return Ok(out);
        }
    }
    out.content = Some(DashScopeContent::Text(simple_text(msg)));
    Ok(out)
}

fn tool_role_multimodal_message(msg: &Msg) -> Result<DashScopeMessage> {
    if let Some(tr) = msg.content.iter().find_map(|b| match b {
        ContentBlock::ToolResult(tr) => Some(tr),
        _ => None,
    }) {
        let content = if tr.output.iter().any(|b| {
            matches!(
                b,
                ContentBlock::Image(_)
                    | ContentBlock::Audio(_)
                    | ContentBlock::Video(_)
                    | ContentBlock::Data(_)
            )
        }) {
            multimodal_parts(&tr.output, MsgRole::Tool)
        } else {
            vec![DashScopeContentPart::text(convert_tool_result_to_string(
                &tr.output,
            ))]
        };
        return tool_message(tr, DashScopeContent::Parts(content));
    }
    // A tool-role message with no tool result cannot be shaped as a valid `tool`
    // message (no `tool_call_id`, no `name`); the chat template rejects that
    // shape, so refuse it instead of emitting it.
    Err(tool_message_without_result())
}

fn multimodal_message(msg: &Msg, preserve_thinking: bool) -> Result<DashScopeMessage> {
    if msg.role == MsgRole::Tool {
        return tool_role_multimodal_message(msg);
    }
    let mut out = DashScopeMessage {
        role: Some(role_str(msg.role).to_string()),
        content: Some(DashScopeContent::Parts(multimodal_parts(
            &msg.content,
            msg.role,
        ))),
        ..Default::default()
    };
    if msg.role == MsgRole::Assistant {
        out.reasoning_content = if preserve_thinking {
            reasoning_text(msg)
        } else {
            None
        };
        let calls = to_dashscope_tool_calls(msg);
        if !calls.is_empty() {
            out.tool_calls = Some(calls);
        }
    }
    Ok(out)
}

/// Converts messages into DashScope DTOs.
///
/// `force_multimodal` mirrors "this model only speaks the multimodal API"; when
/// set, every message uses the content-part list shape regardless of whether it
/// carries media.
pub fn to_dashscope_messages(
    messages: Vec<Msg>,
    force_multimodal: bool,
) -> Result<Vec<DashScopeMessage>> {
    to_dashscope_messages_with_preserve_thinking(messages, force_multimodal, false)
}

/// Same as [`to_dashscope_messages`], with explicit thinking-history replay.
///
/// Mirrors `new DashScopeChatFormatter(preserveThinking)` /
/// `DashScopeMessageConverter(..., preserveThinking)`: when `preserve_thinking`
/// is true, assistant `ThinkingBlock`s are replayed as `reasoning_content`.
/// This only controls replay; it does not send the `preserve_thinking` request
/// parameter.
pub fn to_dashscope_messages_with_preserve_thinking(
    messages: Vec<Msg>,
    force_multimodal: bool,
    preserve_thinking: bool,
) -> Result<Vec<DashScopeMessage>> {
    Ok(to_dashscope_messages_flagged(messages, force_multimodal, preserve_thinking)?.0)
}

/// Same as [`to_dashscope_messages`], additionally reporting which output entries
/// were injected `fileid://` directives (so automatic cache placement can skip
/// them and keep the directive list aligned) and the message-level `_cache_control`
/// directive aligned with every output entry (#4555).
fn to_dashscope_messages_flagged(
    messages: Vec<Msg>,
    force_multimodal: bool,
    preserve_thinking: bool,
) -> Result<(Vec<DashScopeMessage>, Vec<bool>, Vec<Option<bool>>)> {
    // DashScope carries one `tool_call_id` per tool message, so a tool-role
    // message holding results of parallel tool calls is fanned out first; the
    // canonical history keeps its single multi-result message.
    let messages = crate::common::expand_tool_results(&messages).into_owned();
    if force_multimodal {
        reject_document_urls_on_multimodal_endpoint(&messages)?;
    }
    let mut out: Vec<DashScopeMessage> = Vec::new();
    let mut injected: Vec<bool> = Vec::new();
    let mut directives: Vec<Option<bool>> = Vec::new();
    // `tool_use id -> tool name`, so a tool result that lost its `name` (an older
    // history, an externally injected message) is completed from the assistant turn
    // that issued the call instead of being sent as a nameless `tool` message.
    let mut tool_names: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for mut msg in messages {
        if msg.role == MsgRole::Assistant {
            for block in msg.content.iter() {
                if let ContentBlock::ToolUse(tool_use) = block {
                    if !tool_use.id.is_empty() && !tool_use.name.trim().is_empty() {
                        tool_names.insert(tool_use.id.clone(), tool_use.name.clone());
                    }
                }
            }
        } else if msg.role == MsgRole::Tool {
            for block in msg.content_mut().iter_mut() {
                if let ContentBlock::ToolResult(tr) = block {
                    if tr.name.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        if let Some(name) = tr.id.as_ref().and_then(|id| tool_names.get(id)) {
                            tr.name = Some(name.clone());
                        }
                    }
                }
            }
        }
        let documents = document_messages(&msg)?;
        injected.extend(std::iter::repeat(true).take(documents.len()));
        // Injected `fileid://` directives are framework messages: never auto-cached.
        directives.extend(std::iter::repeat(Some(false)).take(documents.len()));
        out.extend(documents);
        let explicit = metadata_cache_directive(&msg) == Some(true);
        let mut converted =
            if force_multimodal || has_media_content(&msg) || has_url_document_on_user_turn(&msg) {
                multimodal_message(&msg, preserve_thinking)?
            } else {
                simple_message(&msg, preserve_thinking)?
            };
        // Explicit `Msg` metadata markers are emitted as supplied; the
        // automatic pass (if enabled) only fills in unmarked boundaries.
        if explicit {
            set_cache_control_on_content(&mut converted);
        }
        out.push(converted);
        injected.push(false);
        directives.push(metadata_cache_directive(&msg));
    }
    validate_document_url_limit(&out)?;
    Ok((out, injected, directives))
}

/// Rejects URL documents on the multimodal endpoint: `doc_url` parts are only
/// accepted by the text-generation endpoint.
fn reject_document_urls_on_multimodal_endpoint(messages: &[Msg]) -> Result<()> {
    for msg in messages {
        if msg.role != MsgRole::User {
            continue;
        }
        for block in msg.content.iter() {
            if let ContentBlock::Document(document) = block {
                if matches!(document.source, Source::Url(_)) {
                    return Err(agentscope_core::Error::Other(
                        "DashScope doc_url documents are only accepted by the text-generation \
                         endpoint, but this model routes to the multimodal endpoint; use a \
                         document-capable text model such as qwen-doc-turbo, or upload the \
                         document and pass a DashScope file id"
                            .to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Rejects requests that exceed DashScope's document URL budget (10 per request).
fn validate_document_url_limit(messages: &[DashScopeMessage]) -> Result<()> {
    let count: usize = messages
        .iter()
        .filter_map(|message| message.content.as_ref())
        .map(|content| match content {
            DashScopeContent::Text(_) => 0,
            DashScopeContent::Parts(parts) => parts
                .iter()
                .map(|part| part.doc_url.as_ref().map(Vec::len).unwrap_or(0))
                .sum(),
        })
        .sum();
    if count > MAX_DOCUMENT_URLS {
        return Err(agentscope_core::Error::Other(format!(
            "DashScope accepts at most {MAX_DOCUMENT_URLS} document URLs per request, got {count}; \
             split the documents across requests or upload them and pass DashScope file ids"
        )));
    }
    Ok(())
}

/// Converts messages and then applies the automatic cache policy from
/// `options` (mirrors the request-scoped `format(msgs, options)` overload).
pub fn to_dashscope_messages_with_options(
    messages: Vec<Msg>,
    force_multimodal: bool,
    options: &GenerateOptions,
) -> Result<Vec<DashScopeMessage>> {
    to_dashscope_messages_with_options_and_preserve_thinking(
        messages,
        force_multimodal,
        options,
        false,
    )
}

/// Same as [`to_dashscope_messages_with_options`], with explicit thinking-history
/// replay (the model passes `preserve_thinking == Some(true)` here).
pub fn to_dashscope_messages_with_options_and_preserve_thinking(
    messages: Vec<Msg>,
    force_multimodal: bool,
    options: &GenerateOptions,
    preserve_thinking: bool,
) -> Result<Vec<DashScopeMessage>> {
    let (mut converted, injected, directives) =
        to_dashscope_messages_flagged(messages, force_multimodal, preserve_thinking)?;
    apply_automatic_cache_control_excluding(&mut converted, options, &injected, &directives);
    Ok(converted)
}

/// Converts tool schemas into DashScope tool definitions.
pub fn to_dashscope_tools(tools: Vec<ToolSchema>) -> Vec<DashScopeTool> {
    tools
        .into_iter()
        .map(|t| {
            DashScopeTool::function(DashScopeToolFunction {
                name: t.name,
                description: if t.description.is_empty() {
                    None
                } else {
                    Some(t.description)
                },
                parameters: if t.parameters.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(t.parameters))
                },
            })
        })
        .collect()
}

/// Converts a [`ToolChoice`] to the DashScope `tool_choice` value.
///
/// `Required` degrades to `"auto"` because DashScope has no generic
/// "must call a tool" mode (same fallback as Java).
pub fn to_tool_choice_value(choice: &ToolChoice) -> serde_json::Value {
    match choice {
        ToolChoice::Auto => serde_json::json!("auto"),
        ToolChoice::None => serde_json::json!("none"),
        ToolChoice::Required => {
            crate::common::diagnostics::warn(
                "tool_choice_downgraded",
                "tool_choice",
                "DashScope has no 'required' tool-choice mode; downgraded to 'auto'",
            );
            serde_json::json!("auto")
        }
        ToolChoice::Specific { tool_name } => serde_json::json!({
            "type": "function",
            "function": { "name": tool_name }
        }),
    }
}

/// Builds a complete [`DashScopeRequest`], merging `defaults` under `runtime`
/// (runtime wins) and applying tools/tool-choice/thinking.
pub fn build_request(
    model_name: &str,
    messages: Vec<DashScopeMessage>,
    stream: bool,
    runtime: &GenerateOptions,
    defaults: &GenerateOptions,
    tools: Vec<ToolSchema>,
    tool_choice: Option<&ToolChoice>,
    enable_thinking: bool,
) -> DashScopeRequest {
    let merged = GenerateOptions::merge_options(runtime, defaults);

    let mut params = DashScopeParameters {
        result_format: "message".to_string(),
        incremental_output: Some(stream),
        temperature: merged.temperature,
        top_p: merged.top_p,
        top_k: merged.top_k,
        max_tokens: merged.max_tokens,
        seed: merged.seed,
        frequency_penalty: merged.frequency_penalty,
        presence_penalty: merged.presence_penalty,
        parallel_tool_calls: merged.parallel_tool_calls,
        // DashScope accepts the effort string verbatim (low/medium/high).
        reasoning_effort: merged.reasoning_effort.clone(),
        response_format: merged
            .response_format
            .as_ref()
            .and_then(|rf| serde_json::to_value(rf).ok()),
        ..Default::default()
    };

    if merged.thinking_budget.is_some() {
        params.thinking_budget = merged.thinking_budget;
        params.enable_thinking = Some(true);
    } else if enable_thinking {
        params.enable_thinking = Some(true);
    }

    let dashscope_tools = to_dashscope_tools(tools);
    if !dashscope_tools.is_empty() {
        params.tools = Some(dashscope_tools);
    }
    if let Some(choice) = tool_choice {
        params.tool_choice = Some(to_tool_choice_value(choice));
    }

    DashScopeRequest {
        model: Some(model_name.to_string()),
        input: Some(DashScopeInput::of(messages)),
        parameters: Some(params),
    }
}

// ---------------------------------------------------------------------------
// Multi-agent formatting
// ---------------------------------------------------------------------------

/// Merges a run of agent messages into one `user` message wrapped in
/// `<history>` tags, mirroring `DashScopeConversationMerger#mergeToMessage`
/// (string-content mode).
///
/// Text/hint blocks render as `"<name>: <content>"`, tool results as
/// `"<name> (<tool>): <output>"` (empty outputs become `[Empty tool result]`).
/// Images/data blocks are preserved as extra content parts and referenced in the
/// text; videos only contribute their URL as text, matching Java.
fn merge_history_text_and_parts(messages: &[Msg]) -> (String, Vec<DashScopeContentPart>) {
    let mut text = String::new();
    let mut parts: Vec<DashScopeContentPart> = Vec::new();

    for msg in messages {
        let name = agent_name(msg);
        for block in msg.content.iter() {
            match block {
                ContentBlock::Text(t) => text.push_str(&format!("{name}: {}\n", t.text)),
                ContentBlock::Hint(h) => {
                    text.push_str(&format!("{name}: {}\n", h.hint.clone().unwrap_or_default()));
                }
                ContentBlock::Image(img) => {
                    parts.push(image_part(img));
                    text.push_str(&format!("{name}: [Image]\n"));
                }
                ContentBlock::Video(v) => {
                    let rendered = match source_url(&v.source, validate_video_extension) {
                        Ok(url) => format!("{name}: [Video: {url}]\n"),
                        Err(e) => {
                            crate::common::diagnostics::warn(
                                "unsupported_media_type",
                                "conversation.video",
                                &format!("failed to process VideoBlock: {e}"),
                            );
                            format!("{name}: [Video - processing failed]\n")
                        }
                    };
                    text.push_str(&rendered);
                }
                ContentBlock::Data(d) => {
                    parts.push(data_part(d));
                    text.push_str(&format!("{name}: [Data]\n"));
                }
                // Document-capable models read a URL from a `doc_url` part on the
                // merged user message; the reference alone would leave the
                // document unread. Any other source becomes a reference.
                ContentBlock::Document(document) => match document_url(document) {
                    Ok(url) => {
                        parts.push(DashScopeContentPart::doc_url(
                            vec![url],
                            file_parsing_strategy(document),
                        ));
                        text.push_str(&format!("{name}: [Document]\n"));
                    }
                    Err(_) => text.push_str(&format!(
                        "{name}: {}\n",
                        crate::common::document::render(document)
                    )),
                },
                // Audio keeps a reference in the text history. Java renders it as a link
                // and skips the extension check here: DashScope does not validate audio
                // the way it validates images, so signed links without an extension still
                // render (Java #4305).
                ContentBlock::Audio(a) => {
                    let rendered = match source_url(&a.source, |_| Ok(())) {
                        Ok(url) => format!("{name}: [Audio: {url}]\n"),
                        Err(e) => {
                            crate::common::diagnostics::warn(
                                "unsupported_media_type",
                                "conversation.audio",
                                &format!("failed to process AudioBlock: {e}"),
                            );
                            format!("{name}: [Audio - processing failed]\n")
                        }
                    };
                    text.push_str(&rendered);
                }
                // Thinking blocks are never sent back to the model.
                ContentBlock::Thinking(_) => {}
                ContentBlock::ToolResult(tr) => {
                    let result = crate::common::text_only(&tr.output);
                    let rendered = if result.is_empty() {
                        "[Empty tool result]".to_string()
                    } else {
                        result
                    };
                    text.push_str(&format!(
                        "{name} ({}): {rendered}\n",
                        tr.name.clone().unwrap_or_default()
                    ));
                }
                ContentBlock::ToolUse(_) => {}
            }
        }
    }
    (text, parts)
}

/// Merges agent messages into one `user` message (`<history>`-wrapped),
/// mirroring `DashScopeConversationMerger#mergeToMessage`.
pub fn merge_conversation(messages: &[Msg], history_prompt: &str) -> DashScopeMessage {
    let (mut text, parts) = merge_history_text_and_parts(messages);
    text = format!("{history_prompt}{HISTORY_START_TAG}\n{text}{HISTORY_END_TAG}");

    if parts.is_empty() {
        DashScopeMessage {
            role: Some("user".to_string()),
            content: Some(DashScopeContent::Text(text)),
            ..Default::default()
        }
    } else {
        let mut content = Vec::with_capacity(parts.len() + 1);
        let mut history_part = DashScopeContentPart::text(text);
        // Document-capable models require a type discriminator on every part of a
        // turn that carries `doc_url` parts.
        if parts.iter().any(|part| part.doc_url.is_some()) {
            history_part.part_type = Some(super::dto::PART_TYPE_TEXT.to_string());
        }
        content.push(history_part);
        content.extend(parts);
        DashScopeMessage {
            role: Some("user".to_string()),
            content: Some(DashScopeContent::Parts(content)),
            ..Default::default()
        }
    }
}

/// Merges agent messages into one multimodal `user` message, mirroring
/// `DashScopeConversationMerger#mergeToMultiModalMessage`.
///
/// Unlike the text merger, every media block becomes its own content part and
/// flushes the accumulated text first; tool results are not expected inside an
/// agent group and are skipped with a diagnostic (Java logs a warning).
pub fn merge_multimodal_conversation(
    messages: &[Msg],
    history_prompt: &str,
    is_first: bool,
) -> DashScopeMessage {
    let mut content: Vec<DashScopeContentPart> = Vec::new();
    let mut text: Vec<String> = Vec::new();

    let opening = if is_first {
        format!("{history_prompt}{HISTORY_START_TAG}")
    } else {
        HISTORY_START_TAG.to_string()
    };
    text.push(opening);

    fn flush(text: &mut Vec<String>, content: &mut Vec<DashScopeContentPart>) {
        if !text.is_empty() {
            content.push(DashScopeContentPart::text(text.join("\n")));
            text.clear();
        }
    }

    for msg in messages {
        let name = agent_name(msg);
        for block in msg.content.iter() {
            match block {
                ContentBlock::Text(t) => text.push(format!("{name}: {}", t.text)),
                ContentBlock::Hint(h) => {
                    text.push(format!("{name}: {}", h.hint.clone().unwrap_or_default()))
                }
                ContentBlock::Image(img) => {
                    flush(&mut text, &mut content);
                    content.push(image_part(img));
                }
                ContentBlock::Audio(a) => {
                    flush(&mut text, &mut content);
                    content.push(audio_part(a));
                }
                ContentBlock::Video(v) => {
                    flush(&mut text, &mut content);
                    content.push(video_part(v));
                }
                ContentBlock::Data(d) => {
                    flush(&mut text, &mut content);
                    content.push(data_part(d));
                }
                ContentBlock::Document(document) => {
                    // URL documents never reach this multimodal merge (the
                    // multimodal endpoint has no `doc_url` channel); file ids ride
                    // on the injected `fileid://` message, so a reference keeps
                    // the transcript in step with what the model receives.
                    text.push(format!(
                        "{name}: {}",
                        crate::common::document::render(document)
                    ));
                }
                ContentBlock::Thinking(_) => {}
                ContentBlock::ToolResult(tr) => {
                    crate::common::diagnostics::warn(
                        "tool_result_in_agent_group",
                        "conversation.tool_result",
                        &format!(
                            "Unexpected ToolResultBlock for '{}' in an agent message group; skipping",
                            tr.name.clone().unwrap_or_default()
                        ),
                    );
                }
                ContentBlock::ToolUse(_) => {}
            }
        }
    }

    text.push(HISTORY_END_TAG.to_string());
    flush(&mut text, &mut content);
    if content.is_empty() {
        content.push(DashScopeContentPart::text(""));
    }

    DashScopeMessage {
        role: Some("user".to_string()),
        content: Some(DashScopeContent::Parts(content)),
        ..Default::default()
    }
}

/// Applies the cache directive carried by the last non-thinking message of a merged group and
/// returns the group's directive (mirrors
/// `DashScopeMultiAgentFormatter#applyMergedCacheControlMetadata`).
///
/// A merged output has a single content boundary, so the last explicit directive wins; a
/// group that is nothing but thinking blocks reports `Some(false)` (nothing to cache).
fn apply_merged_cache_directive(messages: &[Msg], merged: &mut DashScopeMessage) -> Option<bool> {
    let mut saw_non_thinking = false;
    for msg in messages.iter().rev() {
        if is_thinking_only(&msg.content) {
            continue;
        }
        saw_non_thinking = true;
        let directive = metadata_cache_directive(msg);
        if directive.is_some() {
            if directive == Some(true) {
                set_cache_control_on_content(merged);
            }
            return directive;
        }
    }
    if saw_non_thinking {
        None
    } else {
        Some(false)
    }
}

/// Whether a message carries nothing but thinking blocks (no cacheable content).
fn is_thinking_only(content: &[ContentBlock]) -> bool {
    !content.is_empty()
        && content
            .iter()
            .all(|block| matches!(block, ContentBlock::Thinking(_)))
}

/// Converts messages with multi-agent support, mirroring
/// `DashScopeMultiAgentFormatter#doFormat` / `#formatMultiModal`.
///
/// Thinking replay is off by default; see
/// [`to_multi_agent_messages_with_preserve_thinking`] for the opt-in form.
pub fn to_multi_agent_messages(
    messages: Vec<Msg>,
    force_multimodal: bool,
    history_prompt: &str,
    options: &GenerateOptions,
) -> Result<Vec<DashScopeMessage>> {
    to_multi_agent_messages_with_preserve_thinking(
        messages,
        force_multimodal,
        history_prompt,
        options,
        false,
    )
}

/// [`to_multi_agent_messages`] with an explicit thinking-replay flag: when
/// `preserve_thinking` is true, assistant `ThinkingBlock`s in tool sequences are
/// replayed as `reasoning_content` (the model opts in via `Some(true)`).
///
/// The leading system message stays separate, runs of tool messages keep normal
/// conversion, and runs of plain agent messages merge into a single
/// `<history>`-wrapped user message. Automatic cache control is applied last.
pub fn to_multi_agent_messages_with_preserve_thinking(
    messages: Vec<Msg>,
    force_multimodal: bool,
    history_prompt: &str,
    options: &GenerateOptions,
    preserve_thinking: bool,
) -> Result<Vec<DashScopeMessage>> {
    let mut result: Vec<DashScopeMessage> = Vec::new();
    let mut injected: Vec<bool> = Vec::new();
    let mut directives: Vec<Option<bool>> = Vec::new();
    let mut start = 0;

    // Java picks the merger from the endpoint type, not from media presence:
    // `doFormat` for the text endpoint, `formatMultiModal` for the multimodal one.
    let multimodal = force_multimodal;
    if multimodal {
        reject_document_urls_on_multimodal_endpoint(&messages)?;
    }

    if let Some(first) = messages.first() {
        if first.role == MsgRole::System {
            let mut system = DashScopeMessage {
                role: Some("system".to_string()),
                content: Some(if multimodal {
                    DashScopeContent::Parts(vec![DashScopeContentPart::text(extract_text_content(
                        first,
                    ))])
                } else {
                    DashScopeContent::Text(extract_text_content(first))
                }),
                ..Default::default()
            };
            if let Some(true) = metadata_cache_directive(first) {
                set_cache_control_on_content(&mut system);
            }
            result.push(system);
            injected.push(false);
            directives.push(metadata_cache_directive(first));
            start = 1;
        }
    }

    let remaining = &messages[start..];
    let mut is_first_agent_group = true;
    for (kind, group) in group_messages(remaining) {
        match kind {
            GroupType::AgentMessage => {
                // Document blocks inside a merged group still need their own
                // `fileid://` system message ahead of the turn.
                for msg in &group {
                    let documents = document_messages(msg)?;
                    injected.extend(std::iter::repeat(true).take(documents.len()));
                    directives.extend(std::iter::repeat(Some(false)).take(documents.len()));
                    result.extend(documents);
                }
                let mut merged = if multimodal {
                    merge_multimodal_conversation(&group, history_prompt, is_first_agent_group)
                } else {
                    merge_conversation(
                        &group,
                        if is_first_agent_group {
                            history_prompt
                        } else {
                            ""
                        },
                    )
                };
                let merged_directive = apply_merged_cache_directive(&group, &mut merged);
                result.push(merged);
                injected.push(false);
                directives.push(merged_directive);
                is_first_agent_group = false;
            }
            GroupType::ToolSequence => {
                let (mut converted, flags, group_directives) =
                    to_dashscope_messages_flagged(group, multimodal, preserve_thinking)?;
                result.append(&mut converted);
                injected.extend(flags);
                directives.extend(group_directives);
            }
        }
    }

    apply_automatic_cache_control_excluding(&mut result, options, &injected, &directives);
    validate_document_url_limit(&result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::{HintBlock, TextBlock, ToolUseBlock};

    fn user(text: &str) -> Msg {
        Msg::user(text)
    }

    fn convert(messages: Vec<Msg>, force_multimodal: bool) -> Vec<DashScopeMessage> {
        to_dashscope_messages(messages, force_multimodal).expect("dashscope conversion")
    }

    fn convert_with_options(
        messages: Vec<Msg>,
        force_multimodal: bool,
        options: &GenerateOptions,
    ) -> Vec<DashScopeMessage> {
        to_dashscope_messages_with_options(messages, force_multimodal, options)
            .expect("dashscope conversion")
    }

    fn convert_with_preserve_thinking(
        messages: Vec<Msg>,
        force_multimodal: bool,
        preserve_thinking: bool,
    ) -> Vec<DashScopeMessage> {
        to_dashscope_messages_with_preserve_thinking(messages, force_multimodal, preserve_thinking)
            .expect("dashscope conversion")
    }

    fn convert_multi_agent(
        messages: Vec<Msg>,
        force_multimodal: bool,
        history_prompt: &str,
        options: &GenerateOptions,
    ) -> Vec<DashScopeMessage> {
        to_multi_agent_messages(messages, force_multimodal, history_prompt, options)
            .expect("dashscope conversion")
    }

    #[test]
    fn multimodal_model_detection_matches_java() {
        for m in [
            "qvq-72b",
            "qwen-vl-plus",
            "qwen3-asr-flash",
            "qwen3.5-plus",
            "qwen3.6-flash",
            "qwen3.7-plus",
            "qwen3.8-max",
            "qwen4-max",
            "Qwen4-Max",
            "qwen4-max-2026-11-01",
            "qwen4-max-preview",
            "kimi-k2.6",
        ] {
            assert!(is_multimodal_model(m), "{m} should be multimodal");
        }
        for m in [
            "qwen3.6-max-preview",
            "qwen3.7-max",
            "qwen3.7-max-2026-05-20",
            "qwen3.8-2.4t-a95b",
            "qwen-4-max",
            "qwen3-max",
            "qwen-turbo",
        ] {
            assert!(!is_multimodal_model(m), "{m} should be text-only");
        }
    }

    #[test]
    fn simple_message_wraps_text_in_string_content() {
        let msgs = convert(vec![user("hello")], false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role.as_deref(), Some("user"));
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("hello")
        );
        // Text-only content serializes as a plain JSON string.
        let value = serde_json::to_value(&msgs[0]).unwrap();
        assert_eq!(value["content"], serde_json::json!("hello"));
    }

    #[test]
    fn hint_blocks_are_joined_with_newlines() {
        let mut msg = Msg::user("a");
        std::sync::Arc::make_mut(&mut msg.content).push(ContentBlock::Text(TextBlock::new("b")));
        std::sync::Arc::make_mut(&mut msg.content)
            .push(ContentBlock::Hint(HintBlock::new("h", "c")));
        let msgs = convert(vec![msg], false);
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("a\nb\nc")
        );
    }

    #[test]
    fn assistant_tool_use_becomes_tool_calls_with_json_args() {
        let mut msg = Msg::assistant("");
        std::sync::Arc::make_mut(&mut msg.content).push(ContentBlock::ToolUse(ToolUseBlock::new(
            "call_1",
            "get_weather",
            serde_json::json!({"city": "Paris"})
                .as_object()
                .unwrap()
                .clone(),
        )));
        let msgs = convert(vec![msg], false);
        let calls = msgs[0].tool_calls.as_ref().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id.as_deref(), Some("call_1"));
        let function = calls[0].function.as_ref().unwrap();
        assert_eq!(function.name, "get_weather");
        let args: serde_json::Value =
            serde_json::from_str(function.arguments.as_deref().unwrap()).unwrap();
        assert_eq!(args["city"], serde_json::json!("Paris"));
        // Qwen thinking models require a present (possibly empty) content field.
        assert_eq!(msgs[0].content.as_ref().and_then(|c| c.as_text()), Some(""));
    }

    #[test]
    fn tool_result_becomes_tool_role_message() {
        let mut msg = Msg::new(
            "id",
            None,
            MsgRole::Tool,
            vec![ContentBlock::ToolResult(
                agentscope_core::ToolResultBlock::new(
                    "call_1",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("sunny"))],
                ),
            )],
            None,
            None,
            None,
        );
        msg.role = MsgRole::Tool;
        let msgs = convert(vec![msg], false);
        assert_eq!(msgs[0].role.as_deref(), Some("tool"));
        assert_eq!(msgs[0].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(msgs[0].name.as_deref(), Some("get_weather"));
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("sunny")
        );
    }

    #[test]
    fn two_tool_results_in_one_message_become_two_tool_messages() {
        // Parallel tool calls leave one `MsgRole::Tool` message carrying several
        // `ToolResultBlock`s. DashScope accepts a single `tool_call_id` per tool
        // message, so both results must be fanned out instead of dropping all
        // but the first.
        let msg = Msg::tool_blocks(vec![
            agentscope_core::ToolResultBlock::new(
                "call_1",
                "get_weather",
                vec![ContentBlock::Text(TextBlock::new("sunny"))],
            ),
            agentscope_core::ToolResultBlock::new(
                "call_2",
                "get_weather",
                vec![ContentBlock::Text(TextBlock::new("rainy"))],
            ),
        ]);
        let msgs = convert(vec![msg.clone()], false);
        assert_eq!(msgs.len(), 2, "both parallel results must reach the wire");
        assert_eq!(msgs[0].role.as_deref(), Some("tool"));
        assert_eq!(msgs[0].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(msgs[0].name.as_deref(), Some("get_weather"));
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("sunny")
        );
        assert_eq!(msgs[1].role.as_deref(), Some("tool"));
        assert_eq!(msgs[1].tool_call_id.as_deref(), Some("call_2"));
        assert_eq!(msgs[1].name.as_deref(), Some("get_weather"));
        assert_eq!(
            msgs[1].content.as_ref().and_then(|c| c.as_text()),
            Some("rainy")
        );
        // The multimodal path fans out the same way.
        let multimodal = convert(vec![msg.clone()], true);
        assert_eq!(multimodal.len(), 2);
        assert_eq!(multimodal[0].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(multimodal[1].tool_call_id.as_deref(), Some("call_2"));
        // The canonical history keeps its single multi-result message.
        assert_eq!(msg.content.len(), 2);
    }

    #[test]
    fn an_explicit_cache_directive_stays_on_the_last_split_tool_result() {
        let msg = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![
                ContentBlock::ToolResult(agentscope_core::ToolResultBlock::new(
                    "call_1",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("sunny"))],
                )),
                ContentBlock::ToolResult(agentscope_core::ToolResultBlock::new(
                    "call_2",
                    "get_weather",
                    vec![ContentBlock::Text(TextBlock::new("rainy"))],
                )),
            ])
            .metadata_entry("_cache_control", serde_json::json!(true))
            .build();
        let value = serde_json::to_value(convert(vec![msg], false)).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 2);
        assert_eq!(
            value[0]["content"],
            serde_json::json!("sunny"),
            "earlier parallel results must stay unmarked: {value}"
        );
        assert_eq!(
            value[1]["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"}),
            "the cache boundary stays on the last result: {value}"
        );
    }

    #[test]
    fn a_single_tool_result_message_is_not_split() {
        let msgs = convert(vec![Msg::tool("call_1", "get_weather", "sunny")], false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn base64_image_becomes_data_url_part_in_multimodal_mode() {
        let mut msg = Msg::user("look");
        std::sync::Arc::make_mut(&mut msg.content).push(ContentBlock::Image(ImageBlock::new(
            Source::Base64(agentscope_core::Base64Source::new("image/png", "AAAA")),
        )));
        let msgs = convert(vec![msg], false);
        match msgs[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => {
                assert_eq!(parts.len(), 2);
                assert_eq!(parts[0].text.as_deref(), Some("look"));
                assert_eq!(
                    parts[1].image.as_deref(),
                    Some("data:image/png;base64,AAAA")
                );
            }
            other => panic!("expected parts, got {other:?}"),
        }
    }

    #[test]
    fn force_multimodal_uses_part_list_for_text_only_messages() {
        let msgs = convert(vec![user("hi")], true);
        match msgs[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => {
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0].text.as_deref(), Some("hi"));
            }
            other => panic!("expected parts, got {other:?}"),
        }
    }

    #[test]
    fn multimodal_tool_result_keeps_its_media_parts() {
        // Java `DashScopeMultiAgentFormatter` / multimodal path: a tool result
        // carrying media must stay a `tool` message whose content is a part
        // list, not a flattened string (otherwise the image is lost).
        let result = agentscope_core::ToolResultBlock::new(
            "call_1",
            "get_image",
            vec![
                ContentBlock::Text(TextBlock::new("here")),
                ContentBlock::Image(ImageBlock::new(Source::Base64(
                    agentscope_core::Base64Source::new("image/png", "AAAA"),
                ))),
            ],
        );
        let mut msg = Msg::tool("call_1", "get_image", "");
        msg.content = vec![ContentBlock::ToolResult(result)].into();
        let msgs = convert(vec![msg], true);
        assert_eq!(msgs[0].role.as_deref(), Some("tool"));
        assert_eq!(msgs[0].tool_call_id.as_deref(), Some("call_1"));
        match msgs[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => {
                assert_eq!(parts[0].text.as_deref(), Some("here"));
                assert_eq!(
                    parts[1].image.as_deref(),
                    Some("data:image/png;base64,AAAA")
                );
            }
            other => panic!("expected parts, got {other:?}"),
        }
    }

    #[test]
    fn thinking_blocks_are_dropped_from_the_text_content_but_replayed_as_reasoning() {
        let mut msg = Msg::user("x");
        std::sync::Arc::make_mut(&mut msg.content).push(ContentBlock::Thinking(
            agentscope_core::ThinkingBlock::new("secret"),
        ));
        let msgs = convert(vec![msg], false);
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("x")
        );
        // A user turn has no reasoning channel: the thinking stays out of the request.
        assert!(!serde_json::to_string(&msgs[0]).unwrap().contains("secret"));
    }

    #[test]
    fn an_assistant_thinking_block_round_trips_as_reasoning_content() {
        // Thinking-history replay is opt-in (`preserve_thinking`): DashScope only
        // accepts it on models documented for it, so the default drops the reasoning
        // and an explicit opt-in replays it as `reasoning_content` (both wire shapes).
        for force_multimodal in [false, true] {
            let mut msg = Msg::assistant("answer");
            std::sync::Arc::make_mut(&mut msg.content).insert(
                0,
                ContentBlock::Thinking(agentscope_core::ThinkingBlock::new("let me think")),
            );

            let off = convert(vec![msg.clone()], force_multimodal);
            assert_eq!(
                off[0].reasoning_content, None,
                "force_multimodal={force_multimodal}"
            );
            let wire = serde_json::to_value(&off[0]).unwrap();
            assert!(wire.get("reasoning_content").is_none());

            let msgs = convert_with_preserve_thinking(vec![msg], force_multimodal, true);
            assert_eq!(
                msgs[0].reasoning_content.as_deref(),
                Some("let me think"),
                "force_multimodal={force_multimodal}"
            );
            let wire = serde_json::to_value(&msgs[0]).unwrap();
            assert_eq!(wire["reasoning_content"], serde_json::json!("let me think"));
            // The visible content never carries the reasoning text.
            assert!(!msgs[0]
                .content
                .as_ref()
                .map(|c| c.text_joined())
                .unwrap_or_default()
                .contains("let me think"));
        }
    }

    #[test]
    fn thinking_replay_with_tool_calls_keeps_reasoning_and_tool_calls() {
        let mut msg = Msg::assistant("");
        std::sync::Arc::make_mut(&mut msg.content).insert(
            0,
            ContentBlock::Thinking(agentscope_core::ThinkingBlock::new("Need weather.")),
        );
        std::sync::Arc::make_mut(&mut msg.content).push(ContentBlock::ToolUse(ToolUseBlock::new(
            "call_think",
            "get_weather",
            agentscope_core::JsonMap::new(),
        )));

        let msgs = convert_with_preserve_thinking(vec![msg], false, true);
        assert_eq!(msgs[0].reasoning_content.as_deref(), Some("Need weather."));
        assert_eq!(msgs[0].content.as_ref().and_then(|c| c.as_text()), Some(""));
        assert_eq!(
            msgs[0].tool_calls.as_ref().map(|calls| calls.len()),
            Some(1)
        );
    }

    #[test]
    fn thinking_replay_skips_empty_thinking_and_non_assistant_roles() {
        let mut empty = Msg::assistant("answer");
        std::sync::Arc::make_mut(&mut empty.content).insert(
            0,
            ContentBlock::Thinking(agentscope_core::ThinkingBlock::new("")),
        );
        for force_multimodal in [false, true] {
            assert_eq!(
                convert_with_preserve_thinking(vec![empty.clone()], force_multimodal, true)[0]
                    .reasoning_content,
                None,
                "force_multimodal={force_multimodal}"
            );
        }

        // A non-assistant turn has no reasoning channel even when replay is enabled.
        let tool_result = agentscope_core::ToolResultBlock::new(
            "call_think",
            "get_weather",
            vec![ContentBlock::Text(TextBlock::new("sunny"))],
        );
        let mut tool = Msg::tool("call_think", "get_weather", "sunny");
        tool.content = vec![
            ContentBlock::ToolResult(tool_result),
            ContentBlock::Thinking(agentscope_core::ThinkingBlock::new("stray")),
        ]
        .into();
        for force_multimodal in [false, true] {
            let msgs = convert_with_preserve_thinking(vec![tool.clone()], force_multimodal, true);
            assert_eq!(msgs[0].role.as_deref(), Some("tool"));
            assert_eq!(
                msgs[0].reasoning_content, None,
                "force_multimodal={force_multimodal}"
            );
        }
    }

    #[test]
    fn a_tool_result_without_a_name_is_completed_from_the_assistant_turn() {
        // A `tool` message without `name` serialized the field away and the chat
        // template rejected the request ("'dict object' has no attribute 'name'").
        let mut assistant = Msg::assistant("");
        std::sync::Arc::make_mut(&mut assistant.content).push(ContentBlock::ToolUse(
            ToolUseBlock::new("call_1", "get_weather", agentscope_core::JsonMap::new()),
        ));
        let mut result = agentscope_core::ToolResultBlock::new(
            "call_1",
            "",
            vec![ContentBlock::Text(TextBlock::new("sunny"))],
        );
        result.name = None;
        let mut tool = Msg::tool("call_1", "", "");
        tool.content = vec![ContentBlock::ToolResult(result)].into();

        let msgs = convert(vec![assistant, tool], false);
        assert_eq!(msgs[1].role.as_deref(), Some("tool"));
        assert_eq!(msgs[1].name.as_deref(), Some("get_weather"));
        assert_eq!(msgs[1].tool_call_id.as_deref(), Some("call_1"));
        let wire = serde_json::to_value(&msgs[1]).unwrap();
        assert_eq!(wire["name"], serde_json::json!("get_weather"));
        assert_eq!(wire["tool_call_id"], serde_json::json!("call_1"));
    }

    #[test]
    fn a_tool_message_that_cannot_be_named_is_refused() {
        // Neither the record nor the history can supply the identity: refuse it
        // instead of emitting a shape the template rejects.
        let mut result = agentscope_core::ToolResultBlock::new(
            "call_9",
            "",
            vec![ContentBlock::Text(TextBlock::new("x"))],
        );
        result.name = None;
        let mut tool = Msg::tool("call_9", "", "");
        tool.content = vec![ContentBlock::ToolResult(result)].into();
        let err = to_dashscope_messages(vec![tool], false)
            .expect_err("a nameless tool message must not be sent");
        let text = format!("{err}");
        assert!(text.contains("name and tool_call_id"), "{text}");

        // A tool-role message with no tool result at all is refused too.
        let mut empty = Msg::assistant("");
        empty.role = MsgRole::Tool;
        empty.content = vec![ContentBlock::Text(TextBlock::new("orphan"))].into();
        let err = to_dashscope_messages(vec![empty], true).expect_err("no tool_call_id");
        assert!(format!("{err}").contains("tool-role message"), "{err}");
    }

    #[test]
    fn a_declared_mime_type_wins_over_a_missing_extension() {
        // A signed CDN link has no file extension; the MIME hint already says the
        // type, so the extension check must not reject it (it fell back to a text
        // placeholder before).
        let mut msg = Msg::user("look");
        std::sync::Arc::make_mut(&mut msg.content).push(ContentBlock::Image(ImageBlock::new(
            Source::Url(agentscope_core::URLSource {
                url: "https://cdn.example.com/render?id=42".to_string(),
                mime_type: Some("image/png".to_string()),
            }),
        )));
        let msgs = convert(vec![msg], false);
        match msgs[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => assert_eq!(
                parts[1].image.as_deref(),
                Some("https://cdn.example.com/render?id=42")
            ),
            other => panic!("expected parts, got {other:?}"),
        }
    }

    #[test]
    fn tools_and_tool_choice_conversion() {
        let schema = ToolSchema::new("search", "search the web").parameters(
            serde_json::json!({"type": "object"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let tools = to_dashscope_tools(vec![schema]);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_type, "function");
        assert_eq!(tools[0].function.name, "search");

        assert_eq!(
            to_tool_choice_value(&ToolChoice::Auto),
            serde_json::json!("auto")
        );
        assert_eq!(
            to_tool_choice_value(&ToolChoice::None),
            serde_json::json!("none")
        );
        assert_eq!(
            to_tool_choice_value(&ToolChoice::Required),
            serde_json::json!("auto")
        );
        assert_eq!(
            to_tool_choice_value(&ToolChoice::Specific {
                tool_name: "search".to_string()
            }),
            serde_json::json!({"type": "function", "function": {"name": "search"}})
        );
    }

    #[test]
    fn build_request_merges_options_and_marks_streaming() {
        let runtime = GenerateOptions {
            temperature: Some(0.2),
            stream: Some(true),
            ..Default::default()
        };
        let defaults = GenerateOptions {
            temperature: Some(0.9),
            max_tokens: Some(256),
            ..Default::default()
        };
        let req = build_request(
            "qwen-plus",
            convert(vec![user("hi")], false),
            true,
            &runtime,
            &defaults,
            Vec::new(),
            None,
            false,
        );
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["model"], serde_json::json!("qwen-plus"));
        assert_eq!(
            value["parameters"]["result_format"],
            serde_json::json!("message")
        );
        assert_eq!(
            value["parameters"]["incremental_output"],
            serde_json::json!(true)
        );
        assert_eq!(value["parameters"]["temperature"], serde_json::json!(0.2));
        assert_eq!(value["parameters"]["max_tokens"], serde_json::json!(256));
        assert_eq!(
            value["input"]["messages"][0]["content"],
            serde_json::json!("hi")
        );
    }

    #[test]
    fn build_request_maps_reasoning_effort() {
        let runtime = GenerateOptions {
            reasoning_effort: Some("high".to_string()),
            ..Default::default()
        };
        let req = build_request(
            "qwen3-max",
            convert(vec![user("hi")], false),
            false,
            &runtime,
            &GenerateOptions::default(),
            Vec::new(),
            None,
            false,
        );
        let value = serde_json::to_value(&req).unwrap();
        assert_eq!(
            value["parameters"]["reasoning_effort"],
            serde_json::json!("high")
        );

        // Absent by default.
        let req = build_request(
            "qwen3-max",
            convert(vec![user("hi")], false),
            false,
            &GenerateOptions::default(),
            &GenerateOptions::default(),
            Vec::new(),
            None,
            false,
        );
        let value = serde_json::to_value(&req).unwrap();
        assert!(value["parameters"].get("reasoning_effort").is_none());
    }

    #[test]
    fn metadata_cache_control_marks_content_not_message() {
        let msg = Msg::builder()
            .role(MsgRole::User)
            .content(vec![ContentBlock::Text(TextBlock::new("hello"))])
            .metadata_entry("_cache_control", serde_json::json!(true))
            .build();
        let msgs = convert(vec![msg], false);
        let value = serde_json::to_value(&msgs[0]).unwrap();
        // The marker must live inside the content block, not at message level.
        assert!(value.get("cache_control").is_none());
        assert_eq!(
            value["content"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
        assert_eq!(value["content"][0]["text"], serde_json::json!("hello"));
    }

    #[test]
    fn automatic_cache_control_marks_final_and_system_messages() {
        let msgs = vec![
            Msg::builder()
                .role(MsgRole::System)
                .content(vec![ContentBlock::Text(TextBlock::new("sys"))])
                .build(),
            user("hello"),
        ];
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let converted = convert_with_options(msgs, false, &options);
        let value = serde_json::to_value(&converted).unwrap();
        assert_eq!(
            value[0]["content"][0]["cache_control"]["type"],
            serde_json::json!("ephemeral")
        );
        assert_eq!(
            value[1]["content"][0]["cache_control"]["type"],
            serde_json::json!("ephemeral")
        );
    }

    #[test]
    fn automatic_cache_control_skips_a_false_projection_and_lands_on_durable_history() {
        // The harness marks transient tail projections `_cache_control = false`; the
        // automatic breakpoint must land on the durable message before them (#4555).
        let projection = Msg::builder()
            .role(MsgRole::User)
            .content(vec![ContentBlock::Text(TextBlock::new(
                "runtime projection",
            ))])
            .metadata_entry("_cache_control", serde_json::json!(false))
            .build();
        let options = GenerateOptions {
            cache_control: Some(true),
            ..Default::default()
        };
        let converted = convert_with_options(vec![user("hello"), projection], false, &options);
        let value = serde_json::to_value(&converted).unwrap();
        assert_eq!(
            value[0]["content"][0]["cache_control"]["type"],
            serde_json::json!("ephemeral"),
            "the durable message must carry the breakpoint: {value}"
        );
        assert_eq!(
            value[1]["content"],
            serde_json::json!("runtime projection"),
            "the trailing projection must stay unmarked: {value}"
        );
    }

    #[test]
    fn automatic_cache_control_disabled_by_default() {
        let msgs = vec![user("hello")];
        let converted = convert_with_options(msgs, false, &GenerateOptions::default());
        let value = serde_json::to_value(&converted).unwrap();
        assert!(value[0]["content"][0].get("cache_control").is_none());
    }

    // ── Multi-agent formatting ──────────────────────────────────────────────

    fn named(text: &str, name: &str) -> Msg {
        Msg::builder()
            .role(agentscope_core::MsgRole::Assistant)
            .name(name)
            .text_content(text)
            .build()
    }

    #[test]
    fn multi_agent_text_mode_merges_groups_with_history_tags() {
        let messages = vec![
            Msg::system("be nice"),
            named("thinking", "Alice"),
            named("more", "Alice"),
            Msg::tool("call-1", "search", "42"),
        ];
        let out = convert_multi_agent(messages, false, "PROMPT", &GenerateOptions::default());
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role.as_deref(), Some("system"));
        assert_eq!(
            out[0].content.as_ref().and_then(|c| c.as_text()),
            Some("be nice")
        );
        assert_eq!(out[1].role.as_deref(), Some("user"));
        let merged = out[1].content.as_ref().and_then(|c| c.as_text()).unwrap();
        assert_eq!(
            merged,
            "PROMPT<history>\nAlice: thinking\nAlice: more\n</history>"
        );
        assert_eq!(out[2].role.as_deref(), Some("tool"));
        assert_eq!(out[2].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(
            out[2].content.as_ref().and_then(|c| c.as_text()),
            Some("42")
        );
    }

    #[test]
    fn multi_agent_text_mode_keeps_images_as_extra_parts() {
        let messages = vec![Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("look")),
            ContentBlock::Image(ImageBlock::new(Source::Base64(
                agentscope_core::Base64Source::new("image/png", "QUJD"),
            ))),
        ])];
        let out = convert_multi_agent(messages, false, "", &GenerateOptions::default());
        let parts = match out[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => parts,
            other => panic!("expected parts, got {other:?}"),
        };
        assert_eq!(parts.len(), 2);
        assert!(parts[0]
            .text
            .as_deref()
            .unwrap()
            .contains("Unknown: [Image]"));
        assert!(parts[1]
            .image
            .as_deref()
            .unwrap()
            .starts_with("data:image/png;base64,"));
    }

    #[test]
    fn multi_agent_multimodal_mode_flushes_text_around_media() {
        let messages = vec![Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("look")),
            ContentBlock::Image(ImageBlock::new(Source::Base64(
                agentscope_core::Base64Source::new("image/png", "QUJD"),
            ))),
            ContentBlock::Text(TextBlock::new("done")),
        ])];
        let out = convert_multi_agent(messages, true, "PROMPT", &GenerateOptions::default());
        let parts = match out[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => parts,
            other => panic!("expected parts, got {other:?}"),
        };
        // text(prompt+tag+first line) | image | text(second line + closing tag)
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts[0].text.as_deref(),
            Some("PROMPT<history>\nUnknown: look")
        );
        assert!(parts[1].image.is_some());
        assert_eq!(parts[2].text.as_deref(), Some("Unknown: done\n</history>"));
    }

    #[test]
    fn multi_agent_tool_group_keeps_assistant_tool_calls_and_results() {
        let assistant = Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
            "call-1",
            "search",
            agentscope_core::JsonMap::new(),
        ))]);
        let out = convert_multi_agent(
            vec![assistant, Msg::tool("call-1", "search", "42")],
            false,
            "PROMPT",
            &GenerateOptions::default(),
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role.as_deref(), Some("assistant"));
        assert_eq!(
            out[0].tool_calls.as_ref().unwrap()[0]
                .function
                .as_ref()
                .unwrap()
                .name,
            "search"
        );
        assert_eq!(out[1].role.as_deref(), Some("tool"));
    }

    #[test]
    fn multi_agent_tool_sequence_replays_thinking_only_when_opted_in() {
        let mut assistant = Msg::assistant("");
        std::sync::Arc::make_mut(&mut assistant.content).insert(
            0,
            ContentBlock::Thinking(agentscope_core::ThinkingBlock::new("Need weather.")),
        );
        std::sync::Arc::make_mut(&mut assistant.content).push(ContentBlock::ToolUse(
            ToolUseBlock::new("call-think", "get_weather", agentscope_core::JsonMap::new()),
        ));
        let messages = vec![assistant, Msg::tool("call-think", "get_weather", "sunny")];

        let off = to_multi_agent_messages(
            messages.clone(),
            false,
            "PROMPT",
            &GenerateOptions::default(),
        )
        .unwrap();
        assert_eq!(off[0].reasoning_content, None);

        let on = to_multi_agent_messages_with_preserve_thinking(
            messages,
            false,
            "PROMPT",
            &GenerateOptions::default(),
            true,
        )
        .unwrap();
        assert_eq!(on[0].reasoning_content.as_deref(), Some("Need weather."));
        assert_eq!(on[0].tool_calls.as_ref().map(|calls| calls.len()), Some(1));
    }

    // ---- Document input (qwen-long `fileid://`) ---------------------------

    fn document_msg(file_id: &str) -> Msg {
        Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("Summarise this")),
            ContentBlock::Document(
                agentscope_core::DocumentBlock::builder()
                    .source(Source::FileId(agentscope_core::FileIdSource::new(
                        "dashscope",
                        file_id,
                    )))
                    .name("report.pdf")
                    .mime_type("application/pdf")
                    .build(),
            ),
        ])
    }

    fn url_document_msg(url: &str, strategy: Option<&str>) -> Msg {
        let mut builder = agentscope_core::DocumentBlock::builder()
            .source(Source::Url(agentscope_core::URLSource::new(url)))
            .name("report.pdf")
            .mime_type("application/pdf");
        if let Some(strategy) = strategy {
            let mut metadata = agentscope_core::JsonMap::new();
            metadata.insert(
                "file_parsing_strategy".to_string(),
                serde_json::json!(strategy),
            );
            builder = builder.metadata(metadata);
        }
        Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("Summarise this")),
            ContentBlock::Document(builder.build()),
        ])
    }

    #[test]
    fn a_url_document_becomes_a_doc_url_part_on_the_user_turn() {
        let msgs = convert(
            vec![url_document_msg(
                "https://example.com/report.pdf",
                Some("text_only"),
            )],
            false,
        );
        assert_eq!(msgs.len(), 1);
        let parts = match msgs[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => parts,
            other => panic!("expected content parts, got {other:?}"),
        };
        assert_eq!(parts.len(), 2);
        // A document turn needs a type discriminator on every one of its parts.
        assert_eq!(parts[0].part_type.as_deref(), Some("text"));
        assert_eq!(parts[0].text.as_deref(), Some("Summarise this"));
        assert_eq!(parts[1].part_type.as_deref(), Some("doc_url"));
        assert_eq!(
            parts[1].doc_url.as_deref(),
            Some(["https://example.com/report.pdf".to_string()].as_slice())
        );
        assert_eq!(parts[1].file_parsing_strategy.as_deref(), Some("text_only"));
    }

    #[test]
    fn a_local_or_foreign_document_degrades_to_a_text_reference() {
        // `file://` cannot be fetched by DashScope: the turn keeps the content-part shape a URL
        // document asks for, but the part itself degrades to a reference (Java throws here; a
        // formatter that throws would break every later turn of the session).
        let local = convert(
            vec![url_document_msg("file:///tmp/report.pdf", None)],
            false,
        );
        let parts = match local[0].content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => parts,
            other => panic!("expected content parts, got {other:?}"),
        };
        assert_eq!(parts.len(), 2);
        let reference = parts[1].text.as_deref().expect("degraded reference");
        assert!(reference.contains("[document: report.pdf"), "{reference}");

        // A file id issued by another provider has no DashScope channel either.
        let foreign = Msg::user_blocks(vec![ContentBlock::Document(
            agentscope_core::DocumentBlock::builder()
                .source(Source::FileId(agentscope_core::FileIdSource::new(
                    "openai", "file-1",
                )))
                .name("report.pdf")
                .build(),
        )]);
        let msgs = convert(vec![foreign], false);
        assert_eq!(msgs.len(), 1, "no fileid:// directive expected: {msgs:?}");
        let text = msgs[0].content.as_ref().and_then(|c| c.as_text()).unwrap();
        assert!(text.contains("provider file id: file-1"), "{text}");
    }

    #[test]
    fn more_than_ten_document_urls_are_rejected() {
        let messages: Vec<Msg> = (0..11)
            .map(|i| url_document_msg(&format!("https://example.com/{i}.pdf"), None))
            .collect();
        let error = to_dashscope_messages(messages, false).unwrap_err();
        assert!(
            error.to_string().contains("at most 10 document URLs"),
            "{error}"
        );
    }

    #[test]
    fn url_documents_are_rejected_on_the_multimodal_endpoint() {
        let error = to_dashscope_messages(
            vec![url_document_msg("https://example.com/report.pdf", None)],
            true,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("text-generation endpoint"),
            "{error}"
        );
    }

    #[test]
    fn text_merge_renders_audio_as_a_link() {
        let group = vec![Msg::builder()
            .role(MsgRole::User)
            .name("Alice")
            .content(vec![
                ContentBlock::Text(TextBlock::new("listen")),
                ContentBlock::Audio(
                    agentscope_core::AudioBlock::builder()
                        .source(Source::Url(agentscope_core::URLSource::new(
                            "https://example.com/audio1.mp3",
                        )))
                        .build(),
                ),
            ])
            .build()];
        let merged = merge_conversation(&group, "PROMPT\n");
        let text = match merged.content.as_ref().unwrap() {
            DashScopeContent::Text(text) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        };
        assert!(text.contains("Alice: listen"), "{text}");
        assert!(!text.contains("[Audio - processing failed]"), "{text}");
        assert!(
            text.contains("[Audio: https://example.com/audio1.mp3"),
            "{text}"
        );
    }

    #[test]
    fn text_merge_does_not_validate_audio_url_extensions() {
        let group = vec![Msg::builder()
            .role(MsgRole::User)
            .name("Bob")
            .content(vec![ContentBlock::Audio(
                agentscope_core::AudioBlock::builder()
                    .source(Source::Url(agentscope_core::URLSource::new(
                        "https://cdn.example.com/signed/xyz?token=1",
                    )))
                    .build(),
            )])
            .build()];
        let merged = merge_conversation(&group, "PROMPT\n");
        let text = match merged.content.as_ref().unwrap() {
            DashScopeContent::Text(text) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        };
        assert!(
            text.contains("[Audio: https://cdn.example.com/signed/xyz"),
            "{text}"
        );
    }

    #[test]
    fn a_merged_agent_group_keeps_the_document_as_a_doc_url_part() {
        let group = vec![Msg::builder()
            .role(MsgRole::User)
            .name("Alice")
            .content(vec![
                ContentBlock::Text(TextBlock::new("read this")),
                ContentBlock::Document(
                    agentscope_core::DocumentBlock::builder()
                        .source(Source::Url(agentscope_core::URLSource::new(
                            "https://example.com/report.pdf",
                        )))
                        .build(),
                ),
            ])
            .build()];
        let merged = merge_conversation(&group, "PROMPT\n");
        let parts = match merged.content.as_ref().unwrap() {
            DashScopeContent::Parts(parts) => parts,
            other => panic!("expected content parts, got {other:?}"),
        };
        assert!(parts[0].part_type.as_deref() == Some("text"));
        assert_eq!(parts[1].part_type.as_deref(), Some("doc_url"));
        assert!(parts[0]
            .text
            .as_deref()
            .unwrap()
            .contains("Alice: [Document]"));
    }

    #[test]
    fn document_block_emits_file_id_system_message_before_the_turn() {
        let msgs = convert(vec![document_msg("file-abc")], false);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role.as_deref(), Some("system"));
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("fileid://file-abc")
        );
        assert_eq!(msgs[1].role.as_deref(), Some("user"));
        // The turn stays self-describing: the file-id document is also named as a reference
        // (Java `DashScopeMessageConverter#extractTextContent`).
        let text = msgs[1]
            .content
            .as_ref()
            .and_then(|c| c.as_text())
            .expect("plain text turn");
        assert!(text.starts_with("Summarise this"), "{text}");
        assert!(
            text.contains("provider file id: file-abc (dashscope)"),
            "{text}"
        );
    }

    #[test]
    fn document_block_keeps_cache_directives_aligned() {
        let options = GenerateOptions::builder().cache_control(true).build();
        let msgs = convert_with_options(vec![document_msg("file-abc")], false, &options);
        assert_eq!(msgs.len(), 2);
        // The injected directive stays a plain string message: it is skipped by
        // automatic cache placement, so it is never rewritten into content parts.
        assert_eq!(msgs[0].role.as_deref(), Some("system"));
        assert_eq!(
            msgs[0].content.as_ref().and_then(|c| c.as_text()),
            Some("fileid://file-abc")
        );
        // The turn itself still receives the automatic marker.
        match msgs[1].content.as_ref().expect("content") {
            DashScopeContent::Parts(parts) => {
                assert!(parts.iter().any(|p| p.cache_control.is_some()), "{parts:?}");
            }
            other => panic!("expected marked parts, got {other:?}"),
        }
    }

    #[test]
    fn document_block_on_non_user_turn_is_left_alone() {
        // ASSISTANT/TOOL accept arbitrary blocks for back-compat; a document there
        // is aberrant input and must neither be mapped nor rejected.
        let assistant = Msg::assistant_blocks(vec![
            ContentBlock::Text(TextBlock::new("reply")),
            ContentBlock::Document(agentscope_core::DocumentBlock::new(Source::Url(
                agentscope_core::URLSource::new("https://example.com/a.pdf"),
            ))),
        ]);
        let msgs = convert(vec![assistant], false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role.as_deref(), Some("assistant"));
    }

    #[test]
    fn a_base64_document_degrades_to_a_text_reference() {
        // A Base64 payload has no DashScope channel: it stays visible as a reference instead of
        // failing the whole turn (Java `appendDocumentMessages` throws here).
        let msg = Msg::user_blocks(vec![ContentBlock::Document(
            agentscope_core::DocumentBlock::builder()
                .source(Source::Base64(agentscope_core::Base64Source::new(
                    "application/pdf",
                    "QUJD",
                )))
                .name("report.pdf")
                .mime_type("application/pdf")
                .build(),
        )]);
        let msgs = convert(vec![msg], false);
        assert_eq!(msgs.len(), 1, "no fileid:// directive expected: {msgs:?}");
        let text = msgs[0].content.as_ref().and_then(|c| c.as_text()).unwrap();
        assert!(text.contains("inline base64"), "{text}");
    }

    #[test]
    fn multi_agent_document_block_emits_file_id_system_message() {
        let out = convert_multi_agent(
            vec![document_msg("file-abc")],
            false,
            "PROMPT",
            &GenerateOptions::default(),
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role.as_deref(), Some("system"));
        assert_eq!(
            out[0].content.as_ref().and_then(|c| c.as_text()),
            Some("fileid://file-abc")
        );
        assert_eq!(out[1].role.as_deref(), Some("user"));
        let merged = out[1].content.as_ref().and_then(|c| c.as_text()).unwrap();
        assert!(merged.contains("Summarise this"), "{merged}");
    }
}
