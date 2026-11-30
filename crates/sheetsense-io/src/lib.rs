#![cfg_attr(test, allow(clippy::unwrap_used))]
//! `sheetsense-io`: Multi-source tabular parser and writer supporting CSV/TSV/SSV
//! (with BOM / UTF-8 / UTF-16 / GB18030 auto-detection and jagged row preservation)
//! and multi-format Excel/ODS workbooks (`calamine`).

pub mod csv_io;
pub mod encoding;
pub mod error;
mod excel_guard;
pub mod excel_io;

pub use csv_io::{
    read_csv_bytes, read_csv_bytes_with_options, read_csv_file, read_csv_file_with_options,
    read_csv_str, read_tsv_bytes, sniff_delimiter, write_csv_string, CsvReadOptions,
};
pub use encoding::{
    decode_bytes, decode_bytes_checked, decode_bytes_with_encoding, DecodeOutcome,
    DetectedEncoding, TextEncoding,
};
pub use error::IoError;
pub use excel_io::{
    is_excel_extension, normalize_excel_cell, read_excel_bytes, read_excel_bytes_with_options,
    read_excel_file, read_excel_file_with_options, read_excel_sheet_bytes,
    read_excel_sheet_bytes_with_options, read_excel_sheet_file, read_excel_sheet_file_with_options,
    ExcelReadOptions, WorkbookData, WorkbookSheet, DEFAULT_MAX_WORKBOOK_CELLS,
};
