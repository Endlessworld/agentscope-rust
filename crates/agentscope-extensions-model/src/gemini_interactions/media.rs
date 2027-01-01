//! Media conversion for the Gemini Interactions adapter.
//!
//! Mirrors `InteractionsMediaConverter`: converts AgentScope multimodal
//! [`ContentBlock`]s into Interactions `content` objects (`image` / `audio` /
//! `video` / `document`) that carry inline base64 `data` or a `uri`.
//!
//! ## Wire shape (inferred)
//!
//! The field names (`type`, `mime_type`, `data`, `uri`) follow the GAOS SDK
//! snake_case JSON serialisation and are pinned by tests in this crate; they
//! are not asserted by the Java test suite (which inspects SDK objects).

use agentscope_core::{
    file_to_base64, is_local_file, ContentBlock, DataBlock, Error, Result, Source,
};
use serde_json::{json, Value};

use crate::gemini_interactions::constants::PROVIDER_ID;

/// Lowercase file extension to MIME type table.
const EXTENSION_TO_MIME: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("gif", "image/gif"),
    ("bmp", "image/bmp"),
    ("tiff", "image/tiff"),
    ("tif", "image/tiff"),
    ("wav", "audio/wav"),
    ("mp3", "audio/mp3"),
    ("aiff", "audio/aiff"),
    ("aac", "audio/aac"),
    ("ogg", "audio/ogg"),
    ("flac", "audio/flac"),
    ("mpeg", "audio/mpeg"),
    ("m4a", "audio/m4a"),
    ("opus", "audio/opus"),
    ("mp4", "video/mp4"),
    ("mpg", "video/mpg"),
    ("mov", "video/mov"),
    ("avi", "video/avi"),
    ("flv", "video/x-flv"),
    ("webm", "video/webm"),
    ("wmv", "video/wmv"),
    ("3gp", "video/3gpp"),
    ("3gpp", "video/3gpp"),
    ("pdf", "application/pdf"),
    ("csv", "text/csv"),
    ("doc", "application/msword"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    ("xls", "application/vnd.ms-excel"),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    ("ppt", "application/vnd.ms-powerpoint"),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("odt", "application/vnd.oasis.opendocument.text"),
    ("ods", "application/vnd.oasis.opendocument.spreadsheet"),
    ("odp", "application/vnd.oasis.opendocument.presentation"),
];

/// The Interactions media content kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
}

impl MediaKind {
    fn as_str(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Audio => "audio",
            MediaKind::Video => "video",
            MediaKind::Document => "document",
        }
    }
}

enum Payload {
    Data(String),
    Uri(String),
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Model(message.into())
}

fn has_text(value: &str) -> bool {
    !value.trim().is_empty()
}

/// Converts a supported media [`ContentBlock`] ([`ImageBlock`], [`AudioBlock`],
/// [`VideoBlock`], [`DocumentBlock`] or [`DataBlock`]) into an Interactions
/// `content` JSON object.
///
/// [`ImageBlock`]: agentscope_core::ImageBlock
pub fn to_content(block: &ContentBlock) -> Result<Value> {
    match block {
        ContentBlock::Image(image) => convert_media(&image.source, None, MediaKind::Image),
        ContentBlock::Audio(audio) => convert_media(&audio.source, None, MediaKind::Audio),
        ContentBlock::Video(video) => convert_media(&video.source, None, MediaKind::Video),
        ContentBlock::Document(document) => convert_media(
            &document.source,
            document.mime_type.as_deref(),
            MediaKind::Document,
        ),
        ContentBlock::Data(data) => convert_data_block(data),
        other => Err(invalid(format!(
            "Unsupported media content block type: {}",
            block_kind_name(other)
        ))),
    }
}

/// Converts a supported media [`ContentBlock`] into a function-result
/// subcontent part (same wire shape as [`to_content`]).
pub fn to_function_result_subcontent(block: &ContentBlock) -> Result<Value> {
    to_content(block)
}

fn block_kind_name(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text(_) => "TextBlock",
        ContentBlock::Thinking(_) => "ThinkingBlock",
        ContentBlock::Image(_) => "ImageBlock",
        ContentBlock::Audio(_) => "AudioBlock",
        ContentBlock::Video(_) => "VideoBlock",
        ContentBlock::ToolUse(_) => "ToolUseBlock",
        ContentBlock::ToolResult(_) => "ToolResultBlock",
        ContentBlock::Hint(_) => "HintBlock",
        ContentBlock::Data(_) => "DataBlock",
        ContentBlock::Document(_) => "DocumentBlock",
    }
}

fn convert_data_block(block: &DataBlock) -> Result<Value> {
    let mime_type = resolve_mime_type(&block.source, None, block.name.as_deref())?;
    let kind = classify_mime_type(&mime_type);
    let payload = resolve_payload(&block.source)?;
    Ok(build_content(kind, payload, &mime_type))
}

fn convert_media(source: &Source, block_mime_type: Option<&str>, kind: MediaKind) -> Result<Value> {
    let mime_type = resolve_mime_type(source, block_mime_type, None)?;
    let payload = resolve_payload(source)?;
    Ok(build_content(kind, payload, &mime_type))
}

fn build_content(kind: MediaKind, payload: Payload, mime_type: &str) -> Value {
    match payload {
        Payload::Data(data) => json!({
            "type": kind.as_str(),
            "mime_type": mime_type,
            "data": data,
        }),
        Payload::Uri(uri) => json!({
            "type": kind.as_str(),
            "mime_type": mime_type,
            "uri": uri,
        }),
    }
}

fn is_local_file_reference(url: &str) -> bool {
    url.starts_with("file:") || !url.contains("://")
}

fn read_local_file_as_base64(url: &str) -> Result<String> {
    if !is_local_file(url) {
        return Err(invalid(format!("Media file does not exist: {url}")));
    }
    let path = url.strip_prefix("file://").unwrap_or(url);
    if !std::path::Path::new(path).is_file() {
        return Err(invalid(format!("Media file does not exist: {path}")));
    }
    file_to_base64(path)
        .map_err(|e| invalid(format!("Failed to read local media file: {url}: {e}")))
}

fn resolve_payload(source: &Source) -> Result<Payload> {
    match source {
        Source::Base64(base64) => {
            if !has_text(&base64.data) {
                return Err(invalid("Base64Source data must not be blank"));
            }
            Ok(Payload::Data(base64.data.clone()))
        }
        Source::Url(url) => {
            if !has_text(&url.url) {
                return Err(invalid("URLSource url must not be blank"));
            }
            if is_local_file_reference(&url.url) {
                return Ok(Payload::Data(read_local_file_as_base64(&url.url)?));
            }
            Ok(Payload::Uri(url.url.clone()))
        }
        Source::FileId(file_id) => {
            let provider = file_id.provider.trim();
            if provider.eq_ignore_ascii_case("gemini")
                || provider.eq_ignore_ascii_case("google")
                || provider.eq_ignore_ascii_case(PROVIDER_ID)
            {
                if !has_text(&file_id.file_id) {
                    return Err(invalid("FileIdSource fileId must not be blank"));
                }
                return Ok(Payload::Uri(file_id.file_id.clone()));
            }
            Err(invalid(format!(
                "Unsupported FileIdSource provider for Gemini Interactions API: {}",
                file_id.provider
            )))
        }
    }
}

fn first_non_blank(candidates: &[Option<&str>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .map(|candidate| candidate.trim())
        .find(|candidate| !candidate.is_empty())
        .map(str::to_string)
}

fn resolve_mime_type(
    source: &Source,
    explicit_mime_type: Option<&str>,
    file_name: Option<&str>,
) -> Result<String> {
    match source {
        Source::Base64(base64) => {
            first_non_blank(&[Some(base64.media_type.as_str()), explicit_mime_type])
                .ok_or_else(|| invalid("Base64Source requires a non-blank mediaType"))
        }
        Source::Url(url) => {
            let url_hint = infer_mime_from_path(&url.url);
            let name_hint = infer_mime_from_path(file_name.unwrap_or(""));
            first_non_blank(&[
                explicit_mime_type,
                url.mime_type.as_deref(),
                url_hint.as_deref(),
                name_hint.as_deref(),
            ])
            .ok_or_else(|| {
                invalid(format!(
                    "Cannot determine MIME type for URLSource without extension or hint: {}",
                    url.url
                ))
            })
        }
        Source::FileId(_) => {
            let name_hint = infer_mime_from_path(file_name.unwrap_or(""));
            first_non_blank(&[explicit_mime_type, name_hint.as_deref()])
                .ok_or_else(|| invalid("FileIdSource requires explicit mimeType on DocumentBlock"))
        }
    }
}

/// Infers a MIME type from a path or URL: strips `?query` / `#fragment`,
/// takes the last segment after `/` and looks up the lowercase extension.
pub fn infer_mime_from_path(raw_path: &str) -> Option<String> {
    if !has_text(raw_path) {
        return None;
    }
    let mut clean = raw_path;
    if let Some(index) = clean.find('?') {
        clean = &clean[..index];
    }
    if let Some(index) = clean.find('#') {
        clean = &clean[..index];
    }
    let leaf = clean.rsplit('/').next().unwrap_or(clean);
    let dot = leaf.rfind('.')?;
    if dot == leaf.len() - 1 {
        return None;
    }
    let ext = leaf[dot + 1..].to_ascii_lowercase();
    EXTENSION_TO_MIME
        .iter()
        .find(|(known, _)| *known == ext)
        .map(|(_, mime)| (*mime).to_string())
}

fn classify_mime_type(mime_type: &str) -> MediaKind {
    let normalized = mime_type.to_ascii_lowercase();
    if normalized.starts_with("image/") {
        MediaKind::Image
    } else if normalized.starts_with("audio/") {
        MediaKind::Audio
    } else if normalized.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Document
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::{
        AudioBlock, Base64Source, DocumentBlock, FileIdSource, ImageBlock, TextBlock, URLSource,
        VideoBlock,
    };

    fn b64(media_type: &str, data: &str) -> Source {
        Source::Base64(Base64Source::new(media_type, data))
    }

    fn url(url: &str) -> Source {
        Source::Url(URLSource::new(url))
    }

    #[test]
    fn converts_base64_image_audio_video_and_document_blocks() {
        let image = to_content(&ContentBlock::Image(ImageBlock::new(b64(
            "image/png",
            "aGVsbG8=",
        ))))
        .unwrap();
        assert_eq!(image["type"], json!("image"));
        assert_eq!(image["mime_type"], json!("image/png"));
        assert_eq!(image["data"], json!("aGVsbG8="));
        assert!(image.get("uri").is_none());

        let audio = to_content(&ContentBlock::Audio(AudioBlock::new(b64(
            "audio/mp3",
            "YXVkaW8=",
        ))))
        .unwrap();
        assert_eq!(audio["type"], json!("audio"));
        assert_eq!(audio["mime_type"], json!("audio/mp3"));
        assert_eq!(audio["data"], json!("YXVkaW8="));

        let video = to_content(&ContentBlock::Video(VideoBlock::new(b64(
            "video/mp4",
            "dmlkZW8=",
        ))))
        .unwrap();
        assert_eq!(video["type"], json!("video"));
        assert_eq!(video["data"], json!("dmlkZW8="));

        let document = DocumentBlock::builder()
            .source(b64("application/pdf", "cGRm"))
            .mime_type("application/pdf")
            .build();
        let doc = to_content(&ContentBlock::Document(document)).unwrap();
        assert_eq!(doc["type"], json!("document"));
        assert_eq!(doc["mime_type"], json!("application/pdf"));
        assert_eq!(doc["data"], json!("cGRm"));
    }

    #[test]
    fn converts_remote_urls_and_infers_mime_types() {
        let image = to_content(&ContentBlock::Image(ImageBlock::new(url(
            "https://example.com/photo.jpg?token=abc",
        ))))
        .unwrap();
        assert_eq!(
            image["uri"],
            json!("https://example.com/photo.jpg?token=abc")
        );
        assert_eq!(image["mime_type"], json!("image/jpeg"));

        let data = DataBlock::builder()
            .source(Source::Url(
                URLSource::builder()
                    .url("https://example.com/signed")
                    .mime_type("application/pdf")
                    .build(),
            ))
            .build();
        let pdf = to_content(&ContentBlock::Data(data)).unwrap();
        assert_eq!(pdf["type"], json!("document"));
        assert_eq!(pdf["uri"], json!("https://example.com/signed"));
        assert_eq!(pdf["mime_type"], json!("application/pdf"));
    }

    #[test]
    fn converts_local_files_to_base64() {
        let dir =
            std::env::temp_dir().join(format!("agentscope-interactions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.png");
        std::fs::write(&file, b"fake-png-bytes").unwrap();
        let file_url = format!("file://{}", file.display().to_string().replace('\\', "/"));

        let image = to_content(&ContentBlock::Image(ImageBlock::new(url(&file_url)))).unwrap();
        // base64 of "fake-png-bytes"
        assert_eq!(image["mime_type"], json!("image/png"));
        assert_eq!(image["data"], json!("ZmFrZS1wbmctYnl0ZXM="));
        assert!(image.get("uri").is_none());

        let data = DataBlock::builder()
            .source(b64("image/webp", "d2VicA=="))
            .build();
        let subcontent = to_function_result_subcontent(&ContentBlock::Data(data)).unwrap();
        assert_eq!(subcontent["type"], json!("image"));
        assert_eq!(subcontent["mime_type"], json!("image/webp"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_missing_mime_missing_file_and_unsupported_sources() {
        let missing_mime = to_content(&ContentBlock::Data(DataBlock::new(url(
            "https://example.com/no-extension",
        ))))
        .unwrap_err()
        .to_string();
        assert!(missing_mime.contains("Cannot determine MIME type for URLSource"));

        let missing_file = to_content(&ContentBlock::Image(ImageBlock::new(url(
            "file:///nonexistent/missing.png",
        ))))
        .unwrap_err()
        .to_string();
        assert!(missing_file.contains("Media file does not exist"));

        let unsupported_file_id = DocumentBlock::builder()
            .mime_type("application/pdf")
            .source(Source::FileId(FileIdSource::new("dashscope", "file_123")))
            .build();
        let err = to_content(&ContentBlock::Document(unsupported_file_id))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Unsupported FileIdSource provider"));

        let text_err = to_content(&ContentBlock::Text(TextBlock::new("hi")))
            .unwrap_err()
            .to_string();
        assert!(text_err.contains("Unsupported media content block type"));
    }

    #[test]
    fn gemini_file_ids_pass_through_as_uri() {
        let doc = DocumentBlock::builder()
            .mime_type("application/pdf")
            .source(Source::FileId(FileIdSource::new("Gemini", "files/abc")))
            .build();
        let value = to_content(&ContentBlock::Document(doc)).unwrap();
        assert_eq!(value["uri"], json!("files/abc"));
        assert_eq!(value["type"], json!("document"));
    }

    #[test]
    fn infer_mime_from_path_handles_queries_and_missing_extensions() {
        assert_eq!(
            infer_mime_from_path("https://example.com/a/b.pdf?x=1#y").as_deref(),
            Some("application/pdf")
        );
        assert_eq!(
            infer_mime_from_path("/tmp/photo.JPG").as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            infer_mime_from_path("https://example.com/no-extension"),
            None
        );
        assert_eq!(infer_mime_from_path("file."), None);
        assert_eq!(infer_mime_from_path(""), None);
    }
}
