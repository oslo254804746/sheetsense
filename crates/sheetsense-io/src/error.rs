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

    /// UTF-8 conversion error when serializing CSV output bytes.
    #[error("UTF-8 output error: {0}")]
    Utf8Output(#[from] std::string::FromUtf8Error),
}
