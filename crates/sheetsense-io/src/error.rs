use sheetsense_core::TableAllocationError;
use thiserror::Error;

/// Errors returned by `sheetsense-io` when decoding or parsing CSV/TSV/Excel inputs.
#[derive(Debug, Error)]
pub enum IoError {
    /// Underlying filesystem or stream I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// CSV / TSV parsing or serialization error.
    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),

    /// Excel / ODS workbook parsing error from `calamine`.
    #[error("Excel workbook error: {0}")]
    Excel(#[from] calamine::Error),

    /// Invalid or empty workbook input or missing worksheet.
    #[error("Excel input error: {0}")]
    InvalidExcel(String),

    /// Requested worksheet name does not exist in the workbook.
    #[error("Worksheet '{0}' not found in workbook")]
    SheetNotFound(String),

    /// Input exceeded configured cell or memory limits before full materialization.
    #[error("Resource limit exceeded ({context}): {detail}")]
    ResourceLimitExceeded {
        /// Subsystem or sheet context where the limit was hit.
        context: String,
        /// Human-readable diagnostic describing the exceeded bound.
        detail: String,
    },

    /// Character encoding failure under explicit or strict decoding rules.
    #[error("Character encoding error ({encoding}): {detail}")]
    EncodingError {
        /// Encoding name that failed validation.
        encoding: String,
        /// Diagnostic detail.
        detail: String,
    },

    /// UTF-8 conversion error when serializing CSV output bytes.
    #[error("UTF-8 output error: {0}")]
    Utf8Output(#[from] std::string::FromUtf8Error),
}

impl From<TableAllocationError> for IoError {
    fn from(err: TableAllocationError) -> Self {
        Self::ResourceLimitExceeded {
            context: "DenseTable".to_string(),
            detail: err.to_string(),
        }
    }
}
