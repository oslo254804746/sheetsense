//! Multi-format Excel and OpenDocument workbook reader (`.xlsx`, `.xlsm`, `.xls`, `.xlsb`, `.ods`)
//! built on `calamine`, preserving physical `A1` `(0, 0)` coordinates and normalizing cached cell
//! values without panicking or pre-allocating multi-gigabyte ranges on sparse workbooks.
//!
//! # Value Semantics
//! - Formula cells compare their **cached value** (`<v>`) stored in the workbook rather than raw
//!   formula text (`<f>`). Two formulas with different expressions that evaluate to the same cached
//!   value compare equal.
//! - Visual-only formatting differences (borders, colors, fonts, number format masks producing the
//!   same normalized value) do not register as data changes.

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

use calamine::{
    open_workbook_auto, open_workbook_auto_from_rs, Data, DataRef, DataType, ExcelDateTime,
    HeaderRow, Range, Reader, SheetType, Sheets,
};
use rustc_hash::FxHashMap;
use sheetsense_core::{DenseTable, DEFAULT_MAX_TABLE_BYTES, DEFAULT_MAX_TABLE_CELLS};

use crate::error::IoError;
use crate::excel_guard::{dense_arena_bytes, precheck_excel_stream};

/// Default upper bound on cumulative materialized cells across all worksheets in a workbook (`128,000,000`).
pub const DEFAULT_MAX_WORKBOOK_CELLS: usize = 128_000_000;

/// Hard cap on repeated overwrites to already-populated `(row, col)` coordinates in a single
/// worksheet stream, stopping duplicate-tag XML floods (`Case 61`) in constant memory and milliseconds.
const MAX_DUPLICATE_CELL_OVERWRITES: usize = 100_000;

/// Hard floor for styled-blank cell tag events tolerated per worksheet before flagging a blank-cell flood.
const MIN_BLANK_CELL_EVENTS_CAP: usize = 2_000_000;

/// Maximum sparse non-blank entries held across deferred multi-sheet builders before flushing to
/// `DenseTable` (keeps sparse multi-sheet bombs like `Case 59` under a few MiB while bounding dense
/// multi-sheet peak memory).
const MAX_DEFERRED_SPARSE_ENTRIES: usize = 1_000_000;

/// Resource limits controlling Excel / OpenDocument worksheet and workbook materialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcelReadOptions {
    /// Maximum rectangular cell count (`height * width`) for any single worksheet.
    pub max_sheet_cells: usize,
    /// Maximum cumulative cell count across all worksheets loaded in a single workbook call.
    pub max_workbook_cells: usize,
    /// Maximum cumulative `DenseTable` arena footprint
    /// (`utf8_bytes + (cells + 1) * size_of::<usize>() + cells * size_of::<u32>()`) in bytes.
    pub max_bytes: usize,
}

impl Default for ExcelReadOptions {
    fn default() -> Self {
        Self {
            max_sheet_cells: DEFAULT_MAX_TABLE_CELLS,
            max_workbook_cells: DEFAULT_MAX_WORKBOOK_CELLS,
            max_bytes: DEFAULT_MAX_TABLE_BYTES,
        }
    }
}

/// A single worksheet extracted from an Excel or OpenDocument workbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbookSheet {
    /// Worksheet tab name in workbook order.
    pub name: String,
    /// Normalized dense table preserving 0-based coordinates from `A1` `(0, 0)`.
    pub table: DenseTable,
}

/// Multi-sheet workbook data in workbook sheet order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkbookData {
    /// Ordered worksheets parsed from the workbook.
    pub sheets: Vec<WorkbookSheet>,
}

impl WorkbookData {
    /// Returns `true` if the workbook contains zero worksheets.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.sheets.is_empty()
    }

    /// Returns the number of worksheets in the workbook.
    #[inline]
    pub fn len(&self) -> usize {
        self.sheets.len()
    }

    /// Looks up a worksheet table by exact sheet name.
    #[inline]
    pub fn sheet(&self, name: &str) -> Option<&DenseTable> {
        self.sheets
            .iter()
            .find(|sheet| sheet.name == name)
            .map(|sheet| &sheet.table)
    }

    /// Returns an iterator over worksheet names in workbook order.
    #[inline]
    pub fn sheet_names(&self) -> impl Iterator<Item = &str> {
        self.sheets.iter().map(|sheet| sheet.name.as_str())
    }
}

/// Returns `true` if `path` has a supported Excel or OpenDocument spreadsheet extension
/// (`xlsx`, `xlsm`, `xls`, `xlsb`, `ods`, `xla`, `xlam`), matched ASCII case-insensitively.
#[inline]
pub fn is_excel_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("xlsx")
        || ext.eq_ignore_ascii_case("xlsm")
        || ext.eq_ignore_ascii_case("xls")
        || ext.eq_ignore_ascii_case("xlsb")
        || ext.eq_ignore_ascii_case("ods")
        || ext.eq_ignore_ascii_case("xla")
        || ext.eq_ignore_ascii_case("xlam")
}

fn format_excel_datetime<D: DataType>(dt: &ExcelDateTime, cell: &D) -> String {
    if dt.is_duration() {
        if let Some(dur) = cell.as_duration() {
            let total_ms = dur.num_milliseconds();
            let sign = if total_ms < 0 { "-" } else { "" };
            let abs_ms = total_ms.unsigned_abs();
            let total_secs = abs_ms / 1_000;
            let millis = abs_ms % 1_000;
            let hours = total_secs / 3_600;
            let mins = (total_secs % 3_600) / 60;
            let secs = total_secs % 60;
            if millis == 0 {
                format!("{sign}{hours:02}:{mins:02}:{secs:02}")
            } else {
                format!("{sign}{hours:02}:{mins:02}:{secs:02}.{millis:03}")
            }
        } else {
            dt.to_string()
        }
    } else if let Some(ndt) = cell.as_datetime() {
        let rendered = ndt.to_string();
        if let Some(date_only) = rendered.strip_suffix(" 00:00:00") {
            date_only.to_string()
        } else {
            rendered
        }
    } else {
        dt.to_string()
    }
}

/// Normalizes a `calamine::Data` cell into its canonical `SheetSense` string representation.
///
/// - `Data::Empty` -> `""`
/// - `Data::Int(i)` -> decimal integer string (`0` -> `"0"`, never `""`)
/// - `Data::Float(f)` -> `"0"` for `0.0` and `-0.0`, otherwise `f.to_string()` (`101.0` -> `"101"`)
/// - `Data::Bool(b)` -> `"true"` or `"false"`
/// - `Data::String(s)` -> `\r\n` and `\r` normalized to `\n`
/// - `Data::DateTime(dt)` -> formatted duration (`HH:MM:SS[.mmm]`), date (`YYYY-MM-DD` at midnight),
///   or datetime (`YYYY-MM-DD HH:MM:SS[.mmm]`), falling back to `dt.to_string()`
/// - `Data::DateTimeIso(s)` / `Data::DurationIso(s)` -> `\r\n` and `\r` normalized to `\n`
/// - `Data::Error(e)` -> Excel error token (`"#DIV/0!"`, `"#N/A"`, etc.)
pub fn normalize_excel_cell(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => {
            if *f == 0.0 {
                "0".to_string()
            } else {
                f.to_string()
            }
        }
        Data::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Data::String(s) => normalize_line_endings(s),
        Data::DateTime(dt) => format_excel_datetime(dt, cell),
        Data::DateTimeIso(s) | Data::DurationIso(s) => normalize_line_endings(s),
        Data::Error(err) => err.to_string(),
    }
}

fn normalize_excel_data_ref(cell: &DataRef<'_>) -> String {
    match cell {
        DataRef::Empty => String::new(),
        DataRef::Int(i) => i.to_string(),
        DataRef::Float(f) => {
            if *f == 0.0 {
                "0".to_string()
            } else {
                f.to_string()
            }
        }
        DataRef::Bool(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        DataRef::String(s) => normalize_line_endings(s),
        DataRef::SharedString(s) => normalize_line_endings(s),
        DataRef::DateTime(dt) => format_excel_datetime(dt, cell),
        DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => normalize_line_endings(s),
        DataRef::Error(err) => err.to_string(),
    }
}

/// Parses all worksheets from an in-memory Excel or OpenDocument byte slice using `options`.
pub fn read_excel_bytes_with_options(
    bytes: &[u8],
    options: &ExcelReadOptions,
) -> Result<WorkbookData, IoError> {
    if bytes.is_empty() {
        return Err(IoError::InvalidExcel("empty Excel byte stream".to_string()));
    }
    precheck_excel_stream(&mut Cursor::new(bytes), None, options)?;
    catch_calamine_panic(|| {
        let workbook = open_workbook_auto_from_rs(Cursor::new(bytes))?;
        read_workbook_sheets(workbook, options)
    })
}

/// Parses all worksheets from an in-memory Excel or OpenDocument byte slice with default limits.
pub fn read_excel_bytes(bytes: &[u8]) -> Result<WorkbookData, IoError> {
    read_excel_bytes_with_options(bytes, &ExcelReadOptions::default())
}

/// Parses all worksheets from an Excel or OpenDocument file on disk using `options`.
pub fn read_excel_file_with_options(
    path: impl AsRef<Path>,
    options: &ExcelReadOptions,
) -> Result<WorkbookData, IoError> {
    let path = path.as_ref();
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(IoError::InvalidExcel("empty Excel file".to_string()));
    }
    {
        let mut guard_reader = BufReader::new(File::open(path)?);
        precheck_excel_stream(&mut guard_reader, None, options)?;
    }
    catch_calamine_panic(|| {
        let workbook = open_workbook_auto(path)?;
        read_workbook_sheets(workbook, options)
    })
}

/// Parses all worksheets from an Excel or OpenDocument file on disk with default limits.
pub fn read_excel_file(path: impl AsRef<Path>) -> Result<WorkbookData, IoError> {
    read_excel_file_with_options(path, &ExcelReadOptions::default())
}

/// Parses ONLY the single named worksheet `sheet_name` from an in-memory Excel/ODS byte slice
/// using `options` (unrelated sheets in the workbook are never parsed or materialized).
///
/// Returns [`IoError::SheetNotFound`] if `sheet_name` does not exist in the workbook.
pub fn read_excel_sheet_bytes_with_options(
    bytes: &[u8],
    sheet_name: &str,
    options: &ExcelReadOptions,
) -> Result<DenseTable, IoError> {
    if bytes.is_empty() {
        return Err(IoError::InvalidExcel("empty Excel byte stream".to_string()));
    }
    precheck_excel_stream(&mut Cursor::new(bytes), Some(sheet_name), options)?;
    catch_calamine_panic(|| {
        let workbook = open_workbook_auto_from_rs(Cursor::new(bytes))?;
        read_single_sheet(workbook, sheet_name, options)
    })
}

/// Parses a single named worksheet from an in-memory Excel or OpenDocument byte slice.
///
/// Returns [`IoError::SheetNotFound`] if `sheet_name` does not exist in the workbook.
pub fn read_excel_sheet_bytes(bytes: &[u8], sheet_name: &str) -> Result<DenseTable, IoError> {
    read_excel_sheet_bytes_with_options(bytes, sheet_name, &ExcelReadOptions::default())
}

/// Parses ONLY the single named worksheet `sheet_name` from an Excel/ODS file on disk using `options`.
///
/// Returns [`IoError::SheetNotFound`] if `sheet_name` does not exist in the workbook.
pub fn read_excel_sheet_file_with_options(
    path: impl AsRef<Path>,
    sheet_name: &str,
    options: &ExcelReadOptions,
) -> Result<DenseTable, IoError> {
    let path = path.as_ref();
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(IoError::InvalidExcel("empty Excel file".to_string()));
    }
    {
        let mut guard_reader = BufReader::new(File::open(path)?);
        precheck_excel_stream(&mut guard_reader, Some(sheet_name), options)?;
    }
    catch_calamine_panic(|| {
        let workbook = open_workbook_auto(path)?;
        read_single_sheet(workbook, sheet_name, options)
    })
}

/// Parses ONLY the single named worksheet `sheet_name` from an Excel/ODS file on disk.
///
/// Returns [`IoError::SheetNotFound`] if `sheet_name` does not exist in the workbook.
pub fn read_excel_sheet_file(
    path: impl AsRef<Path>,
    sheet_name: &str,
) -> Result<DenseTable, IoError> {
    read_excel_sheet_file_with_options(path, sheet_name, &ExcelReadOptions::default())
}

#[inline]
fn normalize_line_endings(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

#[inline]
fn is_non_blank_data(cell: &Data) -> bool {
    match cell {
        Data::Empty => false,
        Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => !s.trim().is_empty(),
        Data::Int(_) | Data::Float(_) | Data::Bool(_) | Data::DateTime(_) | Data::Error(_) => true,
    }
}

#[inline]
fn is_non_blank_data_ref(cell: &DataRef<'_>) -> bool {
    match cell {
        DataRef::Empty => false,
        DataRef::String(s) | DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => {
            !s.trim().is_empty()
        }
        DataRef::SharedString(s) => !s.trim().is_empty(),
        DataRef::Int(_)
        | DataRef::Float(_)
        | DataRef::Bool(_)
        | DataRef::DateTime(_)
        | DataRef::Error(_) => true,
    }
}

#[derive(Default)]
struct SparseSheetBuilder {
    entries: FxHashMap<(u32, u32), String>,
    max_r: u32,
    max_c: u32,
    utf8_bytes: usize,
    duplicate_overwrites: usize,
    blank_cell_events: usize,
}

impl SparseSheetBuilder {
    #[inline]
    fn planned_cells(&self) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        ((self.max_r as usize) + 1).saturating_mul((self.max_c as usize) + 1)
    }

    #[inline]
    fn planned_bytes(&self) -> usize {
        dense_arena_bytes(self.planned_cells(), self.utf8_bytes).unwrap_or(usize::MAX)
    }

    #[inline]
    fn non_blank_len(&self) -> usize {
        self.entries.len()
    }

    #[allow(clippy::too_many_arguments)]
    fn push_cell(
        &mut self,
        sheet_name: &str,
        abs_r: u32,
        abs_c: u32,
        cell: &DataRef<'_>,
        options: &ExcelReadOptions,
        prev_workbook_cells: usize,
        prev_workbook_bytes: usize,
    ) -> Result<(), IoError> {
        if !is_non_blank_data_ref(cell) {
            return self.record_blank_event(sheet_name, options);
        }
        let norm = normalize_excel_data_ref(cell);
        self.push_normalized(
            sheet_name,
            abs_r,
            abs_c,
            norm,
            options,
            prev_workbook_cells,
            prev_workbook_bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn push_data(
        &mut self,
        sheet_name: &str,
        abs_r: u32,
        abs_c: u32,
        cell: &Data,
        options: &ExcelReadOptions,
        prev_workbook_cells: usize,
        prev_workbook_bytes: usize,
    ) -> Result<(), IoError> {
        if !is_non_blank_data(cell) {
            return self.record_blank_event(sheet_name, options);
        }
        let norm = normalize_excel_cell(cell);
        self.push_normalized(
            sheet_name,
            abs_r,
            abs_c,
            norm,
            options,
            prev_workbook_cells,
            prev_workbook_bytes,
        )
    }

    fn record_blank_event(
        &mut self,
        sheet_name: &str,
        options: &ExcelReadOptions,
    ) -> Result<(), IoError> {
        self.blank_cell_events = self.blank_cell_events.saturating_add(1);
        let blank_cap = MIN_BLANK_CELL_EVENTS_CAP
            .max(self.entries.len().saturating_mul(2))
            .min(
                options
                    .max_sheet_cells
                    .saturating_mul(2)
                    .max(MIN_BLANK_CELL_EVENTS_CAP),
            );
        if self.blank_cell_events > blank_cap {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "blank cell tag flood ({} events) exceeds limit ({blank_cap})",
                    self.blank_cell_events
                ),
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn push_normalized(
        &mut self,
        sheet_name: &str,
        abs_r: u32,
        abs_c: u32,
        norm: String,
        options: &ExcelReadOptions,
        prev_workbook_cells: usize,
        prev_workbook_bytes: usize,
    ) -> Result<(), IoError> {
        let key = (abs_r, abs_c);
        let existing_len = self.entries.get(&key).map(String::len);
        if existing_len.is_some() {
            self.duplicate_overwrites = self.duplicate_overwrites.saturating_add(1);
            if self.duplicate_overwrites > MAX_DUPLICATE_CELL_OVERWRITES {
                return Err(IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{sheet_name}'"),
                    detail: format!(
                        "excessive duplicate cell overwrites ({}) exceed limit ({MAX_DUPLICATE_CELL_OVERWRITES})",
                        self.duplicate_overwrites
                    ),
                });
            }
        }

        let next_max_r = if self.entries.is_empty() {
            abs_r
        } else {
            self.max_r.max(abs_r)
        };
        let next_max_c = if self.entries.is_empty() {
            abs_c
        } else {
            self.max_c.max(abs_c)
        };
        let height =
            (next_max_r as usize)
                .checked_add(1)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{sheet_name}'"),
                    detail: "worksheet height overflowed usize".to_string(),
                })?;
        let width =
            (next_max_c as usize)
                .checked_add(1)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{sheet_name}'"),
                    detail: "worksheet width overflowed usize".to_string(),
                })?;
        let sheet_cells =
            height
                .checked_mul(width)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{sheet_name}'"),
                    detail: format!("worksheet bounding box {height}x{width} overflowed usize"),
                })?;

        if sheet_cells > options.max_sheet_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "worksheet bounding box {height}x{width} ({sheet_cells} cells) exceeds max_sheet_cells ({})",
                    options.max_sheet_cells
                ),
            });
        }

        let wb_cells = prev_workbook_cells
            .checked_add(sheet_cells)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: "cumulative workbook cell count overflowed usize".to_string(),
            })?;
        if wb_cells > options.max_workbook_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "cumulative workbook cells ({wb_cells}) exceed max_workbook_cells ({})",
                    options.max_workbook_cells
                ),
            });
        }

        let base_utf8 = match existing_len {
            Some(old_len) => self.utf8_bytes.saturating_sub(old_len),
            None => self.utf8_bytes,
        };
        let next_utf8 =
            base_utf8
                .checked_add(norm.len())
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{sheet_name}'"),
                    detail: "worksheet UTF-8 byte count overflowed usize".to_string(),
                })?;
        let sheet_est_bytes = dense_arena_bytes(sheet_cells, next_utf8).ok_or_else(|| {
            IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: "worksheet arena byte estimate overflowed usize".to_string(),
            }
        })?;
        let wb_bytes = prev_workbook_bytes
            .checked_add(sheet_est_bytes)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: "cumulative workbook byte estimate overflowed usize".to_string(),
            })?;
        if wb_bytes > options.max_bytes {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "cumulative workbook footprint ({wb_bytes} bytes) exceeds max_bytes ({} bytes)",
                    options.max_bytes
                ),
            });
        }

        self.max_r = next_max_r;
        self.max_c = next_max_c;
        self.utf8_bytes = next_utf8;
        self.entries.insert(key, norm);
        Ok(())
    }

    fn finish(
        self,
        sheet_name: &str,
        options: &ExcelReadOptions,
        cumulative_cells: &mut usize,
        cumulative_bytes: &mut usize,
    ) -> Result<DenseTable, IoError> {
        if self.entries.is_empty() {
            return Ok(DenseTable::empty());
        }

        let height = (self.max_r as usize) + 1;
        let width = (self.max_c as usize) + 1;
        let total_cells =
            height
                .checked_mul(width)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: format!("worksheet '{sheet_name}'"),
                    detail: "worksheet cell count overflowed usize".to_string(),
                })?;

        let rem_bytes = options.max_bytes.saturating_sub(*cumulative_bytes);
        let exact_bytes = dense_arena_bytes(total_cells, self.utf8_bytes).ok_or_else(|| {
            IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: "worksheet arena footprint overflowed usize".to_string(),
            }
        })?;
        if total_cells > options.max_sheet_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "worksheet bounding box {height}x{width} ({total_cells} cells) exceeds max_sheet_cells ({})",
                    options.max_sheet_cells
                ),
            });
        }
        if exact_bytes > rem_bytes {
            return Err(IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "worksheet arena footprint ({exact_bytes} bytes) exceeds remaining workbook byte budget ({rem_bytes} bytes)"
                ),
            });
        }

        // Materialize directly into `DenseTable`'s contiguous arena from sorted sparse `(r, c, val)`
        // entries without allocating any intermediate `Vec<String>` or empty-row `Vec<Vec<String>>`
        // buffer (`N-03` / Case 60).
        let mut sorted_entries: Vec<(u32, u32, String)> = Vec::new();
        sorted_entries
            .try_reserve_exact(self.entries.len())
            .map_err(|_| IoError::ResourceLimitExceeded {
                context: format!("worksheet '{sheet_name}'"),
                detail: format!(
                    "allocator refused {} sparse cell entries",
                    self.entries.len()
                ),
            })?;
        for ((r, c), val) in self.entries {
            sorted_entries.push((r, c, val));
        }
        sorted_entries.sort_unstable_by_key(|&(r, c, _)| (r, c));

        let mut table = DenseTable::try_from_sparse_with_limits(
            width,
            height,
            &sorted_entries,
            options.max_sheet_cells,
            rem_bytes,
        )?;
        table.trim_trailing_blank();

        let final_cells = table.height().saturating_mul(table.width());
        let final_bytes = dense_arena_bytes(final_cells, self.utf8_bytes).unwrap_or(usize::MAX);
        *cumulative_cells = cumulative_cells.saturating_add(final_cells);
        *cumulative_bytes = cumulative_bytes.saturating_add(final_bytes);

        Ok(table)
    }
}

fn range_to_dense_table_with_options(
    sheet_name: &str,
    range: &Range<Data>,
    options: &ExcelReadOptions,
    cumulative_cells: &mut usize,
    cumulative_bytes: &mut usize,
) -> Result<DenseTable, IoError> {
    if range.is_empty() {
        return Ok(DenseTable::empty());
    }

    let (start_r, start_c) = range.start().unwrap_or((0, 0));
    let mut builder = SparseSheetBuilder::default();

    for (rel_r, rel_c, cell) in range.used_cells() {
        if !is_non_blank_data(cell) {
            continue;
        }
        let abs_r = u32::try_from(rel_r)
            .ok()
            .and_then(|dr| start_r.checked_add(dr))
            .ok_or_else(|| {
                IoError::InvalidExcel("worksheet row coordinate overflow".to_string())
            })?;
        let abs_c = u32::try_from(rel_c)
            .ok()
            .and_then(|dc| start_c.checked_add(dc))
            .ok_or_else(|| {
                IoError::InvalidExcel("worksheet column coordinate overflow".to_string())
            })?;

        builder.push_data(
            sheet_name,
            abs_r,
            abs_c,
            cell,
            options,
            *cumulative_cells,
            *cumulative_bytes,
        )?;
    }

    builder.finish(sheet_name, options, cumulative_cells, cumulative_bytes)
}

fn stream_sparse_sheet_from_workbook<RS>(
    workbook: &mut Sheets<RS>,
    name: &str,
    options: &ExcelReadOptions,
    prev_workbook_cells: usize,
    prev_workbook_bytes: usize,
) -> Result<Option<SparseSheetBuilder>, IoError>
where
    RS: Read + Seek,
{
    match workbook {
        Sheets::Xlsx(xlsx) => {
            let mut reader = xlsx
                .worksheet_cells_reader(name)
                .map_err(calamine::Error::Xlsx)?;
            let mut builder = SparseSheetBuilder::default();
            while let Some(cell) = reader.next_cell().map_err(calamine::Error::Xlsx)? {
                let (abs_r, abs_c) = cell.get_position();
                builder.push_cell(
                    name,
                    abs_r,
                    abs_c,
                    cell.get_value(),
                    options,
                    prev_workbook_cells,
                    prev_workbook_bytes,
                )?;
            }
            Ok(Some(builder))
        }
        Sheets::Xlsb(xlsb) => {
            let mut reader = xlsb
                .worksheet_cells_reader(name)
                .map_err(calamine::Error::Xlsb)?;
            let mut builder = SparseSheetBuilder::default();
            while let Some(cell) = reader.next_cell().map_err(calamine::Error::Xlsb)? {
                let (abs_r, abs_c) = cell.get_position();
                builder.push_cell(
                    name,
                    abs_r,
                    abs_c,
                    cell.get_value(),
                    options,
                    prev_workbook_cells,
                    prev_workbook_bytes,
                )?;
            }
            Ok(Some(builder))
        }
        Sheets::Xls(_) | Sheets::Ods(_) => Ok(None),
    }
}

fn read_sheet_from_open_workbook<RS>(
    workbook: &mut Sheets<RS>,
    name: &str,
    options: &ExcelReadOptions,
    cumulative_cells: &mut usize,
    cumulative_bytes: &mut usize,
) -> Result<DenseTable, IoError>
where
    RS: Read + Seek,
{
    if let Some(builder) = stream_sparse_sheet_from_workbook(
        workbook,
        name,
        options,
        *cumulative_cells,
        *cumulative_bytes,
    )? {
        return builder.finish(name, options, cumulative_cells, cumulative_bytes);
    }

    let range = workbook.worksheet_range(name)?;
    range_to_dense_table_with_options(name, &range, options, cumulative_cells, cumulative_bytes)
}

fn read_single_sheet<RS>(
    mut workbook: Sheets<RS>,
    sheet_name: &str,
    options: &ExcelReadOptions,
) -> Result<DenseTable, IoError>
where
    RS: Read + Seek,
{
    workbook.with_header_row(HeaderRow::Row(0));
    let sheet_exists = workbook
        .sheets_metadata()
        .iter()
        .any(|meta| meta.typ == SheetType::WorkSheet && meta.name == sheet_name);
    if !sheet_exists {
        return Err(IoError::SheetNotFound(sheet_name.to_owned()));
    }
    let mut cum_cells = 0usize;
    let mut cum_bytes = 0usize;
    read_sheet_from_open_workbook(
        &mut workbook,
        sheet_name,
        options,
        &mut cum_cells,
        &mut cum_bytes,
    )
}

fn read_workbook_sheets<RS>(
    mut workbook: Sheets<RS>,
    options: &ExcelReadOptions,
) -> Result<WorkbookData, IoError>
where
    RS: Read + Seek,
{
    workbook.with_header_row(HeaderRow::Row(0));

    let names: Vec<String> = workbook
        .sheets_metadata()
        .iter()
        .filter(|meta| meta.typ == SheetType::WorkSheet)
        .map(|meta| meta.name.clone())
        .collect();

    if matches!(workbook, Sheets::Xlsx(_) | Sheets::Xlsb(_)) {
        let mut sheets = Vec::with_capacity(names.len());
        let mut pending: Vec<(String, SparseSheetBuilder)> = Vec::new();
        let mut held_entries = 0usize;
        let mut mat_cells = 0usize;
        let mut mat_bytes = 0usize;
        let mut planned_cells = 0usize;
        let mut planned_bytes = 0usize;

        for name in names {
            let Some(builder) = stream_sparse_sheet_from_workbook(
                &mut workbook,
                &name,
                options,
                planned_cells,
                planned_bytes,
            )?
            else {
                continue;
            };
            planned_cells = planned_cells.saturating_add(builder.planned_cells());
            planned_bytes = planned_bytes.saturating_add(builder.planned_bytes());
            held_entries = held_entries.saturating_add(builder.non_blank_len());
            pending.push((name, builder));

            if held_entries > MAX_DEFERRED_SPARSE_ENTRIES {
                for (p_name, p_builder) in pending.drain(..) {
                    let table =
                        p_builder.finish(&p_name, options, &mut mat_cells, &mut mat_bytes)?;
                    sheets.push(WorkbookSheet {
                        name: p_name,
                        table,
                    });
                }
                planned_cells = mat_cells;
                planned_bytes = mat_bytes;
                held_entries = 0;
            }
        }

        for (p_name, p_builder) in pending {
            let table = p_builder.finish(&p_name, options, &mut mat_cells, &mut mat_bytes)?;
            sheets.push(WorkbookSheet {
                name: p_name,
                table,
            });
        }

        return Ok(WorkbookData { sheets });
    }

    let mut sheets = Vec::with_capacity(names.len());
    let mut cum_cells = 0usize;
    let mut cum_bytes = 0usize;
    for name in names {
        let table = read_sheet_from_open_workbook(
            &mut workbook,
            &name,
            options,
            &mut cum_cells,
            &mut cum_bytes,
        )?;
        sheets.push(WorkbookSheet { name, table });
    }

    Ok(WorkbookData { sheets })
}

fn catch_calamine_panic<T, F>(op: F) -> Result<T, IoError>
where
    F: FnOnce() -> Result<T, IoError>,
{
    match catch_unwind(AssertUnwindSafe(op)) {
        Ok(res) => res,
        Err(payload) => {
            let detail = if let Some(msg) = payload.downcast_ref::<&str>() {
                (*msg).to_string()
            } else if let Some(msg) = payload.downcast_ref::<String>() {
                msg.clone()
            } else {
                "unexpected parser panic on malformed spreadsheet stream".to_string()
            };
            Err(IoError::InvalidExcel(format!(
                "corrupted Excel input caused parser failure: {detail}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use calamine::{CellErrorType, Data, ExcelDateTime as CalamineDateTime, ExcelDateTimeType};
    use rust_xlsxwriter::{ExcelDateTime as XlsxDateTime, Format, FormatBorder, Workbook};
    use sheetsense_core::TableView;

    use super::{
        is_excel_extension, normalize_excel_cell, read_excel_bytes, read_excel_bytes_with_options,
        read_excel_file, read_excel_sheet_bytes, ExcelReadOptions,
    };
    use crate::error::IoError;

    fn build_sample_multisheet_xlsx() -> Vec<u8> {
        let mut workbook = Workbook::new();
        let date_fmt = Format::new().set_num_format("yyyy-mm-dd");
        let datetime_fmt = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
        let border_fmt = Format::new().set_border(FormatBorder::Thin);

        let sheet1 = workbook.add_worksheet();
        sheet1.set_name("道具配置").expect("set sheet1 name");

        sheet1.write_string(2, 1, "编号").expect("write B3");
        sheet1.write_string(2, 2, "名称").expect("write C3");
        sheet1.write_string(2, 3, "数量").expect("write D3");
        sheet1.write_string(2, 4, "单价").expect("write E3");
        sheet1.write_string(2, 5, "启用").expect("write F3");
        sheet1.write_string(2, 6, "描述").expect("write G3");
        sheet1.write_string(2, 7, "更新时间").expect("write H3");

        sheet1.write_number(3, 1, 101.0).expect("write id 101");
        sheet1.write_string(3, 2, "新手礼包").expect("write CJK");
        sheet1.write_number(3, 3, 0.0).expect("write zero");
        sheet1.write_number(3, 4, 39.95).expect("write float");
        sheet1.write_boolean(3, 5, true).expect("write true");
        sheet1
            .write_string(3, 6, "首行文本\r\n次行文本\r末行文本")
            .expect("write multiline");
        let d1 = XlsxDateTime::from_ymd(2025, 5, 20).expect("valid date");
        sheet1
            .write_with_format(3, 7, &d1, &date_fmt)
            .expect("write formatted date");

        sheet1.write_number(4, 1, 102.0).expect("write id 102");
        sheet1.write_string(4, 2, "进阶宝箱").expect("write CJK 2");
        sheet1.write_number(4, 4, -0.0).expect("write -0.0");
        sheet1.write_boolean(4, 5, false).expect("write false");
        sheet1.write_string(4, 6, "普通说明").expect("write desc");
        let dt2 = XlsxDateTime::from_ymd(2025, 5, 20)
            .expect("valid date")
            .and_hms(14, 30, 5_u8)
            .expect("valid hms");
        sheet1
            .write_with_format(4, 7, &dt2, &datetime_fmt)
            .expect("write formatted datetime");

        sheet1
            .write_blank(25, 14, &border_fmt)
            .expect("write trailing blank");
        sheet1
            .write_string(30, 12, "   \t  ")
            .expect("write trailing whitespace");

        let sheet2 = workbook.add_worksheet();
        sheet2.set_name("EmptySheet").expect("set sheet2 name");

        let sheet3 = workbook.add_worksheet();
        sheet3.set_name("Summary").expect("set sheet3 name");
        sheet3.write_string(0, 0, "metric").expect("write metric");
        sheet3.write_string(0, 1, "total").expect("write total");
        sheet3.write_string(1, 0, "items").expect("write items");
        sheet3.write_number(1, 1, 2.0).expect("write 2");

        workbook.save_to_buffer().expect("save xlsx to buffer")
    }

    #[test]
    fn test_p0_01_sparse_xfd1048576_xlsx_aborts_before_dense_allocation() {
        // Sheet 1: non-blank cell at XFD1048576 (`row = 1_048_575`, `col = 16_383` => 17.18 billion cells).
        // `worksheet_cells_reader` must return `IoError::ResourceLimitExceeded` immediately without allocating!
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.set_name("Bomb").expect("set Bomb name");
        ws.write_string(0, 0, "A1").expect("write A1");
        ws.write_string(1_048_575, 16_383, "far_corner")
            .expect("write XFD1048576");
        let bomb_bytes = wb.save_to_buffer().expect("save sparse bomb xlsx");

        let err = read_excel_bytes(&bomb_bytes)
            .expect_err("sparse XFD1048576 non-blank cell must fail before allocation");
        assert!(matches!(err, IoError::ResourceLimitExceeded { .. }));

        // Conversely, a styled BLANK cell at XFD1048576 is ignored during streaming and succeeds cleanly!
        let mut wb_blank = Workbook::new();
        let border_fmt = Format::new().set_border(FormatBorder::Thin);
        let ws_b = wb_blank.add_worksheet();
        ws_b.set_name("SafeStyled").expect("set SafeStyled");
        ws_b.write_string(0, 0, "id").expect("write A1");
        ws_b.write_blank(1_048_575, 16_383, &border_fmt)
            .expect("write styled blank at XFD1048576");
        let safe_bytes = wb_blank.save_to_buffer().expect("save safe styled xlsx");
        let safe_wb =
            read_excel_bytes(&safe_bytes).expect("styled blank at XFD1048576 must not OOM");
        let safe_sheet = safe_wb.sheet("SafeStyled").expect("find SafeStyled");
        assert_eq!((safe_sheet.height(), safe_sheet.width()), (1, 1));
    }

    #[test]
    fn test_p2_04_single_sheet_loading_skips_unrelated_oversized_sheets() {
        let mut wb = Workbook::new();
        let huge = wb.add_worksheet();
        huge.set_name("UnrelatedHuge").expect("name huge");
        huge.write_string(1_048_575, 16_383, "boom")
            .expect("write far cell");

        let target = wb.add_worksheet();
        target.set_name("Target").expect("name target");
        target.write_string(0, 0, "id").expect("write id");
        target.write_string(1, 0, "ok").expect("write ok");

        let bytes = wb.save_to_buffer().expect("save xlsx");
        // Full workbook read fails on `UnrelatedHuge`, whereas `read_excel_sheet_bytes(..., "Target")`
        // never parses `UnrelatedHuge` and succeeds!
        assert!(read_excel_bytes(&bytes).is_err());
        let target_table = read_excel_sheet_bytes(&bytes, "Target")
            .expect("single-sheet reader must skip unrelated sheets");
        assert_eq!(target_table.cell(0, 1), Some("ok"));

        // Cumulative workbook cell cap across multiple small sheets
        let small_bytes = build_sample_multisheet_xlsx();
        let tight_opts = ExcelReadOptions {
            max_sheet_cells: 40,
            max_workbook_cells: 42,
            max_bytes: 1024 * 1024,
        };
        assert!(matches!(
            read_excel_bytes_with_options(&small_bytes, &tight_opts),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
    }

    #[test]
    fn test_multisheet_xlsx_cjk_zero_vs_empty_and_leading_offsets() {
        let xlsx_bytes = build_sample_multisheet_xlsx();
        let wb = read_excel_bytes(&xlsx_bytes).expect("parse sample multisheet xlsx");

        assert!(!wb.is_empty());
        assert_eq!(wb.len(), 3);
        let names: Vec<&str> = wb.sheet_names().collect();
        assert_eq!(names, vec!["道具配置", "EmptySheet", "Summary"]);
        assert!(wb.sheet("DoesNotExist").is_none());

        let cfg = wb.sheet("道具配置").expect("find 道具配置");
        assert_eq!(cfg.height(), 5);
        assert_eq!(cfg.width(), 8);

        for r in 0..2 {
            for c in 0..8 {
                assert_eq!(cfg.cell(c, r), Some(""));
            }
        }
        for r in 0..5 {
            assert_eq!(cfg.cell(0, r), Some(""));
        }

        assert_eq!(cfg.cell(1, 2), Some("编号"));
        assert_eq!(cfg.cell(7, 2), Some("更新时间"));
        assert_eq!(cfg.cell(1, 3), Some("101"));
        assert_eq!(cfg.cell(2, 3), Some("新手礼包"));
        assert_eq!(cfg.cell(3, 3), Some("0"));
        assert_eq!(cfg.cell(4, 3), Some("39.95"));
        assert_eq!(cfg.cell(5, 3), Some("true"));
        assert_eq!(cfg.cell(6, 3), Some("首行文本\n次行文本\n末行文本"));
        assert_eq!(cfg.cell(7, 3), Some("2025-05-20"));

        assert_eq!(cfg.cell(1, 4), Some("102"));
        assert_eq!(cfg.cell(2, 4), Some("进阶宝箱"));
        assert_eq!(cfg.cell(3, 4), Some(""));
        assert_eq!(cfg.cell(4, 4), Some("0"));
        assert_eq!(cfg.cell(5, 4), Some("false"));
        assert_eq!(cfg.cell(6, 4), Some("普通说明"));
        assert_eq!(cfg.cell(7, 4), Some("2025-05-20 14:30:05"));

        let empty_sheet = wb.sheet("EmptySheet").expect("find EmptySheet");
        assert_eq!(empty_sheet.width(), 0);
        assert_eq!(empty_sheet.height(), 0);
        assert!(empty_sheet.is_effectively_empty());

        let summary = wb.sheet("Summary").expect("find Summary");
        assert_eq!(summary.width(), 2);
        assert_eq!(summary.height(), 2);
        assert_eq!(summary.cell(0, 0), Some("metric"));
        assert_eq!(summary.cell(1, 1), Some("2"));
    }

    #[test]
    fn test_corrupted_truncated_empty_and_garbage_bytes_return_err_without_panic() {
        let empty_err = read_excel_bytes(&[]).expect_err("empty bytes must fail");
        assert!(matches!(empty_err, IoError::InvalidExcel(_)));

        assert!(read_excel_bytes(b"not an excel workbook at all").is_err());
        assert!(read_excel_bytes(&[0xFF, 0x00, 0xFE, 0xAB, 0x12, 0x34]).is_err());
        assert!(read_excel_bytes(b"PK\x03\x04\x14\x00\x00\x00corrupted-zip-payload").is_err());

        let mut fake_xls = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        fake_xls.extend_from_slice(&[0x55; 96]);
        assert!(read_excel_bytes(&fake_xls).is_err());

        let valid_xlsx = build_sample_multisheet_xlsx();
        for cut in [
            1_usize,
            4,
            32,
            128,
            valid_xlsx.len() / 2,
            valid_xlsx.len().saturating_sub(8),
        ] {
            if cut < valid_xlsx.len() {
                assert!(
                    read_excel_bytes(&valid_xlsx[..cut]).is_err(),
                    "truncated xlsx at {cut} bytes must return Err cleanly"
                );
            }
        }
    }

    #[test]
    fn test_read_excel_sheet_bytes_existing_and_missing() {
        let xlsx_bytes = build_sample_multisheet_xlsx();

        let summary =
            read_excel_sheet_bytes(&xlsx_bytes, "Summary").expect("read existing Summary sheet");
        assert_eq!(summary.width(), 2);
        assert_eq!(summary.height(), 2);
        assert_eq!(summary.cell(0, 1), Some("items"));
        assert_eq!(summary.cell(1, 1), Some("2"));

        let missing_err = read_excel_sheet_bytes(&xlsx_bytes, "NonExistentSheet")
            .expect_err("missing sheet must return SheetNotFound");
        match missing_err {
            IoError::SheetNotFound(name) => assert_eq!(name, "NonExistentSheet"),
            other => panic!("expected IoError::SheetNotFound, got {other:?}"),
        }

        let empty_err = read_excel_sheet_bytes(&[], "Summary")
            .expect_err("empty bytes must return InvalidExcel");
        assert!(matches!(empty_err, IoError::InvalidExcel(_)));
    }

    #[test]
    fn test_normalize_excel_cell_variants() {
        assert_eq!(normalize_excel_cell(&Data::Empty), "");
        assert_eq!(normalize_excel_cell(&Data::Int(0)), "0");
        assert_eq!(normalize_excel_cell(&Data::Int(-99)), "-99");
        assert_eq!(normalize_excel_cell(&Data::Float(0.0)), "0");
        assert_eq!(normalize_excel_cell(&Data::Float(-0.0)), "0");
        assert_eq!(normalize_excel_cell(&Data::Float(101.0)), "101");
        assert_eq!(normalize_excel_cell(&Data::Float(12.5)), "12.5");
        assert_eq!(normalize_excel_cell(&Data::Bool(true)), "true");
        assert_eq!(normalize_excel_cell(&Data::Bool(false)), "false");
        assert_eq!(
            normalize_excel_cell(&Data::String("plain_ascii".to_string())),
            "plain_ascii"
        );
        assert_eq!(
            normalize_excel_cell(&Data::String("a\r\nb\rc\nd".to_string())),
            "a\nb\nc\nd"
        );
        assert_eq!(
            normalize_excel_cell(&Data::DateTimeIso("2025-05-20\r\n".to_string())),
            "2025-05-20\n"
        );
        assert_eq!(
            normalize_excel_cell(&Data::DurationIso("PT15M".to_string())),
            "PT15M"
        );
        assert_eq!(
            normalize_excel_cell(&Data::Error(CellErrorType::Div0)),
            "#DIV/0!"
        );

        let dur_dt = CalamineDateTime::new(1.5, ExcelDateTimeType::TimeDelta, false);
        assert_eq!(normalize_excel_cell(&Data::DateTime(dur_dt)), "36:00:00");
    }

    #[test]
    fn test_is_excel_extension_case_insensitive() {
        for valid in [
            "report.xlsx",
            "REPORT.XLSX",
            "macro.Xlsm",
            "legacy.xls",
            "binary.XLSB",
            "libre.ods",
            "addin.XLA",
            "addin2.xlam",
        ] {
            assert!(
                is_excel_extension(Path::new(valid)),
                "expected {valid} to be recognized as Excel extension"
            );
        }

        for non_excel in ["data.csv", "data.tsv", "notes.txt", "archive.zip", "no_ext"] {
            assert!(
                !is_excel_extension(Path::new(non_excel)),
                "expected {non_excel} not to be recognized as Excel extension"
            );
        }
    }

    #[test]
    fn test_read_excel_file_disk_roundtrip_and_errors() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let base_dir = std::env::temp_dir();

        let valid_path = base_dir.join(format!("sheetsense_excel_io_test_{pid}_{id}.xlsx"));
        let empty_path = base_dir.join(format!("sheetsense_excel_io_empty_{pid}_{id}.xlsx"));
        let missing_path = base_dir.join(format!("sheetsense_excel_io_missing_{pid}_{id}.xlsx"));

        let xlsx_bytes = build_sample_multisheet_xlsx();
        std::fs::write(&valid_path, &xlsx_bytes).expect("write temp xlsx");
        std::fs::write(&empty_path, b"").expect("write empty temp xlsx");

        let wb_res = read_excel_file(&valid_path);
        let empty_res = read_excel_file(&empty_path);
        let missing_res = read_excel_file(&missing_path);

        let _ = std::fs::remove_file(&valid_path);
        let _ = std::fs::remove_file(&empty_path);

        let wb = wb_res.expect("read valid xlsx file from disk");
        assert_eq!(wb.len(), 3);
        assert_eq!(
            wb.sheet("道具配置").and_then(|t| t.cell(2, 3)),
            Some("新手礼包")
        );

        assert!(matches!(empty_res, Err(IoError::InvalidExcel(_))));
        assert!(matches!(missing_res, Err(IoError::Io(_))));
    }

    fn build_custom_zip(entries: &[(&str, &[u8], zip::CompressionMethod)]) -> Vec<u8> {
        use std::io::Write;
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            for &(name, data, method) in entries {
                let opts = zip::write::SimpleFileOptions::default().compression_method(method);
                zw.start_file(name, opts).expect("start zip entry");
                zw.write_all(data).expect("write zip entry");
            }
            zw.finish().expect("finish zip");
        }
        cursor.into_inner()
    }

    fn build_minimal_xlsx_zip(
        xl_dir: &str,
        sheets: &[(&str, &str)],
        sst_xml: Option<&str>,
    ) -> Vec<u8> {
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        let rels = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="{xl_dir}workbook.xml"/>
</Relationships>"#
        );
        entries.push(("_rels/.rels".to_string(), rels.into_bytes()));

        let mut sheet_tags = String::new();
        let mut wb_rels_tags = String::new();
        for (i, &(name, body)) in sheets.iter().enumerate() {
            let id = i + 1;
            sheet_tags.push_str(&format!(
                r#"<sheet name="{name}" sheetId="{id}" r:id="rId{id}"/>"#
            ));
            wb_rels_tags.push_str(&format!(
                r#"<Relationship Id="rId{id}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet{id}.xml"/>"#
            ));
            let ws_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{body}</sheetData></worksheet>"#
            );
            entries.push((
                format!("{xl_dir}worksheets/sheet{id}.xml"),
                ws_xml.into_bytes(),
            ));
        }

        if let Some(sst) = sst_xml {
            let sst_rid = sheets.len() + 1;
            wb_rels_tags.push_str(&format!(
                r#"<Relationship Id="rId{sst_rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>"#
            ));
            entries.push((
                format!("{xl_dir}sharedStrings.xml"),
                sst.as_bytes().to_vec(),
            ));
        }

        let wb_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>{sheet_tags}</sheets></workbook>"#
        );
        let wb_rels = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{wb_rels_tags}</Relationships>"#
        );
        entries.push((format!("{xl_dir}workbook.xml"), wb_xml.into_bytes()));
        entries.push((
            format!("{xl_dir}_rels/workbook.xml.rels"),
            wb_rels.into_bytes(),
        ));

        let refs: Vec<(&str, &[u8], zip::CompressionMethod)> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice(), zip::CompressionMethod::Deflated))
            .collect();
        build_custom_zip(&refs)
    }

    fn build_minimal_ods(content_tables_xml: &str) -> Vec<u8> {
        let mimetype = b"application/vnd.oasis.opendocument.spreadsheet";
        let manifest = br#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2">
<manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/>
<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>
</manifest:manifest>"#;
        let content = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2">
<office:body><office:spreadsheet>{content_tables_xml}</office:spreadsheet></office:body>
</office:document-content>"#
        );
        build_custom_zip(&[
            ("mimetype", mimetype, zip::CompressionMethod::Stored),
            (
                "META-INF/manifest.xml",
                manifest,
                zip::CompressionMethod::Deflated,
            ),
            (
                "content.xml",
                content.as_bytes(),
                zip::CompressionMethod::Deflated,
            ),
        ])
    }

    fn push_biff_record(out: &mut Vec<u8>, typ: u16, payload: &[u8]) {
        out.extend_from_slice(&typ.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(payload);
    }

    /// Wraps a BIFF8 `Workbook` stream into a valid minimal MS-CFB OLE2 `.xls` file (512-byte sectors).
    fn wrap_biff8_in_ole2(wb_stream: &[u8], inject_fat_cycle: bool) -> Vec<u8> {
        let sector_size = 512usize;
        // Pad workbook stream to >= 4096 bytes so it always lives in standard sectors (no mini-FAT needed).
        let wb_len = wb_stream.len();
        let padded_wb_len = wb_len.max(4096).div_ceil(sector_size) * sector_size;
        let wb_sectors = padded_wb_len / sector_size;
        // Sector layout:
        //   0: FAT sector
        //   1: Directory sector
        //   2..(2 + wb_sectors): Workbook stream sectors
        let total_sectors = 2 + wb_sectors;
        assert!(total_sectors <= 128, "test helper fits within 1 FAT sector");

        let mut file = vec![0u8; (1 + total_sectors) * sector_size];
        // CFB Header (sector -1, offset 0..512)
        file[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        file[24..26].copy_from_slice(&0x003Eu16.to_le_bytes()); // minor version
        file[26..28].copy_from_slice(&0x0003u16.to_le_bytes()); // v3
        file[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes()); // byte order LE
        file[30..32].copy_from_slice(&0x0009u16.to_le_bytes()); // sector shift = 512
        file[32..34].copy_from_slice(&0x0006u16.to_le_bytes()); // mini shift = 64
        file[44..48].copy_from_slice(&1u32.to_le_bytes()); // num FAT sectors = 1
        file[48..52].copy_from_slice(&1u32.to_le_bytes()); // dir start = sector 1
        file[56..60].copy_from_slice(&4096u32.to_le_bytes()); // mini cutoff
        file[60..64].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes()); // mini FAT start = ENDOFCHAIN
        file[64..68].copy_from_slice(&0u32.to_le_bytes()); // mini FAT len = 0
        file[68..72].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes()); // DIFAT start = ENDOFCHAIN
        file[72..76].copy_from_slice(&0u32.to_le_bytes()); // DIFAT len = 0
                                                           // DIFAT[0] = sector 0 (FAT), rest = FREESECT
        file[76..80].copy_from_slice(&0u32.to_le_bytes());
        for off in (80..512).step_by(4) {
            file[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }

        // Sector 0: FAT
        let fat_base = sector_size;
        for i in 0..128 {
            let val: u32 = if i == 0 {
                0xFFFF_FFFD // FATSECT
            } else if i == 1 {
                if inject_fat_cycle {
                    1 // self-cycle on directory sector!
                } else {
                    0xFFFF_FFFE // ENDOFCHAIN
                }
            } else if i >= 2 && i < 2 + wb_sectors {
                if i + 1 < 2 + wb_sectors {
                    (i + 1) as u32
                } else {
                    0xFFFF_FFFE
                }
            } else {
                0xFFFF_FFFF // FREESECT
            };
            file[fat_base + i * 4..fat_base + i * 4 + 4].copy_from_slice(&val.to_le_bytes());
        }

        // Sector 1: Directory entries (Root Entry + Workbook)
        let dir_base = 2 * sector_size;
        // Entry 0: "Root Entry"
        let root_name: Vec<u16> = "Root Entry\0".encode_utf16().collect();
        for (i, u) in root_name.iter().enumerate() {
            file[dir_base + i * 2..dir_base + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        file[dir_base + 64..dir_base + 66]
            .copy_from_slice(&((root_name.len() * 2) as u16).to_le_bytes());
        file[dir_base + 66] = 5; // Root Storage
        file[dir_base + 67] = 1; // Black
        file[dir_base + 68..dir_base + 72].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        file[dir_base + 72..dir_base + 76].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        file[dir_base + 76..dir_base + 80].copy_from_slice(&1u32.to_le_bytes()); // child = Entry 1
        file[dir_base + 116..dir_base + 120].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());

        // Entry 1: "Workbook"
        let e1 = dir_base + 128;
        let wb_name: Vec<u16> = "Workbook\0".encode_utf16().collect();
        for (i, u) in wb_name.iter().enumerate() {
            file[e1 + i * 2..e1 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        file[e1 + 64..e1 + 66].copy_from_slice(&((wb_name.len() * 2) as u16).to_le_bytes());
        file[e1 + 66] = 2; // Stream
        file[e1 + 67] = 1; // Black
        file[e1 + 68..e1 + 72].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        file[e1 + 72..e1 + 76].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        file[e1 + 76..e1 + 80].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        file[e1 + 116..e1 + 120].copy_from_slice(&2u32.to_le_bytes()); // start = sector 2
        file[e1 + 120..e1 + 124].copy_from_slice(&(padded_wb_len as u32).to_le_bytes());

        // Sector 2..: Workbook bytes
        let wb_base = 3 * sector_size;
        file[wb_base..wb_base + wb_len].copy_from_slice(wb_stream);
        file
    }

    struct TestXlsSheet<'a> {
        name: &'a str,
        dims: Option<(u32, u32, u16, u16)>,
        numbers: &'a [(u16, u16, f64)],
    }

    fn build_minimal_biff8_xls(sheets: &[TestXlsSheet<'_>], inject_fat_cycle: bool) -> Vec<u8> {
        let mut globals = Vec::new();
        // Workbook Globals BOF (BIFF8, dt=0x0005)
        let mut bof_wb = [0u8; 16];
        bof_wb[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
        bof_wb[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        push_biff_record(&mut globals, 0x0809, &bof_wb);
        // CodePage = 1200 (UTF-16LE)
        push_biff_record(&mut globals, 0x0042, &1200u16.to_le_bytes());

        // Placeholder BoundSheet8 records (patch offsets once sheet substreams are placed)
        let mut bs_offsets = Vec::new();
        for s in sheets {
            let mut bs = Vec::new();
            bs.extend_from_slice(&0u32.to_le_bytes()); // lbPlyPos placeholder
            bs.push(0x00); // Visible
            bs.push(0x00); // WorkSheet
            bs.push(s.name.len() as u8);
            bs.push(0x00); // compressed Latin-1
            bs.extend_from_slice(s.name.as_bytes());
            bs_offsets.push(globals.len() + 4);
            push_biff_record(&mut globals, 0x0085, &bs);
        }
        push_biff_record(&mut globals, 0x000A, &[]); // EOF

        let mut stream = globals;
        for (idx, s) in sheets.iter().enumerate() {
            let pos = stream.len() as u32;
            let off = bs_offsets[idx];
            stream[off..off + 4].copy_from_slice(&pos.to_le_bytes());

            let mut bof_ws = [0u8; 16];
            bof_ws[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
            bof_ws[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
            push_biff_record(&mut stream, 0x0809, &bof_ws);

            if let Some((rf, rl, cf, cl)) = s.dims {
                let mut dims = [0u8; 14];
                dims[0..4].copy_from_slice(&rf.to_le_bytes());
                dims[4..8].copy_from_slice(&rl.to_le_bytes());
                dims[8..10].copy_from_slice(&cf.to_le_bytes());
                dims[10..12].copy_from_slice(&cl.to_le_bytes());
                push_biff_record(&mut stream, 0x0200, &dims);
            }

            for &(r, c, val) in s.numbers {
                let mut rec = [0u8; 14];
                rec[0..2].copy_from_slice(&r.to_le_bytes());
                rec[2..4].copy_from_slice(&c.to_le_bytes());
                rec[4..6].copy_from_slice(&0u16.to_le_bytes()); // ixfe
                rec[6..14].copy_from_slice(&val.to_le_bytes());
                push_biff_record(&mut stream, 0x0203, &rec);
            }

            push_biff_record(&mut stream, 0x000A, &[]); // EOF
        }

        wrap_biff8_in_ole2(&stream, inject_fat_cycle)
    }

    #[test]
    fn test_n02_xlsx_sst_unique_count_and_shared_strings_size_guard() {
        // Case 62: ~1 KB XLSX with forged `uniqueCount="1000000000000"` must return
        // `IoError::ResourceLimitExceeded` cleanly BEFORE `calamine` calls `Vec::reserve`.
        for bad_sst in [
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1" uniqueCount="1000000000000"><si><t>x</t></si></sst>"#,
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" uniqueCount="4611686018427387904"><si><t>x</t></si></sst>"#,
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" uniqueCount="18446744073709551615"><si><t>x</t></si></sst>"#,
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="1000000000000" uniqueCount="1"><si><t>x</t></si></sst>"#,
            r#"<?xml version="1.0" encoding="UTF-8"?><x:sst xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main" uniqueCount="1000000000000"/>"#,
        ] {
            let xlsx = build_minimal_xlsx_zip(
                "xl/",
                &[("S", r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#)],
                Some(bad_sst),
            );
            let err = read_excel_bytes(&xlsx).expect_err("forged sst count must fail cleanly");
            assert!(
                matches!(err, IoError::ResourceLimitExceeded { .. }),
                "expected ResourceLimitExceeded, got {err:?}"
            );
        }

        // Bypass test: custom `xl_path` via `_rels/.rels` (`custom/sharedStrings.xml`).
        let custom_dir_bomb = build_minimal_xlsx_zip(
            "custom/",
            &[("S", r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#)],
            Some(
                r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" uniqueCount="999999999999"><si><t>x</t></si></sst>"#,
            ),
        );
        assert!(matches!(
            read_excel_bytes(&custom_dir_bomb),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Case 63: huge `sharedStrings.xml` payload without `uniqueCount`, exceeding `max_bytes`
        // in both full-workbook and single-sheet modes!
        let big_payload = "A".repeat(4096);
        let sst_bomb = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>{big_payload}</t></si></sst>"#
        );
        let xlsx_bomb = build_minimal_xlsx_zip(
            "xl/",
            &[(
                "S",
                r#"<row r="1"><c r="A1" t="inlineStr"><is><t>tiny</t></is></c></row>"#,
            )],
            Some(&sst_bomb),
        );
        let tight = ExcelReadOptions {
            max_bytes: 2048,
            ..ExcelReadOptions::default()
        };
        assert!(matches!(
            read_excel_bytes_with_options(&xlsx_bomb, &tight),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
        assert!(matches!(
            super::read_excel_sheet_bytes_with_options(&xlsx_bomb, "S", &tight),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
    }

    #[test]
    fn test_n03_sparse_builder_exact_budget_dedup_and_multisheet_deferred_guard() {
        // Case 64: Exact DenseArena byte formula `(1 + 1) * 8 + 1 * 4 + 300 = 320` bytes.
        let zh100 = "中".repeat(100);
        let c64 = build_minimal_xlsx_zip(
            "xl/",
            &[(
                "U",
                &format!(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>{zh100}</t></is></c></row>"#),
            )],
            None,
        );
        assert!(matches!(
            read_excel_bytes_with_options(
                &c64,
                &ExcelReadOptions {
                    max_bytes: 319,
                    ..ExcelReadOptions::default()
                }
            ),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
        let ok_c64 = read_excel_bytes_with_options(
            &c64,
            &ExcelReadOptions {
                max_bytes: 320,
                ..ExcelReadOptions::default()
            },
        )
        .expect("exact 320-byte budget must succeed");
        assert_eq!(
            ok_c64.sheet("U").and_then(|t| t.cell(0, 0)),
            Some(zh100.as_str())
        );

        // Case 60: 2 cells spanning 1,000,000 x 64 = 64,000,000 cells -> 768,000,010 B > 512 MiB;
        // rejected immediately in `push_cell` before any dense buffer allocation!
        let c60 = build_minimal_xlsx_zip(
            "xl/",
            &[(
                "Big",
                r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="1000000"><c r="BL1000000"><v>2</v></c></row>"#,
            )],
            None,
        );
        assert!(matches!(
            read_excel_bytes(&c60),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Case 59: 3 sparse sheets x 40M cells each -> fails during deferred sparse scan on S2!
        let c59_body = r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="1000000"><c r="AN1000000"><v>2</v></c></row>"#;
        let c59 = build_minimal_xlsx_zip(
            "xl/",
            &[("S1", c59_body), ("S2", c59_body), ("S3", c59_body)],
            None,
        );
        let err_c59 =
            read_excel_bytes(&c59).expect_err("3x40M sparse sheets must exceed max_bytes");
        assert!(matches!(
            err_c59,
            IoError::ResourceLimitExceeded { ref context, .. } if context.contains("S2")
        ));

        // Case 61 (small): duplicate `<c r="A1">` overwrites stay O(1) memory with accurate utf8 accounting.
        let mut dup_small_body = String::from(r#"<row r="1">"#);
        for _ in 0..500 {
            dup_small_body
                .push_str(r#"<c r="A1" t="inlineStr"><is><t>longer_prev_val</t></is></c>"#);
        }
        dup_small_body.push_str(r#"<c r="A1" t="inlineStr"><is><t>ok</t></is></c></row>"#);
        let dup_small_xlsx = build_minimal_xlsx_zip("xl/", &[("Dup", &dup_small_body)], None);
        let dup_tbl = read_excel_bytes_with_options(
            &dup_small_xlsx,
            &ExcelReadOptions {
                max_sheet_cells: 10,
                max_workbook_cells: 10,
                max_bytes: 128,
            },
        )
        .expect("500 overwrites of A1 must stay within 1-cell budget");
        assert_eq!(dup_tbl.sheet("Dup").and_then(|t| t.cell(0, 0)), Some("ok"));

        // Case 61 (flood): > 100,000 duplicate `<c r="A1">` tags trip the overwrite flood guard.
        let mut dup_flood_body = String::from(r#"<row r="1">"#);
        for _ in 0..100_050 {
            dup_flood_body.push_str(r#"<c r="A1"><v>1</v></c>"#);
        }
        dup_flood_body.push_str("</row>");
        let dup_flood_xlsx = build_minimal_xlsx_zip("xl/", &[("Dup", &dup_flood_body)], None);
        assert!(matches!(
            read_excel_bytes(&dup_flood_xlsx),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
    }

    #[test]
    fn test_n03_ods_valid_and_repeated_cell_or_text_s_bombs() {
        // Legitimate ODS with LibreOffice-style trailing empty repeated rows/cols must succeed!
        let valid_ods = build_minimal_ods(concat!(
            r#"<table:table table:name="Sheet1">"#,
            r#"<table:table-row>"#,
            r#"<table:table-cell office:value-type="string"><text:p>id</text:p></table:table-cell>"#,
            r#"<table:table-cell office:value-type="string"><text:p>val</text:p></table:table-cell>"#,
            r#"<table:table-cell table:number-columns-repeated="1022"/>"#,
            r#"</table:table-row>"#,
            r#"<table:table-row>"#,
            r#"<table:table-cell office:value-type="float" office:value="42"><text:p>42</text:p></table:table-cell>"#,
            r#"<table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell>"#,
            r#"<table:table-cell table:number-columns-repeated="1022"/>"#,
            r#"</table:table-row>"#,
            r#"<table:table-row table:number-rows-repeated="1048570">"#,
            r#"<table:table-cell table:number-columns-repeated="1024"/>"#,
            r#"</table:table-row>"#,
            r#"</table:table>"#,
        ));
        let wb =
            read_excel_bytes(&valid_ods).expect("valid ODS with empty trailing repeats must parse");
        let s = wb.sheet("Sheet1").expect("Sheet1 exists");
        assert_eq!((s.height(), s.width()), (2, 2));
        assert_eq!(s.cell(0, 1), Some("42"));
        assert_eq!(s.cell(1, 1), Some("ok"));

        // Case 65: 807 B ODS bomb (300 repeated rows x 16,384 repeated non-empty columns).
        let bomb_300 = build_minimal_ods(
            r#"<table:table table:name="T0">
<table:table-row table:number-rows-repeated="300">
  <table:table-cell table:number-columns-repeated="16384" office:value-type="float" office:value="1"><text:p>1</text:p></table:table-cell>
</table:table-row>
</table:table>"#,
        );
        assert!(matches!(
            read_excel_bytes(&bomb_300),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
        assert!(matches!(
            read_excel_sheet_bytes(&bomb_300, "T0"),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Adversarial bypass: `<text:s text:c="1000000000"/>` space expansion bomb!
        let text_s_bomb = build_minimal_ods(
            r#"<table:table table:name="S">
<table:table-row>
  <table:table-cell office:value-type="string"><text:p>a<text:s text:c="1000000000"/></text:p></table:table-cell>
</table:table-row>
</table:table>"#,
        );
        assert!(matches!(
            read_excel_bytes(&text_s_bomb),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
    }

    #[test]
    fn test_n03_xls_valid_empty_scoped_and_adversarial_biff8_bombs() {
        // Legitimate 2-sheet XLS (one populated sheet + one empty sheet with rl=0, cl=0).
        let valid_xls = build_minimal_biff8_xls(
            &[
                TestXlsSheet {
                    name: "Data",
                    dims: Some((0, 2, 0, 2)),
                    numbers: &[(0, 0, 10.0), (1, 1, 20.5)],
                },
                TestXlsSheet {
                    name: "Empty",
                    dims: Some((0, 0, 0, 0)),
                    numbers: &[],
                },
            ],
            false,
        );
        let wb = read_excel_bytes(&valid_xls).expect("valid BIFF8 XLS must parse cleanly");
        assert_eq!(wb.len(), 2);
        let data = wb.sheet("Data").expect("Data sheet");
        assert_eq!(data.cell(0, 0), Some("10"));
        assert_eq!(data.cell(1, 1), Some("20.5"));
        let empty = wb.sheet("Empty").expect("Empty sheet");
        assert!(empty.is_effectively_empty());

        // Case 66a: forged DIMENSIONS `rl=0xFFFFFFFF, cl=0xFFFF` (would abort in calamine!).
        let abort_xls = build_minimal_biff8_xls(
            &[TestXlsSheet {
                name: "Bomb",
                dims: Some((0, 0xFFFF_FFFF, 0, 0xFFFF)),
                numbers: &[(0, 0, 1.0)],
            }],
            false,
        );
        assert!(matches!(
            read_excel_bytes(&abort_xls),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Case 66b: forged DIMENSIONS `rl=1_048_576, cl=256` (10.26 GiB spike in calamine!).
        let dims_1m_xls = build_minimal_biff8_xls(
            &[TestXlsSheet {
                name: "Bomb",
                dims: Some((0, 1_048_576, 0, 256)),
                numbers: &[(0, 0, 1.0)],
            }],
            false,
        );
        assert!(matches!(
            read_excel_bytes(&dims_1m_xls),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Adversarial bypass 1: underflowing DIMENSIONS (`rf=10, rl=5`).
        let underflow_xls = build_minimal_biff8_xls(
            &[TestXlsSheet {
                name: "Underflow",
                dims: Some((10, 5, 0, 2)),
                numbers: &[(0, 0, 1.0)],
            }],
            false,
        );
        assert!(matches!(
            read_excel_bytes(&underflow_xls),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Adversarial bypass 2: omitted DIMENSIONS + corner cells at (0,0) and (65535,255)!
        let no_dims_corners_xls = build_minimal_biff8_xls(
            &[TestXlsSheet {
                name: "Sneaky",
                dims: None,
                numbers: &[(0, 0, 1.0), (65_535, 255, 2.0)],
            }],
            false,
        );
        assert!(matches!(
            read_excel_bytes(&no_dims_corners_xls),
            Err(IoError::ResourceLimitExceeded { .. })
        ));

        // Adversarial bypass 3: OLE2 FAT cycle must error cleanly instead of hanging.
        let cycle_xls = build_minimal_biff8_xls(
            &[TestXlsSheet {
                name: "Cycle",
                dims: Some((0, 1, 0, 1)),
                numbers: &[(0, 0, 1.0)],
            }],
            true,
        );
        assert!(matches!(
            read_excel_bytes(&cycle_xls),
            Err(IoError::InvalidExcel(_))
        ));

        // Single-sheet scoping on multi-sheet XLS: S1 (2x2) succeeds under max_sheet_cells=10 even
        // when S2 is 20x20 (400 cells > 10), while full workbook read rejects S2.
        let scoped_xls = build_minimal_biff8_xls(
            &[
                TestXlsSheet {
                    name: "S1",
                    dims: Some((0, 2, 0, 2)),
                    numbers: &[(0, 0, 1.0), (1, 1, 2.0)],
                },
                TestXlsSheet {
                    name: "S2",
                    dims: Some((0, 20, 0, 20)),
                    numbers: &[(0, 0, 1.0), (19, 19, 2.0)],
                },
            ],
            false,
        );
        let tight = ExcelReadOptions {
            max_sheet_cells: 10,
            max_workbook_cells: 10,
            max_bytes: 1024 * 1024,
        };
        assert!(matches!(
            read_excel_bytes_with_options(&scoped_xls, &tight),
            Err(IoError::ResourceLimitExceeded { .. })
        ));
        let s1 = super::read_excel_sheet_bytes_with_options(&scoped_xls, "S1", &tight)
            .expect("single-sheet XLS read must scope logical limits to S1");
        assert_eq!(s1.cell(1, 1), Some("2"));
    }
}
