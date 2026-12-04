pub mod block;
pub mod compact;
pub mod error_kind;
pub mod execution_details;
pub mod keys;
pub mod msg;
pub mod source;
pub mod usage;

pub use block::{
    AudioBlock, ContentBlock, DataBlock, DocumentBlock, DocumentBlockBuilder, HintBlock,
    ImageBlock, ImageDetail, TextBlock, ThinkingBlock, ToolCallState, ToolResultBlock,
    ToolResultState, ToolUseBlock, VideoBlock,
};
pub use compact::keep_recent_tail;
pub use error_kind::{ToolErrorKind, ToolErrorMetadata};
pub use execution_details::{ToolExecutionDetails, ToolExecutionOutcome};
pub use keys::metadata_keys;
pub use msg::{current_timestamp, GenerateReason, Msg, MsgBuilder, MsgRole};
pub use source::{Base64Source, FileIdSource, FileIdSourceBuilder, Source, URLSource};
pub use usage::ChatUsage;

/// JSON map used for message/block metadata and arbitrary tool inputs.
pub type JsonMap = serde_json::Map<String, serde_json::Value>;
