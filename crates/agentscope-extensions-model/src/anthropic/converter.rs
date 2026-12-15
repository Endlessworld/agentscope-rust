//! Conversion between AgentScope [`Msg`]/[`ToolSchema`] and the Anthropic
//! Messages wire format.
//!
//! Merges the responsibilities of the Java formatter classes:
//!
//! | Java | Rust |
//! |---|---|
//! | `AnthropicChatFormatter` / `AnthropicBaseFormatter` | [`build_request`] / [`ChatFormatOptions`] |
//! | `AnthropicMessageConverter` | [`to_anthropic_messages`] |
//! | `AnthropicToolsHelper` | [`to_anthropic_tools`], [`to_anthropic_tools_with_server`], [`to_tool_choice`], [`apply_extra_body_params`] |
//! | `AnthropicServerToolHelper` (declaration side) | [`crate::anthropic::server_tool`] |
//! | `AnthropicMediaConverter` | [`image_content_block`] |
//! | `AnthropicConversationMerger` | [`merge_conversation`] (used by the multi-agent formatter) |
//!
//! Anthropic has three requirements the OpenAI shape does not:
//! 1. The system prompt travels in the top-level `system` field, not as a message.
//! 2. Tool results must be `user` messages; consecutive client tool results are
//!    merged into a single `user` message so parallel tool batches survive.
//! 3. A `user`/`assistant` message may not be emitted empty, so every branch
//!    drops messages whose converted block list came out empty.

use agentscope_core::{
    convert_tool_result_to_string, determine_media_type, extract_text_content, file_to_base64,
    is_local_file, resolve_mime_type, validate_image_extension, ContentBlock, DataBlock,
    DocumentBlock, Error, GenerateOptions, HintBlock, ImageBlock, Msg, MsgRole, Result, Source,
    ToolChoice, ToolResultBlock, ToolResultState, ToolSchema, ToolUseBlock,
};

use super::dto::{
    AnthropicCacheControl, AnthropicCitationsConfig, AnthropicContentBlock, AnthropicDocumentBlock,
    AnthropicDocumentSource, AnthropicImageBlock, AnthropicImageSource, AnthropicMessage,
    AnthropicRequest, AnthropicServerToolUseBlock, AnthropicTextBlock, AnthropicThinkingBlock,
    AnthropicTool, AnthropicToolChoice, AnthropicToolEntry, AnthropicToolResultBlock,
    AnthropicToolResultContent, AnthropicToolUseBlock, SystemPrompt,
};
use super::parser::{METADATA_SERVER_TOOL_RESULT, METADATA_THINKING_SIGNATURE};
use super::server_tool::AnthropicServerTool;
use crate::common::tool_search;

/// Per-request formatting switches derived from [`GenerateOptions`].
#[derive(Debug, Clone, Default)]
pub struct ChatFormatOptions {
    /// Whether `cache_control: {"type":"ephemeral"}` markers should be emitted.
    pub cache_control: bool,
    /// Optional TTL applied to those markers (e.g. `"1h"`).
    pub cache_ttl: Option<String>,
}

impl ChatFormatOptions {
    /// Derives the switches from the effective generation options.
    pub fn from_options(options: &GenerateOptions, cache_ttl: Option<&str>) -> Self {
        Self {
            cache_control: options.cache_control == Some(true),
            cache_ttl: cache_ttl.filter(|t| !t.is_empty()).map(str::to_string),
        }
    }

    fn marker(&self) -> AnthropicCacheControl {
        AnthropicCacheControl::ephemeral(self.cache_ttl.as_deref())
    }
}

/// Maps an AgentScope role to an Anthropic role string.
///
/// Anthropic only accepts `user`/`assistant`; `system` and `tool` collapse to
/// `user` (the same mapping as `AnthropicMessageConverter#convertRole`).
pub fn role_str(role: MsgRole) -> &'static str {
    match role {
        MsgRole::Assistant => "assistant",
        MsgRole::User | MsgRole::System | MsgRole::Tool => "user",
    }
}

/// Extracts the system prompt from a leading [`MsgRole::System`] message.
///
/// Mirrors `AnthropicMessageConverter#extractSystemMessage`: only the first
/// message is inspected and only its text blocks contribute.
pub fn extract_system_message(messages: &[Msg]) -> Option<String> {
    let first = messages.first()?;
    if first.role != MsgRole::System {
        return None;
    }
    let text = first
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Wraps the system prompt into the request `system` field, marking it for
/// prompt caching when requested.
pub fn system_prompt(text: &str, fmt: &ChatFormatOptions) -> SystemPrompt {
    system_prompt_blocks(std::slice::from_ref(&text.to_string()), None, fmt)
}

/// Wraps a split system prompt, putting the cache breakpoint on the stable prefix only.
///
/// `prefix_blocks` is the number of leading blocks that do not change between requests
/// ([`Msg::system_cache_prefix_blocks`]). `None` caches the message as a whole (the previous
/// behaviour); `Some(0)` caches nothing, because everything after the breakpoint is volatile
/// and a breakpoint there would be invalidated by the next request (#4518).
pub fn system_prompt_blocks(
    blocks: &[String],
    prefix_blocks: Option<usize>,
    fmt: &ChatFormatOptions,
) -> SystemPrompt {
    system_prompt_blocks_with_cache(blocks, prefix_blocks, fmt, fmt.cache_control)
}

fn system_prompt_blocks_with_cache(
    blocks: &[String],
    prefix_blocks: Option<usize>,
    fmt: &ChatFormatOptions,
    cache_system: bool,
) -> SystemPrompt {
    if !cache_system {
        return SystemPrompt::Text(blocks.join("\n"));
    }
    let prefix = prefix_blocks.unwrap_or(blocks.len()).min(blocks.len());
    SystemPrompt::Blocks(
        blocks
            .iter()
            .enumerate()
            .map(|(index, text)| AnthropicTextBlock {
                text: text.clone(),
                cache_control: (index + 1 == prefix).then(|| fmt.marker()),
                citations: None,
            })
            .collect(),
    )
}

/// Builds the request `system` field from the leading System message, honouring its split.
fn system_field(messages: &[Msg], fmt: &ChatFormatOptions) -> Option<SystemPrompt> {
    let first = messages.first()?;
    if first.role != MsgRole::System {
        return None;
    }
    let blocks: Vec<String> = first
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    if blocks.iter().all(|text| text.trim().is_empty()) {
        return None;
    }
    // An explicit `_cache_control` on the leading system message overrides the request-level
    // switch (#4555).
    let cache_system = metadata_cache_directive(first).unwrap_or(fmt.cache_control);
    Some(system_prompt_blocks_with_cache(
        &blocks,
        first.system_cache_prefix_blocks(),
        fmt,
        cache_system,
    ))
}

/// Converts a media [`Source`] into an Anthropic image source.
///
/// Local files are inlined as base64 (Anthropic cannot read the client
/// filesystem); remote URLs are forwarded verbatim.
pub fn image_source(source: &Source) -> Result<AnthropicImageSource> {
    match source {
        Source::Base64(b64) => Ok(AnthropicImageSource::Base64 {
            media_type: if b64.media_type.trim().is_empty() {
                "image/png".to_string()
            } else {
                b64.media_type.clone()
            },
            data: b64.data.clone(),
        }),
        Source::Url(url_source) => {
            let url = &url_source.url;
            validate_image_extension(url)?;
            if is_local_file(url) {
                let path = url.strip_prefix("file://").unwrap_or(url);
                let media_type = determine_media_type(path);
                Ok(AnthropicImageSource::Base64 {
                    media_type: if media_type == "application/octet-stream" {
                        "image/png".to_string()
                    } else {
                        media_type
                    },
                    data: file_to_base64(path)?,
                })
            } else if let Some(resolved) = crate::common::remote_media_cache().get(url) {
                // Prefetched through `RemoteMediaCache::prefetch`: inline it as
                // base64 so the provider does not have to reach the origin (and
                // works for URLs Anthropic cannot fetch itself).
                Ok(AnthropicImageSource::Base64 {
                    media_type: resolved.mime_type,
                    data: resolved.base64,
                })
            } else {
                Ok(AnthropicImageSource::Url { url: url.clone() })
            }
        }
        Source::FileId(file) => Err(Error::Other(format!(
            "provider file id '{}' carries no image bytes; a document file id is not an image source",
            file.file_id
        ))),
    }
}

/// Converts an image block, or an `[Image - processing failed: ...]` text block
/// on failure (mirroring the Java converter's fallback).
pub fn image_content_block(block: &ImageBlock, _fmt: &ChatFormatOptions) -> AnthropicContentBlock {
    match image_source(&block.source) {
        Ok(source) => AnthropicContentBlock::Image(AnthropicImageBlock {
            source,
            cache_control: None,
        }),
        Err(e) => {
            crate::common::diagnostics::warn(
                "unsupported_media_type",
                "content.image",
                format!("image part omitted; replaced with text: {e}"),
            );
            AnthropicContentBlock::Text(AnthropicTextBlock::new(format!(
                "[Image - processing failed: {e}]"
            )))
        }
    }
}

/// Converts a data block, routing through the image source resolver.
pub fn data_content_block(block: &DataBlock, _fmt: &ChatFormatOptions) -> AnthropicContentBlock {
    // Anthropic only exposes an image content block; non-image MIME types are
    // reported as a text fallback instead of failing the whole request.
    match resolve_mime_type(&block.source) {
        Ok(mime) if mime.starts_with("image/") => match image_source(&block.source) {
            Ok(source) => AnthropicContentBlock::Image(AnthropicImageBlock {
                source,
                cache_control: None,
            }),
            Err(e) => AnthropicContentBlock::Text(AnthropicTextBlock::new(format!(
                "[Media - processing failed: {e}]"
            ))),
        },
        Ok(mime) => {
            crate::common::diagnostics::warn(
                "unsupported_media_type",
                "content.data",
                format!("Anthropic only supports image DataBlocks; got MIME type: {mime}"),
            );
            AnthropicContentBlock::Text(AnthropicTextBlock::new(format!(
                "[Media - processing failed: Anthropic only supports image DataBlocks; got MIME type: {mime}]"
            )))
        }
        Err(e) => AnthropicContentBlock::Text(AnthropicTextBlock::new(format!(
            "[Media - processing failed: {e}]"
        ))),
    }
}

/// Converts a provider-neutral document block into a native Anthropic PDF
/// document block with citations enabled, or a text placeholder on a source
/// Anthropic cannot deliver.
pub fn document_content_block(
    block: &DocumentBlock,
    _fmt: &ChatFormatOptions,
) -> AnthropicContentBlock {
    match document_source(block) {
        Ok(source) => AnthropicContentBlock::Document(AnthropicDocumentBlock {
            source,
            title: block.name.clone().filter(|title| !title.trim().is_empty()),
            // The API requires citations to be enabled for every document of a
            // request or for none of them.
            citations: Some(AnthropicCitationsConfig { enabled: true }),
            cache_control: None,
        }),
        Err(e) => {
            // A document stays in the conversation history, so a source Anthropic
            // cannot deliver must degrade to a reference instead of failing every
            // later turn of the session.
            crate::common::diagnostics::warn(
                "unsupported_document_source",
                "content.document",
                &format!("document part omitted; replaced with text: {e}"),
            );
            AnthropicContentBlock::Text(AnthropicTextBlock::new(format!(
                "[Document - not supported by Anthropic: {e}]"
            )))
        }
    }
}

/// Resolves an [`AnthropicDocumentSource`] from a provider-neutral document block.
///
/// Anthropic only reads PDFs through this integration: a declared or inferred
/// non-PDF MIME type is rejected (the Java converter throws for the same reason).
/// Local paths and `file://` URLs are inlined as base64, remote `http(s)` URLs are
/// forwarded, and only an Anthropic file id can use the Files API source.
fn document_source(block: &DocumentBlock) -> Result<AnthropicDocumentSource> {
    if let Source::FileId(file) = &block.source {
        if file.provider != ANTHROPIC_DOCUMENT_PROVIDER {
            return Err(Error::Other(format!(
                "document input requires an Anthropic file id, got provider '{}'",
                file.provider
            )));
        }
        if let Some(mime) = document_mime(block) {
            require_pdf(&mime)?;
        }
        return Ok(AnthropicDocumentSource::File {
            file_id: file.file_id.clone(),
        });
    }

    let mime = document_mime(block).ok_or_else(|| {
        Error::Other(
            "cannot determine the document MIME type; set DocumentBlock.mime_type explicitly"
                .to_string(),
        )
    })?;
    require_pdf(&mime)?;

    match &block.source {
        Source::Base64(b64) => Ok(AnthropicDocumentSource::Base64 {
            media_type: ANTHROPIC_PDF_MEDIA_TYPE.to_string(),
            data: b64.data.clone(),
        }),
        Source::Url(url) => {
            let url = &url.url;
            if is_http_url(url) {
                Ok(AnthropicDocumentSource::Url { url: url.clone() })
            } else if let Some(path) = local_path_of(url) {
                Ok(AnthropicDocumentSource::Base64 {
                    media_type: ANTHROPIC_PDF_MEDIA_TYPE.to_string(),
                    data: file_to_base64(path)?,
                })
            } else {
                Err(Error::Other(format!(
                    "PDF URLs must use HTTP(S) or the file scheme: {url}"
                )))
            }
        }
        Source::FileId(_) => unreachable!("handled above"),
    }
}

const ANTHROPIC_PDF_MEDIA_TYPE: &str = "application/pdf";
const ANTHROPIC_DOCUMENT_PROVIDER: &str = "anthropic";

/// Resolves the document MIME type: declared value, source hint, then the file
/// extension (core `determine_media_type`, which knows `application/pdf`).
fn document_mime(block: &DocumentBlock) -> Option<String> {
    block
        .mime_type
        .clone()
        .filter(|mime| !mime.trim().is_empty())
        .or_else(|| match &block.source {
            Source::Base64(b64) => Some(b64.media_type.clone()),
            Source::Url(url) => url
                .mime_type
                .clone()
                .filter(|mime| !mime.trim().is_empty())
                .or_else(|| {
                    let inferred = determine_media_type(&url.url);
                    (inferred != "application/octet-stream").then_some(inferred)
                }),
            Source::FileId(_) => None,
        })
        .filter(|mime| !mime.trim().is_empty())
}

fn require_pdf(mime: &str) -> Result<()> {
    let normalized = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if normalized == ANTHROPIC_PDF_MEDIA_TYPE {
        Ok(())
    } else {
        Err(Error::Other(format!(
            "Anthropic currently supports PDF documents; got MIME type: {mime}"
        )))
    }
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Local path of a `file:` URL or of a plain filesystem path.
///
/// `file:///C:/report.pdf` — the form URL libraries produce — keeps the URL's
/// leading `/` in front of the drive letter, which is not part of the path.
fn local_path_of(url: &str) -> Option<&str> {
    if let Some(rest) = strip_file_scheme(url) {
        let path = rest.strip_prefix("//").unwrap_or(rest);
        let bytes = path.as_bytes();
        if bytes.len() > 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
        {
            return Some(&path[1..]);
        }
        return Some(path);
    }
    if is_local_file(url) {
        return Some(url);
    }
    None
}

/// Strips a `file:` scheme, which RFC 8089 spells case-insensitively.
fn strip_file_scheme(url: &str) -> Option<&str> {
    let scheme = url.get(..5)?;
    scheme.eq_ignore_ascii_case("file:").then(|| &url[5..])
}

fn tool_use_block(block: &ToolUseBlock, _fmt: &ChatFormatOptions) -> AnthropicContentBlock {
    // Server-tool calls are echoed as `server_tool_use`, not `tool_use`.
    if block.is_server_tool() {
        return AnthropicContentBlock::ServerToolUse(AnthropicServerToolUseBlock {
            id: block.id.clone(),
            name: block.name.clone(),
            input: block.input.clone(),
        });
    }
    AnthropicContentBlock::ToolUse(AnthropicToolUseBlock {
        id: block.id.clone(),
        name: block.name.clone(),
        input: block.input.clone(),
        cache_control: None,
    })
}

/// Extracts the extended-thinking signature kept in the block metadata.
fn thinking_signature(thinking: &agentscope_core::ThinkingBlock) -> Option<&str> {
    thinking
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(METADATA_THINKING_SIGNATURE))
        .and_then(|value| value.as_str())
        .filter(|signature| !signature.is_empty())
}

/// Converts non-tool-result blocks of one message into Anthropic content blocks.
///
/// Returns an empty list when the message carries nothing transferable, which
/// callers use to drop the message entirely.
pub fn message_content_blocks(
    blocks: &[ContentBlock],
    fmt: &ChatFormatOptions,
) -> Vec<AnthropicContentBlock> {
    let mut out: Vec<AnthropicContentBlock> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => {
                out.push(AnthropicContentBlock::Text(AnthropicTextBlock {
                    text: t.text.clone(),
                    cache_control: None,
                    citations: None,
                }));
            }
            ContentBlock::Hint(h) => {
                out.push(AnthropicContentBlock::Text(AnthropicTextBlock {
                    text: h.hint.clone().unwrap_or_default(),
                    cache_control: None,
                    citations: None,
                }));
            }
            ContentBlock::Thinking(t) => match thinking_signature(t) {
                // A signed block is replayed as a `thinking` input block: Anthropic
                // requires it once the history mixes thinking with tool use
                // (MODEL-18). Java replays thinking as plain text, which loses the
                // signature, so this is a hardening addition, not an alignment gap.
                Some(signature) => {
                    out.push(AnthropicContentBlock::Thinking(AnthropicThinkingBlock {
                        thinking: t.thinking.clone(),
                        signature: Some(signature.to_string()),
                    }))
                }
                None => {
                    if !t.thinking.is_empty() {
                        out.push(AnthropicContentBlock::Text(AnthropicTextBlock::new(
                            t.thinking.clone(),
                        )));
                    }
                }
            },
            ContentBlock::Image(i) => out.push(image_content_block(i, fmt)),
            ContentBlock::Data(d) => out.push(data_content_block(d, fmt)),
            ContentBlock::ToolUse(t) => out.push(tool_use_block(t, fmt)),
            // A provider-executed (server) tool result stays inline in the
            // message that carries it; client tool results are grouped into one
            // `user` message by [`to_anthropic_messages`].
            ContentBlock::ToolResult(r) => {
                if let Some(restored) = server_tool_result_block(r) {
                    out.push(restored);
                }
            }
            // Audio/video have no Anthropic request representation.
            ContentBlock::Audio(_) | ContentBlock::Video(_) => {}
            // Documents are native PDF input blocks (base64 / URL / file id).
            ContentBlock::Document(d) => out.push(document_content_block(d, fmt)),
        }
    }
    out
}

/// Restores a provider-executed (server) tool result from the raw wire block
/// captured in metadata when the response was parsed, so it can be echoed back
/// verbatim inside the message that carries it.
fn server_tool_result_block(block: &ToolResultBlock) -> Option<AnthropicContentBlock> {
    if !block.is_server_tool() {
        return None;
    }
    let raw = block.metadata.get(METADATA_SERVER_TOOL_RESULT)?;
    serde_json::from_value::<AnthropicContentBlock>(raw.clone()).ok()
}

/// Converts one client tool-result block into an Anthropic `tool_result` block.
pub fn tool_result_block(
    block: &ToolResultBlock,
    _fmt: &ChatFormatOptions,
) -> AnthropicContentBlock {
    let mut content: Vec<AnthropicToolResultContent> = Vec::new();
    for output in &block.output {
        match output {
            ContentBlock::Text(t) => {
                content.push(AnthropicToolResultContent::Text {
                    text: t.text.clone(),
                });
            }
            ContentBlock::Image(i) => match image_source(&i.source) {
                Ok(source) => content.push(AnthropicToolResultContent::Image { source }),
                Err(_) => {}
            },
            ContentBlock::Data(d) => match image_source(&d.source) {
                Ok(source) => content.push(AnthropicToolResultContent::Image { source }),
                Err(_) => {}
            },
            ContentBlock::Document(d) => match document_source(d) {
                Ok(source) => content.push(AnthropicToolResultContent::Document(
                    AnthropicDocumentBlock {
                        source,
                        title: d.name.clone().filter(|title| !title.trim().is_empty()),
                        citations: Some(AnthropicCitationsConfig { enabled: true }),
                        cache_control: None,
                    },
                )),
                Err(e) => crate::common::diagnostics::warn(
                    "unsupported_document_source",
                    "content.tool_result.document",
                    &format!("document omitted from the tool result: {e}"),
                ),
            },
            _ => {}
        }
    }
    if content.is_empty() {
        // Java emits a text block with a null payload; use the canonical
        // textual rendering of the outputs instead of an empty list (Anthropic
        // rejects an empty tool_result content).
        content.push(AnthropicToolResultContent::Text {
            text: convert_tool_result_to_string(&block.output),
        });
    }
    // A successful client-executed tool search turns every match into a
    // `tool_reference` block, which is how Anthropic loads a deferred
    // definition (`AnthropicMessageConverter#convertToolResult`). A failed
    // search must not resurrect tools, hence the state check.
    if tool_search::mode_of(&block.metadata) == Some(tool_search::ToolSearchMode::Deferred)
        && block.state != ToolResultState::Error
    {
        for tool_name in tool_search::loaded_tool_names(&block.metadata) {
            content.push(AnthropicToolResultContent::ToolReference { tool_name });
        }
    }
    AnthropicContentBlock::ToolResult(AnthropicToolResultBlock {
        tool_use_id: block.id.clone().unwrap_or_default(),
        content,
        // ERROR / DENIED / INTERRUPTED results are explicitly marked as
        // failures so the model can react to them (Java maps the same three
        // states to `is_error: true`).
        is_error: matches!(
            block.state,
            ToolResultState::Error | ToolResultState::Denied | ToolResultState::Interrupted
        )
        .then_some(true),
        cache_control: None,
    })
}

/// Converts a [`Msg`] list into Anthropic messages.
///
/// Mirrors `AnthropicMessageConverter#convert`: a `system` message is rendered as
/// a `user` message (Anthropic has no `system` role inside `messages`). The
/// *leading* system prompt is normally peeled off by [`build_request`] and sent
/// through the top-level `system` field instead; this function converts whatever
/// it is given. Messages that convert to no blocks are dropped (Anthropic rejects
/// empty content).
///
/// An assistant message keeps **all** of its `tool_use` blocks in one message,
/// and the client tool results of the following consecutive messages are merged
/// into a single `user` message, tool results first, then the text/media those
/// messages carried (a per-result `user` message makes providers such as DeepSeek
/// reject the request).
pub fn to_anthropic_messages(messages: &[Msg], fmt: &ChatFormatOptions) -> Vec<AnthropicMessage> {
    to_anthropic_messages_with_directives(messages, fmt).0
}

/// Same as [`to_anthropic_messages`], additionally returning the message-level cache directive
/// aligned with every output message (#4555).
///
/// A merged tool-result group carries the last explicit directive among its members; an
/// assistant message inside the group defers its directive to the closing tool-result message
/// (an explicit `false`, or a message carrying only thinking blocks, reports `Some(false)`).
pub fn to_anthropic_messages_with_directives(
    messages: &[Msg],
    fmt: &ChatFormatOptions,
) -> (Vec<AnthropicMessage>, Vec<Option<bool>>) {
    let mut out: Vec<AnthropicMessage> = Vec::new();
    let mut directives: Vec<Option<bool>> = Vec::new();
    let mut index = 0usize;
    while index < messages.len() {
        let msg = &messages[index];

        if !has_client_tool_results(msg) {
            let blocks = message_content_blocks(&msg.content, fmt);
            if !blocks.is_empty() {
                out.push(AnthropicMessage {
                    role: role_str(msg.role).to_string(),
                    content: blocks,
                });
                directives.push(message_cache_directive(msg));
            }
            index += 1;
            continue;
        }

        // Group the run of non-assistant messages that carry client tool
        // results. A server tool result is not a client result: it stays inline
        // in its own message (`message_content_blocks`) and never joins a group.
        let mut tool_results: Vec<AnthropicContentBlock> = Vec::new();
        let mut trailing: Vec<AnthropicContentBlock> = Vec::new();
        let mut merged_directive: Option<bool> = None;
        let mut end = index;
        loop {
            let msg = &messages[end];
            if let Some(directive) = metadata_cache_directive(msg) {
                merged_directive = Some(directive);
            }
            for block in msg.content.iter() {
                if let ContentBlock::ToolResult(result) = block {
                    if !result.is_server_tool() {
                        tool_results.push(tool_result_block(result, fmt));
                    }
                }
            }
            let regular: Vec<ContentBlock> = msg
                .content
                .iter()
                .filter(|block| {
                    !matches!(block, ContentBlock::ToolResult(result) if !result.is_server_tool())
                })
                .cloned()
                .collect();
            let blocks = message_content_blocks(&regular, fmt);
            if !blocks.is_empty() {
                if msg.role == MsgRole::Assistant {
                    out.push(AnthropicMessage {
                        role: role_str(msg.role).to_string(),
                        content: blocks,
                    });
                    // Defer the source message directive to its final tool-result message.
                    let excluded = metadata_cache_directive(msg) == Some(false)
                        || (!regular.is_empty()
                            && regular
                                .iter()
                                .all(|block| matches!(block, ContentBlock::Thinking(_))));
                    directives.push(if excluded { Some(false) } else { None });
                } else {
                    trailing.extend(blocks);
                }
            }
            end += 1;
            // An assistant message, or one without a client tool result, ends
            // the group and keeps its original position.
            if !(end < messages.len()
                && messages[end].role != MsgRole::Assistant
                && has_client_tool_results(&messages[end]))
            {
                break;
            }
        }
        index = end;

        tool_results.extend(trailing);
        out.push(AnthropicMessage {
            role: "user".to_string(),
            content: tool_results,
        });
        directives.push(merged_directive);
    }
    (out, directives)
}

/// Whether the message carries a client-executed (non-server) tool result.
fn has_client_tool_results(msg: &Msg) -> bool {
    msg.content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolResult(result) if !result.is_server_tool()))
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// Converts tool schemas into Anthropic tool declarations. When prompt caching
/// is on, the **last eager** (non-deferred) tool carries the marker so the whole
/// tool prefix is cached (Anthropic caches everything up to and including the
/// marked block). Deferred definitions cannot carry `cache_control`
/// (`AnthropicToolsHelper#applyTools` skips them).
pub fn to_anthropic_tools(tools: &[ToolSchema], fmt: &ChatFormatOptions) -> Vec<AnthropicTool> {
    let last_eager = tools
        .iter()
        .rposition(|schema| schema.defer_loading != Some(true));
    tools
        .iter()
        .enumerate()
        .map(|(index, schema)| AnthropicTool {
            name: schema.name.clone(),
            description: schema.description.clone(),
            input_schema: serde_json::Value::Object(schema.parameters.clone()),
            defer_loading: schema.defer_loading,
            cache_control: (fmt.cache_control && Some(index) == last_eager).then(|| fmt.marker()),
        })
        .collect()
}

/// Builds the Anthropic `tool_choice` object, translating AgentScope's
/// [`ToolChoice`] into Anthropic's `auto`/`none`/`any`/`tool` variants.
///
/// `parallel_tool_calls` has no top-level field in the Anthropic API: it is
/// expressed as `disable_parallel_tool_use = !parallel_tool_calls` nested in the
/// choice object. `none` has no such sub-field, so the flag is dropped there
/// (matching the Java helper's documented behaviour).
pub fn to_tool_choice(
    choice: &ToolChoice,
    parallel_tool_calls: Option<bool>,
) -> AnthropicToolChoice {
    let disable = parallel_tool_calls.map(|v| !v);
    match choice {
        ToolChoice::Auto => AnthropicToolChoice::Auto {
            disable_parallel_tool_use: disable,
        },
        ToolChoice::None => AnthropicToolChoice::None,
        // Anthropic has no "required"; `any` forces a tool call.
        ToolChoice::Required => AnthropicToolChoice::Any {
            disable_parallel_tool_use: disable,
        },
        ToolChoice::Specific { tool_name } => AnthropicToolChoice::Tool {
            name: tool_name.clone(),
            disable_parallel_tool_use: disable,
        },
    }
}

/// Merges extra headers declared on [`GenerateOptions`] into the request spec.
///
/// Header names compare case-insensitively (HTTP semantics), so a later option
/// set can override a provider default such as `anthropic-version`.
pub fn extra_headers(options: &[&GenerateOptions]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for opts in options {
        for (name, value) in &opts.additional_headers {
            out.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            out.push((name.clone(), value.clone()));
        }
    }
    out
}

/// Merges extra body parameters declared on [`GenerateOptions`] into the
/// request body (top-level keys), later option sets winning.
pub fn apply_extra_body_params(body: &mut serde_json::Value, options: &[&GenerateOptions]) {
    let Some(map) = body.as_object_mut() else {
        return;
    };
    for opts in options {
        for (key, value) in &opts.additional_body_params {
            map.insert(key.clone(), value.clone());
        }
    }
}

/// Merges client tools and Anthropic server tools into one `tools` array,
/// mirroring `AnthropicToolsHelper#applyTools(builder, tools, serverTools, ...)`.
///
/// Server tools are declared first (Java adds them before converting client
/// tools); when prompt caching is on, the **last client tool** carries the cache
/// marker so the whole tool prefix is cached. Tool names must be unique across
/// both sets, because Anthropic selects tools by name.
pub fn to_anthropic_tools_with_server(
    tools: &[ToolSchema],
    server_tools: &[AnthropicServerTool],
    fmt: &ChatFormatOptions,
) -> Result<Vec<AnthropicToolEntry>> {
    let mut names: Vec<&str> = Vec::with_capacity(tools.len() + server_tools.len());
    for tool in tools {
        if names.contains(&tool.name.as_str()) {
            return Err(duplicate_tool_name(&tool.name));
        }
        names.push(&tool.name);
    }
    for tool in server_tools {
        if names.contains(&tool.name()) {
            return Err(duplicate_tool_name(tool.name()));
        }
        names.push(tool.name());
    }

    let mut entries: Vec<AnthropicToolEntry> = server_tools
        .iter()
        .map(|tool| AnthropicToolEntry::Server(tool.definition().clone()))
        .collect();
    entries.extend(
        to_anthropic_tools(tools, fmt)
            .into_iter()
            .map(AnthropicToolEntry::Client),
    );
    Ok(entries)
}

fn duplicate_tool_name(name: &str) -> Error {
    Error::Model(format!(
        "Anthropic tool names must be unique; duplicate tool name: {name}"
    ))
}

/// Assembles the full Anthropic request body.
///
/// `options` overrides `default_options`, which in turn supplies the fallbacks
/// for temperature / top_p / top_k / max_tokens. Additional body params from
/// both option sets are merged last so callers can override anything.
pub fn build_request(
    model: &str,
    messages: &[Msg],
    tools: &[ToolSchema],
    options: &GenerateOptions,
    default_options: &GenerateOptions,
    fmt: &ChatFormatOptions,
    stream: bool,
) -> AnthropicRequest {
    let tools_field = (!tools.is_empty()).then(|| {
        to_anthropic_tools(tools, fmt)
            .into_iter()
            .map(AnthropicToolEntry::Client)
            .collect()
    });
    assemble_request(
        model,
        messages,
        tools_field,
        options,
        default_options,
        fmt,
        stream,
    )
}

/// [`build_request`] variant that also declares Anthropic built-in server tools.
pub fn build_request_with_server_tools(
    model: &str,
    messages: &[Msg],
    tools: &[ToolSchema],
    server_tools: &[AnthropicServerTool],
    options: &GenerateOptions,
    default_options: &GenerateOptions,
    fmt: &ChatFormatOptions,
    stream: bool,
) -> Result<AnthropicRequest> {
    let tools_field = if tools.is_empty() && server_tools.is_empty() {
        None
    } else {
        Some(to_anthropic_tools_with_server(tools, server_tools, fmt)?)
    };
    Ok(assemble_request(
        model,
        messages,
        tools_field,
        options,
        default_options,
        fmt,
        stream,
    ))
}

fn assemble_request(
    model: &str,
    messages: &[Msg],
    tools_field: Option<Vec<AnthropicToolEntry>>,
    options: &GenerateOptions,
    default_options: &GenerateOptions,
    fmt: &ChatFormatOptions,
    stream: bool,
) -> AnthropicRequest {
    let pick_f64 =
        |f: fn(&GenerateOptions) -> Option<f64>| f(options).or_else(|| f(default_options));
    let pick_u32 =
        |f: fn(&GenerateOptions) -> Option<u32>| f(options).or_else(|| f(default_options));

    // The leading system prompt is sent via the top-level `system` field, so it
    // is excluded from the conversation body (mirrors the Java model, which
    // slices it off before formatting).
    let system_text = extract_system_message(messages);
    let conversation = match (messages.first(), system_text.as_ref()) {
        (Some(first), Some(_)) if first.role == MsgRole::System => &messages[1..],
        _ => messages,
    };
    let anthropic_messages = to_anthropic_messages(conversation, fmt);

    let tool_choice = options
        .tool_choice
        .as_ref()
        .or(default_options.tool_choice.as_ref())
        .map(|c| {
            let parallel = options
                .parallel_tool_calls
                .or(default_options.parallel_tool_calls);
            to_tool_choice(c, parallel)
        })
        .or_else(|| {
            // No explicit choice but a parallel-tool-calls override: Anthropic
            // requires an implicit `auto` choice to carry the flag.
            let parallel = options
                .parallel_tool_calls
                .or(default_options.parallel_tool_calls);
            parallel.map(|p| AnthropicToolChoice::Auto {
                disable_parallel_tool_use: Some(!p),
            })
        });

    let thinking = pick_u32(|o| o.thinking_budget).map(super::dto::AnthropicThinking::enabled);

    AnthropicRequest {
        model: model.to_string(),
        max_tokens: pick_u32(|o| o.max_tokens).unwrap_or(super::credential::DEFAULT_MAX_TOKENS),
        messages: anthropic_messages,
        stream: stream.then_some(true),
        system: system_field(messages, fmt),
        tools: tools_field,
        tool_choice,
        temperature: pick_f64(|o| o.temperature),
        top_p: pick_f64(|o| o.top_p),
        top_k: pick_u32(|o| o.top_k),
        thinking,
    }
}

/// Maximum number of cache-control markers Anthropic accepts per request.
pub const MAX_CACHE_MARKERS: usize = 4;

/// The message-level `_cache_control` metadata directive.
fn metadata_cache_directive(msg: &Msg) -> Option<bool> {
    msg.metadata
        .get(agentscope_core::metadata_keys::CACHE_CONTROL)
        .and_then(|v| v.as_bool())
}

/// Whether every block of `msg` is a thinking block (nothing cacheable to mark).
fn is_thinking_only(msg: &Msg) -> bool {
    !msg.content.is_empty()
        && msg
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Thinking(_)))
}

/// The message-level cache directive with thinking-only messages treated as an explicit
/// `false` (mirrors Java `AnthropicBaseFormatter#messageCacheDirective`, #4555).
fn message_cache_directive(msg: &Msg) -> Option<bool> {
    let directive = metadata_cache_directive(msg);
    if directive.is_none() && is_thinking_only(msg) {
        return Some(false);
    }
    directive
}

/// Adds `cache_control` to the last cacheable block of the last message.
///
/// Mirrors `AnthropicBaseFormatter#applyCacheControlPolicy` (#4555): explicit
/// `_cache_control = true` directives get a marker first, in message order, while the
/// marker budget allows — once exhausted, later directives are dropped (the budget wins).
/// With the request-level cache option the automatic breakpoint goes on the last message
/// that can carry one, walking backwards past explicit `false` directives (e.g. the
/// harness' trailing projections) and messages without cacheable content, stopping at an
/// explicit marker. The total marker count (`reserved_markers` already placed on the system
/// prompt and tools, plus those on the messages) never exceeds [`MAX_CACHE_MARKERS`].
pub fn apply_cache_control(
    messages: &mut [AnthropicMessage],
    directives: &[Option<bool>],
    fmt: &ChatFormatOptions,
    reserved_markers: usize,
) {
    if messages.is_empty() {
        return;
    }
    let marker = fmt.marker();
    let mut markers = reserved_markers.saturating_add(count_cache_markers(messages));
    for (index, directive) in directives.iter().enumerate() {
        if *directive != Some(true) {
            continue;
        }
        if markers >= MAX_CACHE_MARKERS {
            break;
        }
        if let Some(message) = messages.get_mut(index) {
            if mark_last_cacheable_block(message, &marker) {
                markers += 1;
            }
        }
    }
    if !fmt.cache_control || markers >= MAX_CACHE_MARKERS {
        return;
    }
    for index in (0..messages.len()).rev() {
        let directive = directives.get(index).copied().flatten();
        if directive == Some(true)
            && count_cache_markers(std::slice::from_ref(&messages[index])) > 0
        {
            break;
        }
        if directive.is_some() {
            continue;
        }
        if mark_last_cacheable_block(&mut messages[index], &marker) {
            return;
        }
    }
}

/// Places `marker` on the last cacheable block of `message`, skipping empty text blocks and
/// stopping at an existing marker; returns whether the message changed.
fn mark_last_cacheable_block(
    message: &mut AnthropicMessage,
    marker: &AnthropicCacheControl,
) -> bool {
    for block in message.content.iter_mut().rev() {
        if let AnthropicContentBlock::Text(text) = block {
            if text.text.is_empty() {
                continue;
            }
        }
        if block_cache_control(block).is_some() {
            return false;
        }
        match block {
            AnthropicContentBlock::Text(t) => t.cache_control = Some(marker.clone()),
            AnthropicContentBlock::Image(i) => i.cache_control = Some(marker.clone()),
            AnthropicContentBlock::Document(d) => d.cache_control = Some(marker.clone()),
            AnthropicContentBlock::ToolUse(t) => t.cache_control = Some(marker.clone()),
            AnthropicContentBlock::ToolResult(t) => t.cache_control = Some(marker.clone()),
            // Provider-executed blocks and thinking blocks carry no cache marker; keep
            // scanning: an earlier cacheable block may still precede them.
            AnthropicContentBlock::Thinking(_)
            | AnthropicContentBlock::ServerToolUse(_)
            | AnthropicContentBlock::WebSearchToolResult(_)
            | AnthropicContentBlock::WebFetchToolResult(_)
            | AnthropicContentBlock::CodeExecutionToolResult(_)
            | AnthropicContentBlock::BashCodeExecutionToolResult(_)
            | AnthropicContentBlock::TextEditorCodeExecutionToolResult(_)
            | AnthropicContentBlock::ToolSearchToolResult(_) => continue,
        }
        return true;
    }
    false
}

fn block_cache_control(block: &AnthropicContentBlock) -> Option<&AnthropicCacheControl> {
    match block {
        AnthropicContentBlock::Text(t) => t.cache_control.as_ref(),
        AnthropicContentBlock::Image(i) => i.cache_control.as_ref(),
        AnthropicContentBlock::Document(d) => d.cache_control.as_ref(),
        AnthropicContentBlock::ToolUse(t) => t.cache_control.as_ref(),
        AnthropicContentBlock::ToolResult(t) => t.cache_control.as_ref(),
        _ => None,
    }
}

/// Counts the cache markers carried by `messages`.
pub fn count_cache_markers(messages: &[AnthropicMessage]) -> usize {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|block| block_cache_control(block).is_some())
        .count()
}

// ---------------------------------------------------------------------------
// Multi-agent conversation merging
// ---------------------------------------------------------------------------

/// A merged conversation element: either accumulated text or a media block.
#[derive(Debug, Clone, PartialEq)]
pub enum ConversationBlock {
    /// A run of accumulated `"<name>: <text>"` lines.
    Text(String),
    /// A media block to be converted later.
    Image(ImageBlock),
    /// A generic data block to be converted later.
    Data(DataBlock),
    /// A PDF document to be converted later.
    Document(DocumentBlock),
}

/// Merges multi-agent messages into a conversation transcript wrapped in
/// `<history>` tags, mirroring `AnthropicConversationMerger`.
///
/// Text and hint blocks accumulate into `"<name>: <content>"` lines; images and
/// data blocks flush the accumulated text and appear in place as their own
/// elements. Thinking blocks are in-memory only and are not merged.
pub fn merge_conversation(
    messages: &[Msg],
    conversation_history_prompt: &str,
) -> Vec<ConversationBlock> {
    let mut blocks: Vec<ConversationBlock> = Vec::new();
    let mut text: Vec<String> = Vec::new();

    let flush = |text: &mut Vec<String>, blocks: &mut Vec<ConversationBlock>| {
        if !text.is_empty() {
            blocks.push(ConversationBlock::Text(text.join("\n")));
            text.clear();
        }
    };

    for msg in messages {
        let name = msg.name.clone().unwrap_or_else(|| role_label(msg.role));
        for block in msg.content.iter() {
            match block {
                ContentBlock::Text(t) => text.push(format!("{name}: {}", t.text)),
                ContentBlock::Hint(HintBlock { hint, .. }) => {
                    text.push(format!("{name}: {}", hint.clone().unwrap_or_default()))
                }
                ContentBlock::Image(i) => {
                    flush(&mut text, &mut blocks);
                    blocks.push(ConversationBlock::Image(i.clone()));
                }
                ContentBlock::Data(d) => {
                    flush(&mut text, &mut blocks);
                    blocks.push(ConversationBlock::Data(d.clone()));
                }
                ContentBlock::Document(d) => {
                    flush(&mut text, &mut blocks);
                    blocks.push(ConversationBlock::Document(d.clone()));
                }
                _ => {}
            }
        }
    }
    flush(&mut text, &mut blocks);

    // Wrap with the history tags.
    if blocks.is_empty() {
        return blocks;
    }
    match blocks.first_mut() {
        Some(ConversationBlock::Text(first)) => {
            *first = format!("{conversation_history_prompt}<history>\n{first}");
        }
        _ => blocks.insert(
            0,
            ConversationBlock::Text(format!("{conversation_history_prompt}<history>\n")),
        ),
    }
    match blocks.last_mut() {
        Some(ConversationBlock::Text(last)) => last.push_str("\n</history>"),
        _ => blocks.push(ConversationBlock::Text("</history>".to_string())),
    }
    blocks
}

/// Full first name fallback: the message name, else the role's enum name.
fn role_label(role: MsgRole) -> String {
    match role {
        MsgRole::User => "USER",
        MsgRole::Assistant => "ASSISTANT",
        MsgRole::System => "SYSTEM",
        MsgRole::Tool => "TOOL",
    }
    .to_string()
}

// ---------------------------------------------------------------------------
// Multi-agent formatting
// ---------------------------------------------------------------------------

/// Default conversation-history preamble (identical to the Java constant).
pub const DEFAULT_CONVERSATION_HISTORY_PROMPT: &str = "# Conversation History\nThe content between <history></history> tags contains your conversation history\n";

/// Message group kind used by the multi-agent formatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupType {
    System,
    ToolSequence,
    AgentConversation,
}

/// Converts messages with multi-agent support, mirroring
/// `AnthropicMultiAgentFormatter#doFormat`: system messages and tool sequences
/// keep their normal conversion, while runs of plain agent messages are merged
/// into a single `user` message carrying `<history>` tags.
pub fn to_multi_agent_messages(
    messages: &[Msg],
    conversation_history_prompt: &str,
    fmt: &ChatFormatOptions,
) -> Vec<AnthropicMessage> {
    let mut result: Vec<AnthropicMessage> = Vec::new();
    let mut is_first_agent_group = true;
    let mut current: Vec<Msg> = Vec::new();
    let mut current_type: Option<GroupType> = None;

    let flush = |group_type: GroupType,
                 group: &[Msg],
                 is_first: &mut bool,
                 out: &mut Vec<AnthropicMessage>| {
        match group_type {
            GroupType::System => {
                if let Some(msg) = group.first() {
                    for m in to_anthropic_messages(std::slice::from_ref(msg), fmt) {
                        out.push(m);
                    }
                }
            }
            GroupType::ToolSequence => {
                out.extend(to_anthropic_messages(group, fmt));
            }
            GroupType::AgentConversation => {
                let prompt = if *is_first {
                    conversation_history_prompt
                } else {
                    ""
                };
                *is_first = false;
                if let Some(message) = merged_agent_message(group, prompt, fmt) {
                    out.push(message);
                }
            }
        }
    };

    for msg in messages {
        let msg_type = determine_group_type(msg);
        if msg_type == GroupType::System {
            if !current.is_empty() {
                flush(
                    current_type.unwrap_or(GroupType::AgentConversation),
                    &current,
                    &mut is_first_agent_group,
                    &mut result,
                );
                current.clear();
            }
            flush(
                GroupType::System,
                std::slice::from_ref(msg),
                &mut is_first_agent_group,
                &mut result,
            );
            current_type = None;
        } else if Some(msg_type) != current_type && !current.is_empty() {
            flush(
                current_type.unwrap_or(GroupType::AgentConversation),
                &current,
                &mut is_first_agent_group,
                &mut result,
            );
            current.clear();
            current_type = Some(msg_type);
            current.push(msg.clone());
        } else {
            current_type = Some(msg_type);
            current.push(msg.clone());
        }
    }
    if !current.is_empty() {
        flush(
            current_type.unwrap_or(GroupType::AgentConversation),
            &current,
            &mut is_first_agent_group,
            &mut result,
        );
    }
    result
}

fn determine_group_type(msg: &Msg) -> GroupType {
    if msg.role == MsgRole::System
        && !msg.content.is_empty()
        && !matches!(msg.content.first(), Some(ContentBlock::ToolResult(_)))
    {
        return GroupType::System;
    }
    let has_tool_use = msg
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse(_)));
    let has_tool_result = msg
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolResult(_)));
    if has_tool_use || has_tool_result {
        GroupType::ToolSequence
    } else {
        GroupType::AgentConversation
    }
}

/// Builds the single merged `user` message for an agent-conversation group.
fn merged_agent_message(
    group: &[Msg],
    prompt: &str,
    fmt: &ChatFormatOptions,
) -> Option<AnthropicMessage> {
    let merged = merge_conversation(group, prompt);
    let blocks: Vec<AnthropicContentBlock> = merged
        .into_iter()
        .map(|block| match block {
            ConversationBlock::Text(text) => {
                AnthropicContentBlock::Text(AnthropicTextBlock::new(text))
            }
            ConversationBlock::Image(image) => image_content_block(&image, fmt),
            ConversationBlock::Data(data) => data_content_block(&data, fmt),
            ConversationBlock::Document(document) => document_content_block(&document, fmt),
        })
        .collect();
    if blocks.is_empty() {
        return None;
    }
    Some(AnthropicMessage {
        role: "user".to_string(),
        content: blocks,
    })
}

/// Text-only view of a message (used by `extract_text_content` consumers).
pub fn text_of(msg: &Msg) -> String {
    extract_text_content(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::{
        Base64Source, HintBlock, JsonMap, TextBlock, ThinkingBlock, ToolCallState, URLSource,
    };

    fn plain() -> ChatFormatOptions {
        ChatFormatOptions::default()
    }

    fn tool_schema(name: &str) -> ToolSchema {
        ToolSchema {
            name: name.to_string(),
            description: format!("{name} desc"),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "city": { "type": "string" } }
            })
            .as_object()
            .unwrap()
            .clone(),
            output_schema: None,
            strict: None,
            defer_loading: None,
        }
    }

    #[test]
    fn leading_system_message_becomes_a_user_message_in_conversion() {
        // `to_anthropic_messages` mirrors the Java converter, which renders a
        // system message as `user`; the model peels it off before calling this.
        let out = to_anthropic_messages(&[Msg::system("be brief"), Msg::user("hi")], &plain());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role, "user");
        match &out[0].content[0] {
            AnthropicContentBlock::Text(t) => assert_eq!(t.text, "be brief"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn system_message_is_extracted_not_sent_as_message() {
        let messages = vec![Msg::system("be brief"), Msg::user("hi")];
        let request = build_request(
            "claude-sonnet-4-5-20250929",
            &messages,
            &[],
            &GenerateOptions::default(),
            &GenerateOptions::default(),
            &plain(),
            false,
        );
        assert_eq!(request.system, Some(SystemPrompt::Text("be brief".into())));
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, "user");
    }

    #[test]
    fn cached_system_prompt_uses_text_blocks() {
        let messages = vec![Msg::system("be brief")];
        let fmt = ChatFormatOptions {
            cache_control: true,
            cache_ttl: Some("1h".into()),
        };
        let request = build_request(
            "m",
            &messages,
            &[],
            &GenerateOptions::default(),
            &GenerateOptions::default(),
            &fmt,
            false,
        );
        match request.system.unwrap() {
            SystemPrompt::Blocks(blocks) => {
                assert_eq!(blocks[0].text, "be brief");
                let marker = blocks[0].cache_control.clone().unwrap();
                assert_eq!(marker.kind, "ephemeral");
                assert_eq!(marker.ttl.as_deref(), Some("1h"));
            }
            other => panic!("expected blocks, got {other:?}"),
        }
    }

    #[test]
    fn tool_results_become_standalone_user_messages() {
        let messages = vec![
            Msg::assistant_blocks(vec![
                ContentBlock::Text(TextBlock::new("checking")),
                ContentBlock::ToolUse(ToolUseBlock::new("toolu_1", "get_weather", JsonMap::new())),
            ]),
            Msg::tool("toolu_1", "get_weather", "sunny"),
        ];
        let out = to_anthropic_messages(&messages, &plain());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role, "assistant");
        assert_eq!(out[1].role, "user");
        match &out[1].content[0] {
            AnthropicContentBlock::ToolResult(tr) => {
                assert_eq!(tr.tool_use_id, "toolu_1");
                assert_eq!(
                    tr.content,
                    vec![AnthropicToolResultContent::Text {
                        text: "sunny".into()
                    }]
                );
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn failed_tool_results_are_marked_is_error() {
        // Java `AnthropicMessageConverter` maps ERROR / DENIED / INTERRUPTED to
        // `is_error: true` so the model can react to the failure, while a
        // successful result stays unmarked.
        for (state, expected) in [
            (ToolResultState::Error, Some(true)),
            (ToolResultState::Denied, Some(true)),
            (ToolResultState::Interrupted, Some(true)),
            (ToolResultState::Success, None),
        ] {
            let mut block = ToolResultBlock::new(
                "toolu_1",
                "get_weather",
                vec![ContentBlock::Text(TextBlock::new("boom"))],
            );
            block.state = state;
            let converted = tool_result_block(&block, &plain());
            match &converted {
                AnthropicContentBlock::ToolResult(tr) => {
                    assert_eq!(tr.is_error, expected, "state={state:?}");
                    assert_eq!(tr.tool_use_id, "toolu_1");
                    assert_eq!(
                        tr.content,
                        vec![AnthropicToolResultContent::Text {
                            text: "boom".into()
                        }]
                    );
                }
                other => panic!("expected tool result, got {other:?}"),
            }
        }
    }

    #[test]
    fn parallel_tool_calls_keep_one_assistant_and_one_user_message() {
        // A parallel batch must survive as one assistant message carrying both
        // tool_use blocks plus a single user message carrying both tool results;
        // splitting them into alternating pairs makes Anthropic-compatible
        // endpoints such as DeepSeek reject the request.
        let messages = vec![
            Msg::assistant_blocks(vec![
                ContentBlock::Text(TextBlock::new("checking")),
                ContentBlock::ToolUse(ToolUseBlock::new("t1", "a", JsonMap::new())),
                ContentBlock::ToolUse(ToolUseBlock::new("t2", "b", JsonMap::new())),
            ]),
            Msg::tool("t1", "a", "ra"),
            Msg::tool("t2", "b", "rb"),
        ];
        let out = to_anthropic_messages(&messages, &plain());
        assert_eq!(
            out.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            vec!["assistant", "user"]
        );
        assert_eq!(out[0].content.len(), 3);
        assert_eq!(out[1].content.len(), 2);
        let ids: Vec<&str> = out[1]
            .content
            .iter()
            .filter_map(|b| match b {
                AnthropicContentBlock::ToolResult(tr) => Some(tr.tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["t1", "t2"]);
    }

    #[test]
    fn tool_results_precede_the_text_of_the_same_user_message() {
        let mixed = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![
                ContentBlock::Text(TextBlock::new("both checked")),
                ContentBlock::ToolResult(ToolResultBlock::new(
                    "t1",
                    "a",
                    vec![ContentBlock::Text(TextBlock::new("ra"))],
                )),
            ])
            .build();
        let messages = vec![
            Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                "t1",
                "a",
                JsonMap::new(),
            ))]),
            mixed,
        ];
        let out = to_anthropic_messages(&messages, &plain());
        assert_eq!(out.len(), 2);
        assert!(matches!(
            &out[1].content[0],
            AnthropicContentBlock::ToolResult(_)
        ));
        match &out[1].content[1] {
            AnthropicContentBlock::Text(t) => assert_eq!(t.text, "both checked"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn tool_result_grouping_stops_at_an_assistant_message() {
        let messages = vec![
            Msg::tool("t1", "a", "ra"),
            Msg::assistant("next"),
            Msg::tool("t2", "b", "rb"),
        ];
        let out = to_anthropic_messages(&messages, &plain());
        assert_eq!(
            out.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            vec!["user", "assistant", "user"]
        );
        assert_eq!(out[0].content.len(), 1);
        assert_eq!(out[2].content.len(), 1);
    }

    #[test]
    fn an_assistant_message_carrying_a_client_tool_result_keeps_its_content() {
        let assistant = Msg::assistant_blocks(vec![
            ContentBlock::Text(TextBlock::new("checking sales")),
            ContentBlock::ToolUse(ToolUseBlock::new("call_sales", "get_sales", JsonMap::new())),
            ContentBlock::ToolResult(ToolResultBlock::new(
                "call_sales",
                "get_sales",
                vec![ContentBlock::Text(TextBlock::new("100"))],
            )),
        ]);
        let out = to_anthropic_messages(&[assistant, Msg::assistant("sales are 100")], &plain());
        assert_eq!(
            out.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            vec!["assistant", "user", "assistant"]
        );
        assert_eq!(out[0].content.len(), 2);
        assert!(matches!(
            &out[1].content[0],
            AnthropicContentBlock::ToolResult(_)
        ));
    }

    #[test]
    fn a_server_tool_result_stays_inline_next_to_a_client_tool_result() {
        let mut server_use = ToolUseBlock::new("srvtoolu_2", "web_search", JsonMap::new());
        server_use.metadata.insert(
            ToolUseBlock::METADATA_SERVER_TOOL.to_string(),
            serde_json::json!(true),
        );
        let mut server_result = ToolResultBlock::new("srvtoolu_2", "web_search", vec![]);
        server_result.metadata.insert(
            ToolResultBlock::METADATA_SERVER_TOOL.to_string(),
            serde_json::json!(true),
        );
        server_result.metadata.insert(
            METADATA_SERVER_TOOL_RESULT.to_string(),
            serde_json::json!({
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_2",
                "content": [{"type": "web_search_result", "title": "Rust", "url": "https://rust-lang.org"}]
            }),
        );
        let messages = vec![
            Msg::assistant_blocks(vec![
                ContentBlock::ToolUse(server_use),
                ContentBlock::ToolResult(server_result),
                ContentBlock::ToolUse(ToolUseBlock::new("call_client", "weather", JsonMap::new())),
            ]),
            Msg::tool("call_client", "weather", "sunny"),
        ];
        let out = to_anthropic_messages(&messages, &plain());
        assert_eq!(
            out.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            vec!["assistant", "user"]
        );
        // Server blocks keep their place in the assistant message; only the
        // client result is grouped into the user message.
        assert!(matches!(
            &out[0].content[0],
            AnthropicContentBlock::ServerToolUse(_)
        ));
        assert!(matches!(
            &out[0].content[1],
            AnthropicContentBlock::WebSearchToolResult(_)
        ));
        assert!(matches!(
            &out[0].content[2],
            AnthropicContentBlock::ToolUse(t) if t.id == "call_client"
        ));
        assert_eq!(out[1].content.len(), 1);
    }

    #[test]
    fn deferred_search_results_become_tool_references() {
        let mut metadata = JsonMap::new();
        metadata.insert(
            tool_search::METADATA_MODE.to_string(),
            serde_json::json!("DEFERRED"),
        );
        metadata.insert(
            tool_search::METADATA_TOOLS.to_string(),
            serde_json::json!([{"name": "get_weather"}]),
        );
        let mut block = ToolResultBlock::new(
            "tu_1",
            "tool_search",
            vec![ContentBlock::Text(TextBlock::new("found 1 tool"))],
        );
        block.metadata = metadata.clone();
        match tool_result_block(&block, &plain()) {
            AnthropicContentBlock::ToolResult(tr) => {
                assert_eq!(tr.content.len(), 2);
                assert!(tr.content.iter().any(|c| matches!(
                    c,
                    AnthropicToolResultContent::ToolReference { tool_name }
                        if tool_name == "get_weather"
                )));
            }
            other => panic!("expected tool result, got {other:?}"),
        }

        // A failed search must not resurrect the deferred tools.
        block.state = ToolResultState::Error;
        match tool_result_block(&block, &plain()) {
            AnthropicContentBlock::ToolResult(tr) => assert_eq!(tr.content.len(), 1),
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn cache_marker_skips_deferred_tool_definitions() {
        let fmt = ChatFormatOptions {
            cache_control: true,
            cache_ttl: None,
        };
        let mut deferred = tool_schema("searchable");
        deferred.defer_loading = Some(true);
        let converted = to_anthropic_tools(&[tool_schema("eager"), deferred], &fmt);
        assert!(converted[0].cache_control.is_some());
        assert!(converted[1].cache_control.is_none());
        assert_eq!(converted[1].defer_loading, Some(true));
    }

    #[test]
    fn empty_message_is_dropped() {
        // An empty-content message yields no transferable block and must not
        // produce an empty-content request (Anthropic rejects one).
        let messages = vec![Msg::assistant_blocks(vec![])];
        assert!(to_anthropic_messages(&messages, &plain()).is_empty());
    }

    #[test]
    fn image_falls_back_to_text_on_unsupported_extension() {
        let block = ImageBlock::new(Source::Url(URLSource::new("https://x/a.txt")));
        match image_content_block(&block, &plain()) {
            AnthropicContentBlock::Text(t) => {
                assert!(t.text.starts_with("[Image - processing failed:"))
            }
            other => panic!("expected text fallback, got {other:?}"),
        }
    }

    #[test]
    fn prefetched_remote_image_is_inlined_instead_of_passed_through() {
        let url = "https://example.invalid/anthropic-prefetched.png";
        crate::common::remote_media_cache().insert(
            url,
            crate::common::ResolvedMedia {
                base64: "QUJD".to_string(),
                mime_type: "image/png".to_string(),
            },
        );
        let source = image_source(&Source::Url(URLSource::new(url))).unwrap();
        match source {
            AnthropicImageSource::Base64 { media_type, data } => {
                assert_eq!(media_type, "image/png");
                assert_eq!(data, "QUJD");
            }
            other => panic!("expected inlined base64, got {other:?}"),
        }

        // Without a cache entry the URL is passed through as before.
        let source = image_source(&Source::Url(URLSource::new(
            "https://example.invalid/anthropic-unfetchable.png",
        )))
        .unwrap();
        assert!(matches!(source, AnthropicImageSource::Url { .. }));
    }

    #[test]
    fn base64_image_maps_to_base64_source() {
        let block = ImageBlock::new(Source::Base64(Base64Source::new("image/png", "AAAA")));
        match image_content_block(&block, &plain()) {
            AnthropicContentBlock::Image(i) => {
                assert_eq!(
                    i.source,
                    AnthropicImageSource::Base64 {
                        media_type: "image/png".into(),
                        data: "AAAA".into()
                    }
                );
            }
            other => panic!("expected image, got {other:?}"),
        }
    }

    #[test]
    fn data_block_non_image_mime_falls_back_to_text() {
        let block = DataBlock::new(Source::Base64(Base64Source::new("application/pdf", "AAAA")));
        match data_content_block(&block, &plain()) {
            AnthropicContentBlock::Text(t) => assert!(t.text.contains("only supports image")),
            other => panic!("expected text fallback, got {other:?}"),
        }
    }

    #[test]
    fn tools_are_converted_and_last_one_cached() {
        let tools = vec![tool_schema("a"), tool_schema("b")];
        let plain_tools = to_anthropic_tools(&tools, &plain());
        assert_eq!(plain_tools.len(), 2);
        assert!(plain_tools.iter().all(|t| t.cache_control.is_none()));
        assert_eq!(
            plain_tools[0].input_schema["type"],
            serde_json::json!("object")
        );

        let cached = to_anthropic_tools(
            &tools,
            &ChatFormatOptions {
                cache_control: true,
                cache_ttl: None,
            },
        );
        assert!(cached[0].cache_control.is_none());
        assert_eq!(cached[1].cache_control.as_ref().unwrap().kind, "ephemeral");
    }

    #[test]
    fn tool_choice_maps_all_variants_and_parallel_flag() {
        assert_eq!(
            to_tool_choice(&ToolChoice::None, Some(false)),
            AnthropicToolChoice::None
        );
        assert_eq!(
            to_tool_choice(&ToolChoice::Required, Some(false)),
            AnthropicToolChoice::Any {
                disable_parallel_tool_use: Some(true)
            }
        );
        assert_eq!(
            to_tool_choice(
                &ToolChoice::Specific {
                    tool_name: "f".into()
                },
                None
            ),
            AnthropicToolChoice::Tool {
                name: "f".into(),
                disable_parallel_tool_use: None
            }
        );
        assert_eq!(
            to_tool_choice(&ToolChoice::Auto, Some(true)),
            AnthropicToolChoice::Auto {
                disable_parallel_tool_use: Some(false)
            }
        );
    }

    #[test]
    fn implicit_auto_choice_when_only_parallel_flag_set() {
        let options = GenerateOptions {
            parallel_tool_calls: Some(false),
            ..Default::default()
        };
        let request = build_request(
            "m",
            &[Msg::user("hi")],
            &[tool_schema("a")],
            &options,
            &GenerateOptions::default(),
            &plain(),
            false,
        );
        assert_eq!(
            request.tool_choice,
            Some(AnthropicToolChoice::Auto {
                disable_parallel_tool_use: Some(true)
            })
        );
    }

    #[test]
    fn options_fall_back_to_defaults_and_thinking_is_wired() {
        let defaults = GenerateOptions {
            temperature: Some(0.2),
            top_k: Some(7),
            max_tokens: Some(2048),
            ..Default::default()
        };
        let options = GenerateOptions {
            temperature: Some(0.9),
            ..Default::default()
        };
        let request = build_request(
            "m",
            &[Msg::user("hi")],
            &[],
            &options,
            &defaults,
            &plain(),
            true,
        );
        assert_eq!(request.temperature, Some(0.9));
        assert_eq!(request.top_k, Some(7));
        assert_eq!(request.max_tokens, 2048);
        assert!(request.stream.is_some());

        let thinking = GenerateOptions {
            thinking_budget: Some(1024),
            ..Default::default()
        };
        let request = build_request(
            "m",
            &[Msg::user("hi")],
            &[],
            &thinking,
            &defaults,
            &plain(),
            false,
        );
        assert_eq!(request.thinking.unwrap().budget_tokens, 1024);
    }

    #[test]
    fn max_tokens_defaults_when_unset() {
        let request = build_request(
            "m",
            &[Msg::user("hi")],
            &[],
            &GenerateOptions::default(),
            &GenerateOptions::default(),
            &plain(),
            false,
        );
        assert_eq!(
            request.max_tokens,
            super::super::credential::DEFAULT_MAX_TOKENS
        );
    }

    #[test]
    fn extra_body_params_override_request_fields() {
        let mut body = serde_json::to_value(AnthropicRequest {
            model: "m".into(),
            max_tokens: 1,
            messages: vec![],
            stream: None,
            system: None,
            tools: None,
            tool_choice: None,
            temperature: None,
            top_p: None,
            top_k: None,
            thinking: None,
        })
        .unwrap();
        let extra = GenerateOptions {
            additional_body_params: [("metadata".to_string(), serde_json::json!({"user_id": "u"}))]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        apply_extra_body_params(&mut body, &[&extra]);
        assert_eq!(body["metadata"]["user_id"], serde_json::json!("u"));
    }

    #[test]
    fn a_split_system_puts_the_breakpoint_on_its_stable_prefix() {
        // #4518: caching the volatile tail would invalidate the prefix whenever it changes.
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            Msg::METADATA_SYSTEM_CACHE_PREFIX_BLOCKS.to_string(),
            serde_json::json!(1),
        );
        let system = Msg::builder()
            .role(MsgRole::System)
            .content(vec![
                ContentBlock::Text(TextBlock::new("stable")),
                ContentBlock::Text(TextBlock::new("volatile")),
            ])
            .metadata(metadata)
            .build();
        let field = system_field(
            &[system],
            &ChatFormatOptions {
                cache_control: true,
                cache_ttl: None,
            },
        )
        .expect("system field");
        match field {
            SystemPrompt::Blocks(blocks) => {
                assert_eq!(blocks.len(), 2);
                assert!(
                    blocks[0].cache_control.is_some(),
                    "the stable prefix carries the breakpoint"
                );
                assert!(
                    blocks[1].cache_control.is_none(),
                    "the volatile tail must not be cached"
                );
            }
            other => panic!("expected blocks, got {other:?}"),
        }
    }

    #[test]
    fn apply_cache_control_marks_last_cacheable_block() {
        let messages = vec![Msg::user("first"), Msg::user("second")];
        let fmt = ChatFormatOptions {
            cache_control: true,
            cache_ttl: None,
        };
        let (mut converted, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        apply_cache_control(&mut converted, &directives, &fmt, 0);
        match &converted[1].content[0] {
            AnthropicContentBlock::Text(t) => {
                assert_eq!(t.cache_control.as_ref().unwrap().kind, "ephemeral")
            }
            other => panic!("expected text, got {other:?}"),
        }
        // Earlier message stays untouched.
        match &converted[0].content[0] {
            AnthropicContentBlock::Text(t) => assert!(t.cache_control.is_none()),
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn cache_fmt(cache_control: bool) -> ChatFormatOptions {
        ChatFormatOptions {
            cache_control,
            cache_ttl: None,
        }
    }

    fn with_cache_directive(mut msg: Msg, value: bool) -> Msg {
        msg.metadata.insert(
            agentscope_core::metadata_keys::CACHE_CONTROL.to_string(),
            serde_json::Value::Bool(value),
        );
        msg
    }

    fn text_cache_control(message: &AnthropicMessage) -> Option<&AnthropicCacheControl> {
        match message.content.last() {
            Some(AnthropicContentBlock::Text(t)) => t.cache_control.as_ref(),
            other => panic!("expected text block, got {other:?}"),
        }
    }

    #[test]
    fn apply_cache_control_skips_false_projections_and_lands_on_durable_history() {
        // The harness marks trailing projections `_cache_control = false`; the automatic
        // breakpoint must land on the durable message before them (#4555).
        let messages = vec![
            Msg::user("durable question"),
            with_cache_directive(Msg::user("trailing projection"), false),
        ];
        let fmt = cache_fmt(true);
        let (mut converted, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        apply_cache_control(&mut converted, &directives, &fmt, 0);
        assert!(
            text_cache_control(&converted[0]).is_some(),
            "the durable message carries the breakpoint"
        );
        assert!(
            text_cache_control(&converted[1]).is_none(),
            "the trailing projection must stay unmarked"
        );
    }

    #[test]
    fn apply_cache_control_stops_at_an_explicit_breakpoint() {
        let messages = vec![
            Msg::user("earlier durable"),
            with_cache_directive(Msg::user("explicit breakpoint"), true),
            with_cache_directive(Msg::user("trailing projection"), false),
        ];
        let fmt = cache_fmt(true);
        let (mut converted, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        apply_cache_control(&mut converted, &directives, &fmt, 0);
        // The automatic walk stops at the explicit true (already marked) and adds nothing.
        assert_eq!(count_cache_markers(&converted), 1);
        assert!(text_cache_control(&converted[1]).is_some());
        assert!(text_cache_control(&converted[0]).is_none());
        assert!(text_cache_control(&converted[2]).is_none());
    }

    #[test]
    fn apply_cache_control_skips_thinking_only_messages_and_respects_the_budget() {
        let thinking = Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::Thinking(
                agentscope_core::message::ThinkingBlock::new("plan"),
            )])
            .build();
        let messages = vec![Msg::user("question"), thinking];
        let fmt = cache_fmt(true);
        let (mut converted, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        assert_eq!(directives, vec![None, Some(false)]);
        apply_cache_control(&mut converted, &directives, &fmt, 0);
        assert!(text_cache_control(&converted[0]).is_some());
        assert!(text_cache_control(&converted[1]).is_none());

        // With all four markers already reserved (system + tools), automatic placement is a
        // no-op and the total never exceeds the provider budget.
        let (mut converted, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        apply_cache_control(&mut converted, &directives, &fmt, 4);
        assert_eq!(count_cache_markers(&converted), 0);
    }

    #[test]
    fn apply_cache_control_caps_explicit_markers_at_the_budget() {
        let messages: Vec<Msg> = (0..5)
            .map(|index| with_cache_directive(Msg::user(format!("message {index}")), true))
            .collect();
        let fmt = cache_fmt(true);
        let (mut converted, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        apply_cache_control(&mut converted, &directives, &fmt, 0);
        for (index, message) in converted.iter().enumerate() {
            assert_eq!(
                text_cache_control(message).is_some(),
                index < MAX_CACHE_MARKERS,
                "message {index}"
            );
        }
        assert_eq!(count_cache_markers(&converted), MAX_CACHE_MARKERS);

        // Markers reserved by the system prompt / tools count against the same budget.
        let (mut converted, directives) =
            to_anthropic_messages_with_directives(&messages[..2], &fmt);
        apply_cache_control(&mut converted, &directives, &fmt, MAX_CACHE_MARKERS - 1);
        assert_eq!(count_cache_markers(&converted), 1);
        assert!(text_cache_control(&converted[0]).is_some());
        assert!(text_cache_control(&converted[1]).is_none());
    }

    #[test]
    fn system_field_honours_an_explicit_cache_directive() {
        let system = with_cache_directive(Msg::system("stable system"), false);
        let field = system_field(&[system], &cache_fmt(true)).expect("system field");
        assert!(
            matches!(field, SystemPrompt::Text(_)),
            "an explicit false disables the system breakpoint"
        );

        let system = with_cache_directive(Msg::system("stable system"), true);
        let field = system_field(&[system], &cache_fmt(false)).expect("system field");
        match field {
            SystemPrompt::Blocks(blocks) => {
                assert!(blocks[0].cache_control.is_some());
            }
            other => panic!("an explicit true caches the system prompt, got {other:?}"),
        }
    }

    #[test]
    fn conversation_merge_wraps_history_tags() {
        let messages = vec![
            Msg::builder()
                .role(MsgRole::User)
                .name("Alice")
                .text_content("hi")
                .build(),
            Msg::builder()
                .role(MsgRole::Assistant)
                .name("Bob")
                .text_content("hello")
                .build(),
        ];
        let blocks = merge_conversation(&messages, "PROMPT\n");
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            ConversationBlock::Text(t) => {
                assert!(t.starts_with("PROMPT\n<history>\nAlice: hi\nBob: hello"));
                assert!(t.ends_with("\n</history>"));
            }
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn conversation_merge_flushes_text_before_media() {
        let messages = vec![Msg::user_blocks(vec![
            ContentBlock::Text(TextBlock::new("look")),
            ContentBlock::Image(ImageBlock::new(Source::Base64(Base64Source::new(
                "image/png",
                "AAAA",
            )))),
        ])];
        let blocks = merge_conversation(&messages, "");
        // text, image, then the trailing `</history>` text element (the last
        // element is media, so the closing tag is appended separately).
        assert_eq!(blocks.len(), 3);
        assert!(matches!(blocks[0], ConversationBlock::Text(_)));
        assert!(matches!(blocks[1], ConversationBlock::Image(_)));
        assert_eq!(blocks[2], ConversationBlock::Text("</history>".to_string()));
    }

    #[test]
    fn multi_agent_groups_tool_sequences_separately() {
        let messages = vec![
            Msg::system("be brief"),
            Msg::builder()
                .role(MsgRole::User)
                .name("Alice")
                .text_content("hi")
                .build(),
            Msg::builder()
                .role(MsgRole::Assistant)
                .name("Bob")
                .text_content("hello")
                .build(),
            Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                "toolu_1",
                "f",
                JsonMap::new(),
            ))]),
            Msg::tool("toolu_1", "f", "done"),
        ];
        let out = to_multi_agent_messages(&messages, DEFAULT_CONVERSATION_HISTORY_PROMPT, &plain());
        // system + merged agent conversation + assistant tool_use + tool result
        assert_eq!(out.len(), 4);
        assert_eq!(out[1].role, "user");
        match &out[1].content[0] {
            AnthropicContentBlock::Text(t) => {
                assert!(t.text.contains("<history>"));
                assert!(t.text.contains("Alice: hi"));
            }
            other => panic!("expected text, got {other:?}"),
        }
        assert_eq!(out[2].role, "assistant");
        assert_eq!(out[3].role, "user");
        assert!(matches!(
            &out[3].content[0],
            AnthropicContentBlock::ToolResult(_)
        ));
    }

    #[test]
    fn thinking_blocks_are_rendered_as_text() {
        let messages = vec![Msg::assistant_blocks(vec![ContentBlock::Thinking(
            ThinkingBlock::new("reasoning"),
        )])];
        let out = to_anthropic_messages(&messages, &plain());
        match &out[0].content[0] {
            AnthropicContentBlock::Text(t) => assert_eq!(t.text, "reasoning"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn signed_thinking_blocks_are_replayed_as_thinking_blocks() {
        // MODEL-18: with a signature (kept from the original response) the block
        // must go back as a `thinking` block, otherwise Anthropic rejects the
        // thinking + tool_use history.
        let parsed = crate::anthropic::parser::parse_message(
            &serde_json::from_value(serde_json::json!({
                "id": "msg_t",
                "content": [
                    { "type": "thinking", "thinking": "let me check", "signature": "sig-1" }
                ]
            }))
            .unwrap(),
        );
        let messages = vec![Msg::assistant_blocks(parsed.content.clone())];
        let out = to_anthropic_messages(&messages, &plain());
        match &out[0].content[0] {
            AnthropicContentBlock::Thinking(t) => {
                assert_eq!(t.thinking, "let me check");
                assert_eq!(t.signature.as_deref(), Some("sig-1"));
            }
            other => panic!("expected thinking block, got {other:?}"),
        }
    }

    #[test]
    fn server_tool_blocks_are_echoed_back_verbatim() {
        // Round trip: parse a server-tool exchange, then re-encode it for the
        // next request turn. The provider blocks must survive unchanged.
        let parsed = crate::anthropic::parser::parse_message(
            &serde_json::from_value(serde_json::json!({
                "id": "msg_s",
                "content": [
                    { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "rust" } },
                    { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
                      "content": [{ "type": "web_search_result", "title": "Rust", "url": "https://rust-lang.org" }] }
                ]
            }))
            .unwrap(),
        );
        let messages = vec![Msg::assistant_blocks(parsed.content.clone())];
        let out = to_anthropic_messages(&messages, &plain());
        // Both blocks stay inline in the assistant message; a server tool result
        // never becomes its own user message nor joins a client result group.
        assert_eq!(out.len(), 1);
        match &out[0].content[0] {
            AnthropicContentBlock::ServerToolUse(t) => {
                assert_eq!(t.id, "srvtoolu_1");
                assert_eq!(t.name, "web_search");
            }
            other => panic!("expected server_tool_use, got {other:?}"),
        }
        match &out[0].content[1] {
            AnthropicContentBlock::WebSearchToolResult(r) => {
                assert_eq!(r.tool_use_id, "srvtoolu_1");
                assert!(r.content.is_some());
            }
            other => panic!("expected web_search_tool_result, got {other:?}"),
        }
    }

    #[test]
    fn hint_and_tool_state_do_not_break_conversion() {
        let mut tool_use = ToolUseBlock::new("toolu_1", "f", JsonMap::new());
        tool_use.state = ToolCallState::Finished;
        let messages = vec![Msg::assistant_blocks(vec![ContentBlock::ToolUse(tool_use)])];
        let out = to_anthropic_messages(&messages, &plain());
        assert!(matches!(
            &out[0].content[0],
            AnthropicContentBlock::ToolUse(_)
        ));

        let hint = Msg::builder()
            .role(MsgRole::Tool)
            .block(ContentBlock::Hint(HintBlock::new("hint", "hint")))
            .build();
        let out = to_anthropic_messages(&[hint], &plain());
        match &out[0].content[0] {
            AnthropicContentBlock::Text(t) => assert_eq!(t.text, "hint"),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn role_mapping_collapses_system_and_tool_to_user() {
        assert_eq!(role_str(MsgRole::Assistant), "assistant");
        assert_eq!(role_str(MsgRole::User), "user");
        assert_eq!(role_str(MsgRole::System), "user");
        assert_eq!(role_str(MsgRole::Tool), "user");
    }

    #[test]
    fn extra_headers_deduplicate_with_last_winning() {
        let a = GenerateOptions {
            additional_headers: [("x-a".to_string(), "1".to_string())].into_iter().collect(),
            ..Default::default()
        };
        let b = GenerateOptions {
            additional_headers: [("x-a".to_string(), "2".to_string())].into_iter().collect(),
            ..Default::default()
        };
        let headers = extra_headers(&[&a, &b]);
        assert_eq!(headers, vec![("x-a".to_string(), "2".to_string())]);
    }

    #[test]
    fn extra_headers_deduplicate_case_insensitively() {
        let a = GenerateOptions {
            additional_headers: [("anthropic-version".to_string(), "2026-10-21".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let b = GenerateOptions {
            additional_headers: [("Anthropic-Version".to_string(), "2023-06-01".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let headers = extra_headers(&[&a, &b]);
        assert_eq!(
            headers,
            vec![("Anthropic-Version".to_string(), "2023-06-01".to_string())]
        );
    }

    // ── Server tools ───────────────────────────────────────────────────────

    #[test]
    fn server_tools_are_declared_before_client_tools() {
        let tools = vec![tool_schema("get_weather")];
        let server = vec![
            AnthropicServerTool::web_search(Some(2), None, None),
            AnthropicServerTool::code_execution(),
        ];
        let entries = to_anthropic_tools_with_server(&tools, &server, &plain()).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(matches!(&entries[0], AnthropicToolEntry::Server(v)
            if v["type"] == serde_json::json!("web_search_20250305")));
        assert!(matches!(&entries[1], AnthropicToolEntry::Server(v)
            if v["name"] == serde_json::json!("code_execution")));
        assert!(matches!(&entries[2], AnthropicToolEntry::Client(t) if t.name == "get_weather"));

        // Serialized shape keeps both variants side by side in `tools`.
        let request = build_request_with_server_tools(
            "claude",
            &[Msg::user("hi")],
            &tools,
            &server,
            &GenerateOptions::default(),
            &GenerateOptions::default(),
            &plain(),
            false,
        )
        .unwrap();
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            value["tools"][0]["type"],
            serde_json::json!("web_search_20250305")
        );
        assert_eq!(
            value["tools"][2]["input_schema"]["type"],
            serde_json::json!("object")
        );
    }

    #[test]
    fn duplicate_tool_names_across_client_and_server_tools_are_rejected() {
        let tools = vec![tool_schema("web_search")];
        let server = vec![AnthropicServerTool::web_search(None, None, None)];
        let err = to_anthropic_tools_with_server(&tools, &server, &plain()).unwrap_err();
        assert!(
            err.to_string().contains("duplicate tool name: web_search"),
            "{err}"
        );

        let duplicated_client = vec![tool_schema("f"), tool_schema("f")];
        assert!(to_anthropic_tools_with_server(&duplicated_client, &[], &plain()).is_err());
    }

    #[test]
    fn server_tools_alone_produce_a_tools_array() {
        let request = build_request_with_server_tools(
            "claude",
            &[Msg::user("hi")],
            &[],
            &[AnthropicServerTool::web_fetch(None, None, None)],
            &GenerateOptions::default(),
            &GenerateOptions::default(),
            &plain(),
            false,
        )
        .unwrap();
        assert_eq!(request.tools.as_ref().unwrap().len(), 1);
    }

    fn pdf_document(source: Source) -> DocumentBlock {
        DocumentBlock::builder()
            .source(source)
            .name("report.pdf")
            .mime_type("application/pdf")
            .build()
    }

    #[test]
    fn a_pdf_document_becomes_a_native_document_block_with_citations() {
        let fmt = ChatFormatOptions {
            cache_control: true,
            cache_ttl: None,
        };
        let messages = vec![Msg::user_blocks(vec![ContentBlock::Document(
            pdf_document(Source::Base64(agentscope_core::Base64Source::new(
                "application/pdf",
                "QUJD",
            ))),
        )])];
        let (mut out, directives) = to_anthropic_messages_with_directives(&messages, &fmt);
        // Conversion itself never marks blocks; the cache policy places the breakpoint
        // (`applyCacheControlPolicy`, #4555).
        match &out[0].content[0] {
            AnthropicContentBlock::Document(document) => {
                assert!(document.cache_control.is_none());
            }
            other => panic!("expected Document, got {other:?}"),
        }
        apply_cache_control(&mut out, &directives, &fmt, 0);
        match &out[0].content[0] {
            AnthropicContentBlock::Document(document) => {
                assert_eq!(document.title.as_deref(), Some("report.pdf"));
                assert_eq!(
                    document.source,
                    AnthropicDocumentSource::Base64 {
                        media_type: "application/pdf".to_string(),
                        data: "QUJD".to_string(),
                    }
                );
                // Every document of a request carries citations or none does.
                assert!(document.citations.clone().unwrap().enabled);
                assert_eq!(document.cache_control.as_ref().unwrap().kind, "ephemeral");
            }
            other => panic!("expected Document, got {other:?}"),
        }

        let remote = to_anthropic_messages(
            &[Msg::user_blocks(vec![ContentBlock::Document(
                pdf_document(Source::Url(URLSource::new(
                    "https://example.com/report.pdf",
                ))),
            )])],
            &plain(),
        );
        match &remote[0].content[0] {
            AnthropicContentBlock::Document(document) => assert_eq!(
                document.source,
                AnthropicDocumentSource::Url {
                    url: "https://example.com/report.pdf".to_string()
                }
            ),
            other => panic!("expected Document, got {other:?}"),
        }
    }

    #[test]
    fn only_an_anthropic_file_id_reaches_the_document_file_source() {
        let own = to_anthropic_messages(
            &[Msg::user_blocks(vec![ContentBlock::Document(
                pdf_document(Source::FileId(agentscope_core::FileIdSource::new(
                    "anthropic",
                    "file-1",
                ))),
            )])],
            &plain(),
        );
        match &own[0].content[0] {
            AnthropicContentBlock::Document(document) => assert_eq!(
                document.source,
                AnthropicDocumentSource::File {
                    file_id: "file-1".to_string()
                }
            ),
            other => panic!("expected Document, got {other:?}"),
        }

        // A file id issued by another provider cannot be resolved here.
        let foreign = to_anthropic_messages(
            &[Msg::user_blocks(vec![ContentBlock::Document(
                pdf_document(Source::FileId(agentscope_core::FileIdSource::new(
                    "openai", "file-1",
                ))),
            )])],
            &plain(),
        );
        match &foreign[0].content[0] {
            AnthropicContentBlock::Text(text) => {
                assert!(
                    text.text.contains("not supported by Anthropic"),
                    "{}",
                    text.text
                )
            }
            other => panic!("expected text fallback, got {other:?}"),
        }
    }

    #[test]
    fn a_file_url_yields_the_path_anthropic_can_read() {
        // URL libraries spell a Windows path `file:///C:/...`; the slash in front
        // of the drive letter is part of the URL, not of the path.
        assert_eq!(
            local_path_of("file:///C:/Users/me/report.pdf"),
            Some("C:/Users/me/report.pdf")
        );
        // RFC 8089 makes the scheme case-insensitive, and `file:/path` is the
        // short spelling of `file:///path`.
        assert_eq!(
            local_path_of("FILE:///tmp/report.pdf"),
            Some("/tmp/report.pdf")
        );
        assert_eq!(
            local_path_of("file:/tmp/report.pdf"),
            Some("/tmp/report.pdf")
        );
        assert_eq!(
            local_path_of("C:\\tmp\\report.pdf"),
            Some("C:\\tmp\\report.pdf")
        );
        assert_eq!(local_path_of("https://example.com/report.pdf"), None);
    }

    #[test]
    fn a_non_pdf_document_degrades_to_a_reference() {
        let doc = DocumentBlock::builder()
            .source(Source::Base64(agentscope_core::Base64Source::new(
                "text/plain",
                "QUJD",
            )))
            .name("notes.txt")
            .build();
        let out = to_anthropic_messages(
            &[Msg::user_blocks(vec![ContentBlock::Document(doc)])],
            &plain(),
        );
        match &out[0].content[0] {
            AnthropicContentBlock::Text(text) => assert!(
                text.text.contains("supports PDF documents"),
                "{}",
                text.text
            ),
            other => panic!("expected text fallback, got {other:?}"),
        }
    }

    #[test]
    fn a_document_inside_a_tool_result_is_delivered_as_a_document_block() {
        let tool_result = ToolResultBlock::new(
            "toolu_1",
            "render",
            vec![ContentBlock::Document(pdf_document(Source::Base64(
                agentscope_core::Base64Source::new("application/pdf", "QUJD"),
            )))],
        );
        let messages = vec![
            Msg::assistant_blocks(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                "toolu_1",
                "render",
                JsonMap::new(),
            ))]),
            Msg::builder()
                .role(MsgRole::Tool)
                .content(vec![ContentBlock::ToolResult(tool_result)])
                .build(),
        ];
        let out = to_anthropic_messages(&messages, &plain());
        match &out[1].content[0] {
            AnthropicContentBlock::ToolResult(result) => match &result.content[0] {
                AnthropicToolResultContent::Document(document) => {
                    assert_eq!(document.title.as_deref(), Some("report.pdf"))
                }
                other => panic!("expected Document in tool result, got {other:?}"),
            },
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn a_document_is_kept_when_a_multi_agent_group_is_merged() {
        let messages = vec![Msg::builder()
            .role(MsgRole::User)
            .name("Alice")
            .content(vec![
                ContentBlock::Text(agentscope_core::TextBlock::new("read this")),
                ContentBlock::Document(pdf_document(Source::Base64(
                    agentscope_core::Base64Source::new("application/pdf", "QUJD"),
                ))),
            ])
            .build()];
        let out = to_multi_agent_messages(&messages, DEFAULT_CONVERSATION_HISTORY_PROMPT, &plain());
        let merged = out.last().expect("merged message");
        assert!(
            merged
                .content
                .iter()
                .any(|block| matches!(block, AnthropicContentBlock::Document(_))),
            "document dropped from the merged history: {merged:?}"
        );
    }
}
