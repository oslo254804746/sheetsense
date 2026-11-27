//! Multi-format Excel and OpenDocument workbook reader (`.xlsx`, `.xlsm`, `.xls`, `.xlsb`, `.ods`)
//! built on `calamine`, preserving physical `A1` `(0, 0)` coordinates and normalizing cell values
//! without panicking on malformed or truncated inputs.

use std::io::{Cursor, Read, Seek};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

use calamine::{
    open_workbook_auto, open_workbook_auto_from_rs, Data, DataType, HeaderRow, Range, Reader,
    SheetType, Sheets,
};
use sheetsense_core::DenseTable;

use crate::error::IoError;

/// Upper bound on materialized cells per worksheet (`64,000,000` cells, e.g. `800,000 x 80`)
/// to prevent out-of-memory allocation on adversarial or sparse million-row sheets.
const MAX_MATERIALIZED_CELLS: usize = 64_000_000;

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
        Data::DateTime(dt) => {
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
        Data::DateTimeIso(s) | Data::DurationIso(s) => normalize_line_endings(s),
        Data::Error(err) => err.to_string(),
    }
}

/// Parses all worksheets from an in-memory Excel or OpenDocument byte slice.
///
/// Auto-detects `.xlsx`, `.xlsm`, `.xls`, `.xlsb`, and `.ods` streams, preserves 0-based
/// coordinates from `A1` `(0, 0)`, trims trailing blank rows/columns, and returns `Err` cleanly
/// without panicking on empty, truncated, or corrupted inputs.
pub fn read_excel_bytes(bytes: &[u8]) -> Result<WorkbookData, IoError> {
    if bytes.is_empty() {
        return Err(IoError::InvalidExcel("empty Excel byte stream".to_string()));
    }
    catch_calamine_panic(|| {
        let workbook = open_workbook_auto_from_rs(Cursor::new(bytes))?;
        read_workbook_sheets(workbook)
    })
}

/// Parses all worksheets from an Excel or OpenDocument file on disk.
pub fn read_excel_file(path: impl AsRef<Path>) -> Result<WorkbookData, IoError> {
    let path = path.as_ref();
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(IoError::InvalidExcel("empty Excel file".to_string()));
    }
    catch_calamine_panic(|| {
        let workbook = open_workbook_auto(path)?;
        read_workbook_sheets(workbook)
    })
}

/// Parses a single named worksheet from an in-memory Excel or OpenDocument byte slice.
///
/// Returns [`IoError::SheetNotFound`] if `sheet_name` does not exist in the workbook.
pub fn read_excel_sheet_bytes(bytes: &[u8], sheet_name: &str) -> Result<DenseTable, IoError> {
    if bytes.is_empty() {
        return Err(IoError::InvalidExcel("empty Excel byte stream".to_string()));
    }
    catch_calamine_panic(|| {
        let mut workbook = open_workbook_auto_from_rs(Cursor::new(bytes))?;
        workbook.with_header_row(HeaderRow::Row(0));

        let sheet_exists = workbook
            .sheets_metadata()
            .iter()
            .any(|meta| meta.typ == SheetType::WorkSheet && meta.name == sheet_name);
        if !sheet_exists {
            return Err(IoError::SheetNotFound(sheet_name.to_owned()));
        }

        let range = workbook.worksheet_range(sheet_name)?;
        range_to_dense_table(&range)
    })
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

fn range_to_dense_table(range: &Range<Data>) -> Result<DenseTable, IoError> {
    if range.is_empty() {
        return Ok(DenseTable::empty());
    }

    let (start_r, start_c) = range.start().unwrap_or((0, 0));
    let (_end_r, _end_c) = range.end().unwrap_or((0, 0));

    // Pre-scan non-empty cells to determine the tight non-blank bounding box before allocating.
    // This avoids multi-gigabyte allocations when accidental formatting or whitespace cells
    // appear near Excel's bottom-right corner (`XFD1048576`), while preserving exact 0-based
    // leading row and column offsets from `A1` `(0, 0)`.
    let mut has_non_blank = false;
    let mut max_r: u32 = 0;
    let mut max_c: u32 = 0;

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

        has_non_blank = true;
        if abs_r > max_r {
            max_r = abs_r;
        }
        if abs_c > max_c {
            max_c = abs_c;
        }
    }

    if !has_non_blank {
        return Ok(DenseTable::empty());
    }

    let height = (max_r as usize)
        .checked_add(1)
        .ok_or_else(|| IoError::InvalidExcel("worksheet height overflow".to_string()))?;
    let width = (max_c as usize)
        .checked_add(1)
        .ok_or_else(|| IoError::InvalidExcel("worksheet width overflow".to_string()))?;
    let total_cells = height
        .checked_mul(width)
        .ok_or_else(|| IoError::InvalidExcel("worksheet cell count overflow".to_string()))?;

    if total_cells > MAX_MATERIALIZED_CELLS {
        return Err(IoError::InvalidExcel(format!(
            "worksheet dimensions {height}x{width} ({total_cells} cells) exceed maximum dense limit ({MAX_MATERIALIZED_CELLS})"
        )));
    }

    let mut cells = Vec::with_capacity(total_cells);
    for r in 0..=max_r {
        for c in 0..=max_c {
            let value = match range.get_value((r, c)) {
                Some(cell) => normalize_excel_cell(cell),
                None => String::new(),
            };
            cells.push(value);
        }
    }

    let mut table = DenseTable::from_flat(width, height, cells);
    table.trim_trailing_blank();
    Ok(table)
}

fn read_workbook_sheets<RS>(mut workbook: Sheets<RS>) -> Result<WorkbookData, IoError>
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

    let mut sheets = Vec::with_capacity(names.len());
    for name in names {
        let range = workbook.worksheet_range(&name)?;
        let table = range_to_dense_table(&range)?;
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
        is_excel_extension, normalize_excel_cell, read_excel_bytes, read_excel_file,
        read_excel_sheet_bytes,
    };
    use crate::error::IoError;

    fn build_sample_multisheet_xlsx() -> Vec<u8> {
        let mut workbook = Workbook::new();
        let date_fmt = Format::new().set_num_format("yyyy-mm-dd");
        let datetime_fmt = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
        let border_fmt = Format::new().set_border(FormatBorder::Thin);

        // Sheet 1: CJK text, leading blank rows (0..2) and leading blank col (0),
        // 0 vs empty distinction, floats, booleans, CRLF/CR strings, dates, and trailing blanks.
        let sheet1 = workbook.add_worksheet();
        sheet1.set_name("道具配置").expect("set sheet1 name");

        // Header starts at B3 -> (row = 2, col = 1)
        sheet1.write_string(2, 1, "编号").expect("write B3");
        sheet1.write_string(2, 2, "名称").expect("write C3");
        sheet1.write_string(2, 3, "数量").expect("write D3");
        sheet1.write_string(2, 4, "单价").expect("write E3");
        sheet1.write_string(2, 5, "启用").expect("write F3");
        sheet1.write_string(2, 6, "描述").expect("write G3");
        sheet1.write_string(2, 7, "更新时间").expect("write H3");

        // Data row 1 at row = 3: explicit 0, exact float 101.0, true, CRLF/CR text, pure date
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

        // Data row 2 at row = 4: D5 (col 3) intentionally left unwritten (empty cell != "0"),
        // E5 written as -0.0, F5 = false, H5 = datetime with non-midnight time.
        sheet1.write_number(4, 1, 102.0).expect("write id 102");
        sheet1.write_string(4, 2, "进阶宝箱").expect("write CJK 2");
        // (4, 3) intentionally omitted -> must read back as "" whereas (3, 3) is "0"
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

        // Accidental trailing styled blank cell & whitespace-only cell far down/right:
        // must be trimmed so dimensions stay 5 rows (0..=4) x 8 cols (0..=7).
        sheet1
            .write_blank(25, 14, &border_fmt)
            .expect("write trailing blank");
        sheet1
            .write_string(30, 12, "   \t  ")
            .expect("write trailing whitespace");

        // Sheet 2: completely empty worksheet
        let sheet2 = workbook.add_worksheet();
        sheet2.set_name("EmptySheet").expect("set sheet2 name");

        // Sheet 3: standard A1-origin table
        let sheet3 = workbook.add_worksheet();
        sheet3.set_name("Summary").expect("set sheet3 name");
        sheet3.write_string(0, 0, "metric").expect("write metric");
        sheet3.write_string(0, 1, "total").expect("write total");
        sheet3.write_string(1, 0, "items").expect("write items");
        sheet3.write_number(1, 1, 2.0).expect("write 2");

        workbook.save_to_buffer().expect("save xlsx to buffer")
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
        // Rows 0..=4 -> height 5; Cols 0..=7 -> width 8 (trailing blank at (25, 14) trimmed!)
        assert_eq!(cfg.height(), 5);
        assert_eq!(cfg.width(), 8);

        // Leading blank rows 0 and 1, and leading blank column 0 are preserved at exact offsets
        for r in 0..2 {
            for c in 0..8 {
                assert_eq!(cfg.cell(c, r), Some(""));
            }
        }
        for r in 0..5 {
            assert_eq!(cfg.cell(0, r), Some(""));
        }

        // Row 2 header at B3..H3
        assert_eq!(cfg.cell(1, 2), Some("编号"));
        assert_eq!(cfg.cell(2, 2), Some("名称"));
        assert_eq!(cfg.cell(3, 2), Some("数量"));
        assert_eq!(cfg.cell(4, 2), Some("单价"));
        assert_eq!(cfg.cell(5, 2), Some("启用"));
        assert_eq!(cfg.cell(6, 2), Some("描述"));
        assert_eq!(cfg.cell(7, 2), Some("更新时间"));

        // Row 3 data
        assert_eq!(cfg.cell(1, 3), Some("101"));
        assert_eq!(cfg.cell(2, 3), Some("新手礼包"));
        assert_eq!(cfg.cell(3, 3), Some("0"));
        assert_eq!(cfg.cell(4, 3), Some("39.95"));
        assert_eq!(cfg.cell(5, 3), Some("true"));
        assert_eq!(cfg.cell(6, 3), Some("首行文本\n次行文本\n末行文本"));
        assert_eq!(cfg.cell(7, 3), Some("2025-05-20"));

        // Row 4 data: empty cell vs "0" and -0.0 normalized to "0"
        assert_eq!(cfg.cell(1, 4), Some("102"));
        assert_eq!(cfg.cell(2, 4), Some("进阶宝箱"));
        assert_eq!(cfg.cell(3, 4), Some(""));
        assert_eq!(cfg.cell(4, 4), Some("0"));
        assert_eq!(cfg.cell(5, 4), Some("false"));
        assert_eq!(cfg.cell(6, 4), Some("普通说明"));
        assert_eq!(cfg.cell(7, 4), Some("2025-05-20 14:30:05"));

        // EmptySheet collapses cleanly to 0x0
        let empty_sheet = wb.sheet("EmptySheet").expect("find EmptySheet");
        assert_eq!(empty_sheet.width(), 0);
        assert_eq!(empty_sheet.height(), 0);
        assert!(empty_sheet.is_effectively_empty());

        // Summary sheet at A1 (0, 0)
        let summary = wb.sheet("Summary").expect("find Summary");
        assert_eq!(summary.width(), 2);
        assert_eq!(summary.height(), 2);
        assert_eq!(summary.cell(0, 0), Some("metric"));
        assert_eq!(summary.cell(1, 1), Some("2"));
    }

    #[test]
    fn test_corrupted_truncated_empty_and_garbage_bytes_return_err_without_panic() {
        // 1. Empty slice
        let empty_err = read_excel_bytes(&[]).expect_err("empty bytes must fail");
        assert!(matches!(empty_err, IoError::InvalidExcel(_)));

        // 2. Plain text / random garbage bytes
        assert!(read_excel_bytes(b"not an excel workbook at all").is_err());
        assert!(read_excel_bytes(&[0xFF, 0x00, 0xFE, 0xAB, 0x12, 0x34]).is_err());

        // 3. Corrupted ZIP local file header (.xlsx magic)
        assert!(read_excel_bytes(b"PK\x03\x04\x14\x00\x00\x00corrupted-zip-payload").is_err());

        // 4. Corrupted / truncated OLE2 Compound File Binary (.xls magic)
        let mut fake_xls = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        fake_xls.extend_from_slice(&[0x55; 96]);
        assert!(read_excel_bytes(&fake_xls).is_err());

        // 5. Truncated valid .xlsx buffers at multiple cut points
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

        // Duration `TimeDelta`: 1.5 days = 36 hours -> "36:00:00"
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
}
