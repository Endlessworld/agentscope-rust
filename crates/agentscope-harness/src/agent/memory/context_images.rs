//! Caps inline images in the conversation history before compaction runs.
//!
//! Mirrors Java `ContextImageOffloader`: keeps the newest `max_images` inline across
//! `ImageBlock`, image `DataBlock` and recursively nested `ToolResultBlock` outputs, and
//! replaces older images with a `TextBlock` notice. An excess Base64 image is saved through
//! the scoped workspace filesystem when one is available (the notice names the saved path);
//! URL-backed images are never fetched. Any decode or upload failure returns the original
//! history unchanged.

use std::collections::HashSet;
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::message::{ContentBlock, Msg, Source, TextBlock, ToolResultBlock, URLSource};
use agentscope_core::{determine_media_type, is_local_file};
use base64::Engine as _;

use crate::agent::memory::eviction::DEFAULT_EVICTION_PATH;
use crate::agent::skill::stager::sha256_hex;
use crate::filesystem::Filesystem;

/// Workspace directory the offloaded images land in (mirrors `ToolResultEvictionConfig`'s
/// default eviction path so the already-routed prefix is reused).
const CONTEXT_IMAGES_DIRECTORY: &str = "context-images";

const REMOVED_NOTICE: &str =
    "<system-reminder>An older image was removed to free context space.</system-reminder>";

/// Replaces images older than the newest `max_images` with text notices.
///
/// `max_images == 0` leaves the history unlimited. A failure to decode or save an excess
/// Base64 image returns the original messages unchanged.
pub async fn cap_images(
    messages: &[Msg],
    max_images: usize,
    filesystem: Option<&Arc<dyn Filesystem>>,
    ctx: &RuntimeContext,
) -> Vec<Msg> {
    if max_images == 0 {
        return messages.to_vec();
    }
    let mut images: Vec<&Source> = Vec::new();
    for message in messages {
        collect_images(&message.content, &mut images);
    }
    if images.len() <= max_images {
        return messages.to_vec();
    }
    let excess = images.len() - max_images;
    match replace_excess(messages, &images[..excess], filesystem, ctx).await {
        Some(capped) => capped,
        None => messages.to_vec(),
    }
}

fn collect_images<'a>(blocks: &'a [ContentBlock], images: &mut Vec<&'a Source>) {
    for block in blocks {
        match block {
            ContentBlock::ToolResult(tool) => collect_images(&tool.output, images),
            other => {
                if let Some(source) = image_source(other) {
                    images.push(source);
                }
            }
        }
    }
}

/// The media source when `block` carries an inline image (or image-typed data).
fn image_source(block: &ContentBlock) -> Option<&Source> {
    match block {
        ContentBlock::Image(image) => match &image.source {
            Source::Url(url) if !url_mime_type(url).is_some_and(|mime| is_image_mime(&mime)) => {
                None
            }
            source => Some(source),
        },
        ContentBlock::Data(data) => {
            let is_image = match &data.source {
                Source::Base64(inline) => is_image_mime(&inline.media_type),
                Source::Url(url) => url_mime_type(url).is_some_and(|mime| is_image_mime(&mime)),
                Source::FileId(_) => false,
            };
            is_image.then_some(&data.source)
        }
        _ => None,
    }
}

fn is_image_mime(mime: &str) -> bool {
    mime.get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
}

/// MIME type of a URL source: the explicit hint, else inferred from the URL path extension.
fn url_mime_type(source: &URLSource) -> Option<String> {
    if let Some(mime) = source.mime_type.as_deref() {
        if !mime.trim().is_empty() {
            return Some(mime.to_string());
        }
    }
    let url = source.url.as_str();
    let path = if is_local_file(url) {
        url
    } else {
        url_path(url)?
    };
    let dot = path.rfind('.')?;
    if path
        .rfind(['/', '\\'])
        .is_some_and(|separator| dot <= separator)
    {
        return None;
    }
    let suffix = &path[dot + 1..];
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    Some(determine_media_type(&format!("file.{suffix}")))
}

/// Path part of a remote URL, without query or fragment; `None` for opaque URLs.
fn url_path(url: &str) -> Option<&str> {
    let (_, authority_and_path) = url.split_once("://")?;
    let slash = authority_and_path.find('/')?;
    let path = &authority_and_path[slash..];
    Some(path.split(['?', '#']).next().unwrap_or(path))
}

/// Builds the replacement history, or `None` when any offload failed.
async fn replace_excess(
    messages: &[Msg],
    older: &[&Source],
    filesystem: Option<&Arc<dyn Filesystem>>,
    ctx: &RuntimeContext,
) -> Option<Vec<Msg>> {
    let mut uploaded: HashSet<String> = HashSet::new();
    let mut replacements: Vec<String> = Vec::with_capacity(older.len());
    for &source in older {
        let mut reminder = REMOVED_NOTICE.to_string();
        // Never resolve `file://` sources on the host or fetch arbitrary remote URLs.
        if let (Some(filesystem), Source::Base64(inline)) = (filesystem, source) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&inline.data)
                .ok()?;
            let path = format!(
                "{DEFAULT_EVICTION_PATH}/{CONTEXT_IMAGES_DIRECTORY}/{}{}",
                sha256_hex(&bytes),
                extension(&inline.media_type)
            );
            if uploaded.insert(path.clone())
                && filesystem.write_bytes(ctx, &path, &bytes).await.is_err()
            {
                tracing::warn!("Could not offload context images; keeping original history");
                return None;
            }
            reminder = format!(
                "<system-reminder>An older image was saved to workspace path {path}.</system-reminder>"
            );
        } else if matches!(source, Source::Base64(_)) {
            // No workspace filesystem available: the Base64 bytes are dropped and the
            // model only sees the removal notice (no saved path). Keep parity with Java's
            // `ContextImageOffloader` here, but make the loss visible in logs.
            tracing::warn!(
                "Context image offload skipped: no workspace filesystem; the Base64 image is dropped without a saved path"
            );
        }
        replacements.push(reminder);
    }

    let mut remaining = replacements.into_iter().peekable();
    Some(
        messages
            .iter()
            .map(
                |message| match replace_images(&message.content, &mut remaining) {
                    Some(content) => with_content(message, content),
                    None => message.clone(),
                },
            )
            .collect(),
    )
}

fn extension(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        "image/tiff" => ".tiff",
        _ => ".bin",
    }
}

fn replace_images<I: Iterator<Item = String>>(
    blocks: &[ContentBlock],
    remaining: &mut std::iter::Peekable<I>,
) -> Option<Vec<ContentBlock>> {
    let mut replacement: Option<Vec<ContentBlock>> = None;
    for (index, block) in blocks.iter().enumerate() {
        if remaining.peek().is_none() {
            break;
        }
        let updated = match block {
            ContentBlock::ToolResult(tool) => {
                replace_images(&tool.output, remaining).map(|output| {
                    ContentBlock::ToolResult(ToolResultBlock {
                        id: tool.id.clone(),
                        name: tool.name.clone(),
                        output,
                        metadata: tool.metadata.clone(),
                        state: tool.state,
                    })
                })
            }
            other if image_source(other).is_some() => {
                let text = remaining.next().expect("peeked an item");
                Some(ContentBlock::Text(TextBlock::new(text)))
            }
            _ => None,
        };
        if let Some(updated) = updated {
            replacement.get_or_insert_with(|| blocks.to_vec())[index] = updated;
        }
    }
    replacement
}

/// Rebuilds a message with `content`, keeping every other field as-is.
fn with_content(message: &Msg, content: Vec<ContentBlock>) -> Msg {
    Msg {
        id: message.id.clone(),
        name: message.name.clone(),
        role: message.role,
        content: Arc::new(content),
        metadata: message.metadata.clone(),
        timestamp: message.timestamp.clone(),
        usage: message.usage.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use agentscope_core::error::{Error, Result};
    use agentscope_core::message::{
        Base64Source, DataBlock, FileIdSource, ImageBlock, MsgRole, ToolResultState, URLSource,
    };

    use super::*;
    use crate::filesystem::{FileData, FileInfo, GrepMatch};

    #[derive(Default)]
    struct RecordingFs {
        writes: Mutex<Vec<(String, Vec<u8>)>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl Filesystem for RecordingFs {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        async fn ls(&self, _ctx: &RuntimeContext, _path: &str) -> Result<Vec<FileInfo>> {
            Ok(Vec::new())
        }
        async fn read(
            &self,
            _ctx: &RuntimeContext,
            path: &str,
            _offset: usize,
            _limit: usize,
        ) -> Result<FileData> {
            Err(Error::Tool(format!("read: {path}")))
        }
        async fn write(&self, _ctx: &RuntimeContext, _path: &str, _content: &str) -> Result<()> {
            Ok(())
        }
        async fn write_bytes(
            &self,
            _ctx: &RuntimeContext,
            path: &str,
            content: &[u8],
        ) -> Result<()> {
            if self.fail {
                return Err(Error::Tool("synthetic write failure".into()));
            }
            self.writes
                .lock()
                .unwrap()
                .push((path.to_string(), content.to_vec()));
            Ok(())
        }
        async fn edit(
            &self,
            _ctx: &RuntimeContext,
            _path: &str,
            _old: &str,
            _new: &str,
            _replace_all: bool,
        ) -> Result<usize> {
            Err(Error::Tool("unsupported".into()))
        }
        async fn grep(
            &self,
            _ctx: &RuntimeContext,
            _pattern: &str,
            _path: Option<&str>,
            _glob: Option<&str>,
        ) -> Result<Vec<GrepMatch>> {
            Ok(Vec::new())
        }
        async fn glob(
            &self,
            _ctx: &RuntimeContext,
            _pattern: &str,
            _path: &str,
        ) -> Result<Vec<FileInfo>> {
            Ok(Vec::new())
        }
        async fn delete(&self, _ctx: &RuntimeContext, _path: &str) -> Result<()> {
            Ok(())
        }
        async fn move_path(&self, _ctx: &RuntimeContext, _from: &str, _to: &str) -> Result<()> {
            Ok(())
        }
        async fn exists(&self, _ctx: &RuntimeContext, _path: &str) -> Result<bool> {
            Ok(false)
        }
    }

    fn b64_image(media_type: &str, data: &str) -> ContentBlock {
        ContentBlock::Image(ImageBlock::new(Source::Base64(Base64Source::new(
            media_type, data,
        ))))
    }

    fn b64_data(media_type: &str, data: &str) -> ContentBlock {
        ContentBlock::Data(DataBlock::new(Source::Base64(Base64Source::new(
            media_type, data,
        ))))
    }

    fn user_message(block: ContentBlock) -> Msg {
        Msg::user_blocks(vec![block])
    }

    fn write_paths(fs: &Arc<dyn Filesystem>) -> Vec<(String, Vec<u8>)> {
        let recorded = fs
            .as_any()
            .downcast_ref::<RecordingFs>()
            .expect("recording filesystem");
        recorded.writes.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_zero_limit_leaves_images_unlimited_and_writes_nothing() {
        let messages = vec![
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/png", "Ag==")),
        ];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs::default());
        let capped = cap_images(&messages, 0, Some(&fs), &RuntimeContext::new()).await;
        assert_eq!(capped, messages);
        assert!(write_paths(&fs).is_empty());
    }

    #[tokio::test]
    async fn at_or_below_the_limit_changes_nothing() {
        let messages = vec![
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/png", "Ag==")),
        ];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs::default());
        let capped = cap_images(&messages, 2, Some(&fs), &RuntimeContext::new()).await;
        assert_eq!(capped, messages);
        assert!(write_paths(&fs).is_empty());
    }

    #[tokio::test]
    async fn mixed_image_types_keep_the_newest_and_replace_older_ones_in_order() {
        let first = Msg::user_blocks(vec![b64_image("image/png", "AQ==")]);
        let first_id = first.id.clone();
        let receipt = ToolResultBlock {
            id: Some("call".into()),
            name: Some("read".into()),
            output: vec![
                b64_data("image/png", "Ag=="),
                b64_data("audio/wav", "Aw=="),
                b64_data("image/png", "BA=="),
            ],
            metadata: [("preserve".to_string(), serde_json::json!(true))]
                .into_iter()
                .collect(),
            state: ToolResultState::Success,
        };
        let audio = receipt.output[1].clone();
        let response = Msg::tool_blocks(vec![receipt.clone()]);
        let keep = Msg::user_blocks(vec![b64_image("image/png", "BQ==")]);
        let messages = vec![first, response, keep.clone()];

        let capped = cap_images(&messages, 1, None, &RuntimeContext::new()).await;

        assert_eq!(capped[0].id, first_id, "message identity is preserved");
        assert!(capped[0]
            .text_content()
            .contains("An older image was removed to free context space."));
        let ContentBlock::ToolResult(rewritten) = &capped[1].content[0] else {
            panic!("the tool result block must survive");
        };
        assert_eq!(rewritten.id, receipt.id);
        assert_eq!(rewritten.name, receipt.name);
        assert_eq!(rewritten.metadata, receipt.metadata);
        assert_eq!(rewritten.state, receipt.state);
        assert!(matches!(&rewritten.output[0], ContentBlock::Text(t)
            if t.text.contains("An older image was removed to free context space.")));
        assert_eq!(
            rewritten.output[1], audio,
            "a non-image block stays untouched"
        );
        assert!(matches!(&rewritten.output[2], ContentBlock::Text(t)
            if t.text.contains("An older image was removed to free context space.")));
        assert_eq!(capped[2], keep, "the newest image stays inline");
    }

    #[tokio::test]
    async fn base64_images_without_a_workspace_are_removed_without_a_saved_path() {
        let messages = vec![
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/png", "Ag==")),
        ];
        let capped = cap_images(&messages, 1, None, &RuntimeContext::new()).await;
        let notice = capped[0].text_content();
        assert!(
            notice.contains("An older image was removed to free context space."),
            "{notice}"
        );
        assert!(
            !notice.contains("saved to workspace path"),
            "no workspace filesystem means no saved path to name: {notice}"
        );
        assert!(matches!(&capped[1].content[0], ContentBlock::Image(_)));
    }

    #[tokio::test]
    async fn excess_base64_images_are_saved_by_digest_and_extension() {
        let messages = vec![
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/jpeg", "Ag==")),
            user_message(b64_image("image/png", "Aw==")),
            user_message(b64_image("image/png", "BA==")),
        ];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs::default());

        let capped = cap_images(&messages, 2, Some(&fs), &RuntimeContext::new()).await;

        // SHA-256 of the single byte 0x01 (decoded from "AQ==").
        let png_path = "large_tool_results/context-images/4bf5122f344554c53bde2ebb8cd2b7e3d1600ad631c385a5d7cce23c7785459a.png";
        let first_notice = capped[0].text_content();
        assert!(
            first_notice.contains(&format!("saved to workspace path {png_path}.")),
            "{first_notice}"
        );
        let writes = write_paths(&fs);
        assert_eq!(
            writes.len(),
            2,
            "only excess images are uploaded: {writes:?}"
        );
        assert_eq!(writes[0].0, png_path);
        assert_eq!(writes[0].1, vec![0x01]);
        assert!(writes[1].0.ends_with(".jpg"), "{writes:?}");
        assert!(capped[1].text_content().contains("saved to workspace path"));
        assert!(matches!(&capped[2].content[0], ContentBlock::Image(_)));
        assert!(matches!(&capped[3].content[0], ContentBlock::Image(_)));
    }

    #[tokio::test]
    async fn identical_images_are_uploaded_once_and_share_one_path() {
        let messages = vec![
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/png", "Ag==")),
        ];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs::default());

        let capped = cap_images(&messages, 1, Some(&fs), &RuntimeContext::new()).await;

        let writes = write_paths(&fs);
        assert_eq!(writes.len(), 1, "same digest and extension upload once");
        assert_eq!(capped[0].text_content(), capped[1].text_content());
    }

    #[tokio::test]
    async fn url_backed_excess_images_are_removed_without_fetching_or_writing() {
        let file_url = Msg::user_blocks(vec![ContentBlock::Data(DataBlock::new(Source::Url(
            URLSource::new("file:///synthetic/private-image.png"),
        )))]);
        let unknown = Msg::user_blocks(vec![ContentBlock::Image(ImageBlock::new(Source::Url(
            URLSource::new("https://example.invalid/file.custom"),
        )))]);
        let keep = Msg::user_blocks(vec![b64_image("image/png", "AQ==")]);
        let messages = vec![file_url, unknown.clone(), keep.clone()];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs::default());

        let capped = cap_images(&messages, 1, Some(&fs), &RuntimeContext::new()).await;

        let notice = capped[0].text_content();
        assert!(notice.contains("An older image was removed to free context space."));
        assert!(!notice.contains("private-image.png"));
        assert_eq!(
            capped[1], unknown,
            "an unknown extension is not image-typed data"
        );
        assert_eq!(capped[2], keep);
        assert!(write_paths(&fs).is_empty(), "URL sources are never fetched");
    }

    #[tokio::test]
    async fn an_upload_failure_keeps_the_original_messages() {
        let messages = vec![
            user_message(b64_image("image/png", "AQ==")),
            user_message(b64_image("image/png", "Ag==")),
            user_message(b64_image("image/png", "Aw==")),
        ];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs {
            writes: Mutex::new(Vec::new()),
            fail: true,
        });

        let capped = cap_images(&messages, 1, Some(&fs), &RuntimeContext::new()).await;

        assert_eq!(
            serde_json::to_value(&capped).unwrap(),
            serde_json::to_value(&messages).unwrap()
        );
    }

    #[tokio::test]
    async fn invalid_base64_keeps_the_original_messages() {
        let messages = vec![
            user_message(b64_image("image/png", "!")),
            user_message(b64_image("image/png", "Ag==")),
        ];
        let fs: Arc<dyn Filesystem> = Arc::new(RecordingFs::default());

        let capped = cap_images(&messages, 1, Some(&fs), &RuntimeContext::new()).await;

        assert_eq!(
            serde_json::to_value(&capped).unwrap(),
            serde_json::to_value(&messages).unwrap()
        );
        assert!(write_paths(&fs).is_empty());
    }

    #[tokio::test]
    async fn a_replaced_message_keeps_id_name_metadata_and_timestamp() {
        let original = Msg::builder()
            .role(MsgRole::User)
            .name("tester")
            .content(vec![b64_image("image/png", "AQ==")])
            .metadata(
                [("k".to_string(), serde_json::json!("v"))]
                    .into_iter()
                    .collect(),
            )
            .timestamp("2026-01-02 03:04:05.000")
            .build();
        let keep = user_message(b64_image("image/png", "Ag=="));

        let capped = cap_images(&[original.clone(), keep], 1, None, &RuntimeContext::new()).await;

        assert_eq!(capped[0].id, original.id);
        assert_eq!(capped[0].name, original.name);
        assert_eq!(capped[0].role, original.role);
        assert_eq!(capped[0].metadata, original.metadata);
        assert_eq!(capped[0].timestamp, original.timestamp);
        assert_eq!(capped[0].content.len(), 1);
        assert!(matches!(&capped[0].content[0], ContentBlock::Text(_)));
    }

    #[test]
    fn mime_types_map_to_their_extensions() {
        assert_eq!(extension("image/png"), ".png");
        assert_eq!(extension("IMAGE/PNG"), ".png");
        assert_eq!(extension("image/jpeg"), ".jpg");
        assert_eq!(extension("image/gif"), ".gif");
        assert_eq!(extension("image/webp"), ".webp");
        assert_eq!(extension("image/bmp"), ".bmp");
        assert_eq!(extension("image/tiff"), ".tiff");
        assert_eq!(extension("image/svg+xml"), ".bin");
        assert_eq!(extension("application/octet-stream"), ".bin");
    }

    #[test]
    fn url_mime_type_prefers_the_hint_and_falls_back_to_the_extension() {
        let hinted = URLSource::builder()
            .url("https://example.invalid/no-extension")
            .mime_type("image/webp")
            .build();
        assert_eq!(url_mime_type(&hinted).as_deref(), Some("image/webp"));

        let by_extension = URLSource::new("https://example.invalid/a/photo.JPEG?size=large");
        assert_eq!(url_mime_type(&by_extension).as_deref(), Some("image/jpeg"));

        let local = URLSource::new("file:///tmp/private-shot.png");
        assert_eq!(url_mime_type(&local).as_deref(), Some("image/png"));

        let no_extension = URLSource::new("https://example.invalid/a/b");
        assert_eq!(url_mime_type(&no_extension), None);

        let opaque = URLSource::new("data:image/png;base64,AAAA");
        assert_eq!(url_mime_type(&opaque), None);

        let file_id = ContentBlock::Image(ImageBlock::new(Source::FileId(FileIdSource::new(
            "dashscope",
            "file-1",
        ))));
        assert!(
            image_source(&file_id).is_some(),
            "ImageBlock sources count as images"
        );
        let data_file_id = ContentBlock::Data(DataBlock::new(Source::FileId(FileIdSource::new(
            "dashscope",
            "file-2",
        ))));
        assert!(image_source(&data_file_id).is_none());
    }
}
