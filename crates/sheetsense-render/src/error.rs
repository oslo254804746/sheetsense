use thiserror::Error;

/// Errors returned by `sheetsense-render` during serialization or formatting.
#[derive(Debug, Error)]
pub enum RenderError {
    /// CSV / TSV formatting error propagated from `sheetsense-io`.
    #[error("CSV render error: {0}")]
    Io(#[from] sheetsense_io::IoError),

    /// JSON serialization error propagated from `serde_json`.
    #[error("JSON render error: {0}")]
    Json(#[from] serde_json::Error),
}
