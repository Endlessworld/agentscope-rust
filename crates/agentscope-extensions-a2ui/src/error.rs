//! Error type for the A2UI extension's catalog loading and schema compilation.

/// Failure while loading a catalog document or compiling its JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum A2uiError {
    /// A catalog resource could not be read or parsed.
    #[error("{0}")]
    Catalog(String),
    /// A JSON Schema could not be compiled or resolved.
    #[error("{0}")]
    Schema(String),
    /// A requested component name is not declared by the catalog.
    #[error("Unknown A2UI component \"{name}\"; available: {available}")]
    UnknownComponent {
        /// The unknown component name.
        name: String,
        /// Rendered list of declared component names.
        available: String,
    },
    /// A submitted component tree (or render) failed validation; the message is meant to be
    /// read by the render sub-agent so it can self-correct.
    #[error("{0}")]
    Validation(String),
    /// The render pipeline could not run: no render model, a child-agent failure, …
    #[error("{0}")]
    Render(String),
}
