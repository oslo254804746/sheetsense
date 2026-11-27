use std::cmp::Reverse;
use std::path::Path;

use sheetsense_core::{DenseTable, TableView};

use crate::encoding::decode_bytes;
use crate::error::IoError;

const CANDIDATE_DELIMITERS: [u8; 4] = *b",\t;|";
const MAX_SNIFF_LINES: usize = 10;
type DelimiterRank = (bool, bool, usize, Reverse<usize>);

/// Options controlling CSV / TSV parsing and post-processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CsvReadOptions {
    /// Explicit single-byte field delimiter (e.g. `Some(b',')` or `Some(b'\t')`).
    /// When `None`, [`sniff_delimiter`] inspects the input to select a delimiter.
    pub delimiter: Option<u8>,
    /// When `true`, trailing all-blank rows and columns are trimmed via
    /// [`DenseTable::trim_trailing_blank`].
    pub trim_trailing_blank: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    FieldStart,
    Unquoted,
    InQuotes,
    AfterQuotes,
}

#[derive(Debug, Clone, Copy)]
struct DelimiterSample {
    line_count: usize,
    min_count: usize,
    max_count: usize,
    total_count: usize,
    clean_quotes: bool,
}

fn sample_delimiter(bytes: &[u8], delim: u8) -> DelimiterSample {
    let mut counts = [0usize; MAX_SNIFF_LINES];
    let mut line_count = 0usize;
    let mut delim_count = 0usize;
    let mut has_content = false;
    let mut clean_quotes = true;
    let mut state = ScanState::FieldStart;
    let mut idx = 0usize;

    while line_count < MAX_SNIFF_LINES {
        let Some(b) = bytes.get(idx).copied() else {
            break;
        };

        match state {
            ScanState::FieldStart => {
                if b == delim {
                    delim_count += 1;
                    has_content = true;
                    idx += 1;
                } else if b == b'"' {
                    has_content = true;
                    state = ScanState::InQuotes;
                    idx += 1;
                } else if b == b'\r' {
                    if bytes.get(idx + 1) == Some(&b'\n') {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b'\n' {
                    idx += 1;
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b' ' {
                    idx += 1;
                } else {
                    has_content = true;
                    state = ScanState::Unquoted;
                    idx += 1;
                }
            }
            ScanState::Unquoted => {
                if b == delim {
                    delim_count += 1;
                    has_content = true;
                    state = ScanState::FieldStart;
                    idx += 1;
                } else if b == b'\r' {
                    if bytes.get(idx + 1) == Some(&b'\n') {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b'\n' {
                    idx += 1;
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else {
                    has_content = true;
                    idx += 1;
                }
            }
            ScanState::InQuotes => {
                if b == b'"' {
                    if bytes.get(idx + 1) == Some(&b'"') {
                        idx += 2;
                    } else {
                        state = ScanState::AfterQuotes;
                        idx += 1;
                    }
                } else {
                    idx += 1;
                }
            }
            ScanState::AfterQuotes => {
                if b == delim {
                    delim_count += 1;
                    state = ScanState::FieldStart;
                    idx += 1;
                } else if b == b'\r' {
                    if bytes.get(idx + 1) == Some(&b'\n') {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b'\n' {
                    idx += 1;
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b' ' {
                    idx += 1;
                } else {
                    clean_quotes = false;
                    state = ScanState::Unquoted;
                    idx += 1;
                }
            }
        }
    }

    if line_count < MAX_SNIFF_LINES && has_content {
        if state == ScanState::InQuotes {
            clean_quotes = false;
        }
        if let Some(slot) = counts.get_mut(line_count) {
            *slot = delim_count;
            line_count += 1;
        }
    }

    let sampled = counts.get(..line_count).unwrap_or(&[]);
    if sampled.is_empty() {
        return DelimiterSample {
            line_count: 0,
            min_count: 0,
            max_count: 0,
            total_count: 0,
            clean_quotes,
        };
    }

    let min_count = sampled.iter().copied().min().unwrap_or(0);
    let max_count = sampled.iter().copied().max().unwrap_or(0);
    let total_count = sampled.iter().copied().sum();

    DelimiterSample {
        line_count,
        min_count,
        max_count,
        total_count,
        clean_quotes,
    }
}

/// Sniffs the field delimiter over up to the first 10 non-empty quote-aware logical lines.
///
/// Evaluates candidate delimiters `[b',', b'\t', b';', b'|']`:
/// - Prefers candidates with `> 0` unquoted occurrences per line and a consistent column count
///   across all sampled lines.
/// - Supports jagged multi-column tables (`min_count > 0`) when no candidate has uniform width.
/// - Breaks ties in priority order `[b',', b'\t', b';', b'|']` and defaults to `b','` (never
///   splitting unquoted English strings on spaces).
pub fn sniff_delimiter(text: &str) -> u8 {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return b',';
    }

    let mut best: Option<(DelimiterRank, u8)> = None;

    for (priority, &delim) in CANDIDATE_DELIMITERS.iter().enumerate() {
        let sample = sample_delimiter(bytes, delim);
        if sample.line_count == 0 || sample.min_count == 0 {
            continue;
        }
        let is_consistent = sample.min_count == sample.max_count;
        let magnitude = if is_consistent {
            sample.min_count
        } else {
            sample.total_count
        };
        let rank = (
            is_consistent,
            sample.clean_quotes,
            magnitude,
            Reverse(priority),
        );
        match best {
            Some((best_rank, _)) if rank <= best_rank => {}
            _ => best = Some((rank, delim)),
        }
    }

    best.map_or(b',', |(_, delim)| delim)
}

/// Normalizes embedded `\r\n` and lone `\r` sequences inside a cell to `\n`.
fn normalize_cell_newlines(raw: &str) -> String {
    if !raw.as_bytes().contains(&b'\r') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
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

/// Parses decoded CSV / TSV text into a rectangular [`DenseTable`].
///
/// - Uses `options.delimiter` when specified, otherwise auto-detects via [`sniff_delimiter`].
/// - Enables `flexible(true)` and `has_headers(false)` so jagged rows are never truncated or
///   rejected; shorter rows are padded with `""` up to the widest row across the entire file.
/// - Normalizes cell line endings (`\r\n` and lone `\r` -> `\n`).
pub fn read_csv_str(text: &str, options: &CsvReadOptions) -> Result<DenseTable, IoError> {
    if text.is_empty() {
        return Ok(DenseTable::empty());
    }

    let delim = options.delimiter.unwrap_or_else(|| sniff_delimiter(text));
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delim)
        .from_reader(text.as_bytes());

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut record = csv::StringRecord::new();
    while reader.read_record(&mut record)? {
        let row: Vec<String> = record.iter().map(normalize_cell_newlines).collect();
        rows.push(row);
    }

    let mut table = DenseTable::new(rows);
    if options.trim_trailing_blank {
        table.trim_trailing_blank();
    }
    Ok(table)
}

/// Decodes raw bytes (UTF-8 / BOM / UTF-16 LE/BE / GB18030) and parses CSV/TSV with `options`.
pub fn read_csv_bytes_with_options(
    bytes: &[u8],
    options: &CsvReadOptions,
) -> Result<DenseTable, IoError> {
    let (text, _encoding) = decode_bytes(bytes);
    read_csv_str(&text, options)
}

/// Decodes raw bytes and parses CSV/TSV with automatic delimiter sniffing.
pub fn read_csv_bytes(bytes: &[u8]) -> Result<DenseTable, IoError> {
    read_csv_bytes_with_options(bytes, &CsvReadOptions::default())
}

/// Decodes raw bytes and parses tab-separated values (`\t` delimiter).
pub fn read_tsv_bytes(bytes: &[u8]) -> Result<DenseTable, IoError> {
    let options = CsvReadOptions {
        delimiter: Some(b'\t'),
        trim_trailing_blank: false,
    };
    read_csv_bytes_with_options(bytes, &options)
}

/// Reads a CSV or TSV file from disk with automatic encoding detection.
///
/// Files whose extension matches `tsv` (case-insensitively) force `delimiter = Some(b'\t')`;
/// all other extensions auto-sniff the delimiter.
pub fn read_csv_file(path: impl AsRef<Path>) -> Result<DenseTable, IoError> {
    let path = path.as_ref();
    let bytes = std::fs::read(path)?;
    let is_tsv = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsv"));
    let options = CsvReadOptions {
        delimiter: if is_tsv { Some(b'\t') } else { None },
        trim_trailing_blank: false,
    };
    read_csv_bytes_with_options(&bytes, &options)
}

/// Serializes any [`TableView`] into an RFC 4180 CSV/TSV string using `delimiter`.
pub fn write_csv_string(table: &dyn TableView, delimiter: u8) -> Result<String, IoError> {
    let height = table.height();
    let width = table.width();
    if height == 0 || width == 0 {
        return Ok(String::new());
    }

    let mut writer = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .from_writer(Vec::new());

    for row in 0..height {
        let fields = (0..width).map(|col| table.cell(col, row).unwrap_or(""));
        writer.write_record(fields)?;
    }

    let bytes = writer
        .into_inner()
        .map_err(|err| IoError::Io(err.into_error()))?;
    let output = String::from_utf8(bytes)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_gbk_chinese_csv() {
        let gbk_bytes = encoding_rs::GB18030
            .encode("编号,名称,备注\n1,铁剑,锋利\n2,精钢盾,坚固\n")
            .0;

        let table = read_csv_bytes(&gbk_bytes).expect("GBK CSV should parse cleanly");
        assert_eq!(table.height(), 3);
        assert_eq!(table.width(), 3);
        assert_eq!(table.cell(0, 0), Some("编号"));
        assert_eq!(table.cell(1, 0), Some("名称"));
        assert_eq!(table.cell(2, 0), Some("备注"));
        assert_eq!(table.cell(1, 1), Some("铁剑"));
        assert_eq!(table.cell(2, 1), Some("锋利"));
        assert_eq!(table.cell(1, 2), Some("精钢盾"));
        assert_eq!(table.cell(2, 2), Some("坚固"));
    }

    #[test]
    fn test_jagged_csv_preserves_widest_row_without_dropping_columns() {
        // Row 0 has 2 cols, row 1 has 5 cols, row 2 has 3 cols.
        let csv_text = "meta_key,meta_val\n1,Iron Sword,Weapon,100,Sharp\n2,Potion,Consumable\n";
        let table = read_csv_str(csv_text, &CsvReadOptions::default())
            .expect("jagged CSV should parse cleanly");

        assert_eq!(table.height(), 3);
        assert_eq!(table.width(), 5);

        // Row 0 padded with empty strings on columns 2..5
        assert_eq!(table.cell(0, 0), Some("meta_key"));
        assert_eq!(table.cell(1, 0), Some("meta_val"));
        assert_eq!(table.cell(2, 0), Some(""));
        assert_eq!(table.cell(3, 0), Some(""));
        assert_eq!(table.cell(4, 0), Some(""));

        // Row 1 retains all 5 columns
        assert_eq!(table.cell(0, 1), Some("1"));
        assert_eq!(table.cell(1, 1), Some("Iron Sword"));
        assert_eq!(table.cell(2, 1), Some("Weapon"));
        assert_eq!(table.cell(3, 1), Some("100"));
        assert_eq!(table.cell(4, 1), Some("Sharp"));

        // Row 2 padded on columns 3..5
        assert_eq!(table.cell(2, 2), Some("Consumable"));
        assert_eq!(table.cell(3, 2), Some(""));
        assert_eq!(table.cell(4, 2), Some(""));
    }

    #[test]
    fn test_tsv_semicolon_pipe_and_space_safety_sniffing() {
        let tsv = "id\tname\tprice\n1\tIron Sword\t100\n2\tSteel Shield\t150\n";
        assert_eq!(sniff_delimiter(tsv), b'\t');
        let tsv_table = read_csv_bytes(tsv.as_bytes()).expect("TSV auto-sniff");
        assert_eq!(tsv_table.width(), 3);
        assert_eq!(tsv_table.cell(1, 1), Some("Iron Sword"));

        let ssv = "id;name;price\n1;Iron Sword;12,50\n2;Steel Shield;8,00\n";
        assert_eq!(sniff_delimiter(ssv), b';');

        let psv = "id|name|rarity\n1|Excalibur|SSR\n2|Longbow|SR\n";
        assert_eq!(sniff_delimiter(psv), b'|');

        // Quoted commas inside a TSV must still sniff as `\t`
        let quoted_tsv = "\"Sword, Iron\"\t100\n\"Shield, Steel\"\t150\n";
        assert_eq!(sniff_delimiter(quoted_tsv), b'\t');

        // Single-column strings with spaces must never split on space
        let single_col = "Name\nIron Sword\nSteel Shield\n";
        assert_eq!(sniff_delimiter(single_col), b',');
        let single_table = read_csv_str(single_col, &CsvReadOptions::default())
            .expect("single-col CSV should parse");
        assert_eq!(single_table.width(), 1);
        assert_eq!(single_table.height(), 3);
        assert_eq!(single_table.cell(0, 1), Some("Iron Sword"));
    }

    #[test]
    fn test_quoted_multiline_comma_cells_and_newline_normalization() {
        let raw = "id,name,desc\r\n1,\"Sword, \"\"Great\"\"\",\"Line 1\r\nLine 2\rLine 3\"\r\n2,Bow,Simple\r\n";
        assert_eq!(sniff_delimiter(raw), b',');

        let table = read_csv_str(raw, &CsvReadOptions::default())
            .expect("quoted multiline CSV should parse");
        assert_eq!(table.height(), 3);
        assert_eq!(table.width(), 3);
        assert_eq!(table.cell(1, 1), Some("Sword, \"Great\""));
        assert_eq!(table.cell(2, 1), Some("Line 1\nLine 2\nLine 3"));
        assert_eq!(table.cell(1, 2), Some("Bow"));
    }

    #[test]
    fn test_empty_csv_and_trim_trailing_blank() {
        let empty = read_csv_bytes(b"").expect("empty bytes should parse");
        assert_eq!(empty.width(), 0);
        assert_eq!(empty.height(), 0);
        assert!(empty.is_effectively_empty());

        let bom_only = read_csv_bytes(&[0xEF, 0xBB, 0xBF]).expect("BOM-only bytes should parse");
        assert_eq!(bom_only.width(), 0);
        assert_eq!(bom_only.height(), 0);

        let padded = "id,name,,\n1,Sword,,\n,,,\n";
        let trimmed = read_csv_str(
            padded,
            &CsvReadOptions {
                delimiter: None,
                trim_trailing_blank: true,
            },
        )
        .expect("padded CSV should parse");
        assert_eq!(trimmed.height(), 2);
        assert_eq!(trimmed.width(), 2);
        assert_eq!(trimmed.cell(1, 1), Some("Sword"));
    }

    #[test]
    fn test_read_tsv_bytes_and_read_csv_file_extension_dispatch() {
        // Every row has both a tab and a comma; `.TSV` extension must force `\t`.
        let content = "id\tnote,extra\n1\tfast,sharp\n";
        let direct_tsv = read_tsv_bytes(content.as_bytes()).expect("read_tsv_bytes");
        assert_eq!(direct_tsv.width(), 2);
        assert_eq!(direct_tsv.cell(1, 1), Some("fast,sharp"));

        let pid = std::process::id();
        let tsv_path = std::env::temp_dir().join(format!("sheetsense_test_{pid}.TSV"));
        std::fs::write(&tsv_path, content.as_bytes()).expect("write temp TSV");
        let file_res = read_csv_file(&tsv_path);
        let _ = std::fs::remove_file(&tsv_path);

        let file_table = file_res.expect("read_csv_file on .TSV");
        assert_eq!(file_table, direct_tsv);
    }

    #[test]
    fn test_write_csv_string_round_trip() {
        let original = DenseTable::new(vec![
            vec!["id".into(), "name".into(), "notes".into()],
            vec![
                "1".into(),
                "Sword, \"Iron\"".into(),
                "Multi\nLine\nNote".into(),
            ],
            vec!["2".into(), "Shield".into(), String::new()],
        ]);

        let serialized = write_csv_string(&original, b',').expect("serialize CSV");
        let round_tripped =
            read_csv_str(&serialized, &CsvReadOptions::default()).expect("round-trip CSV");
        assert_eq!(round_tripped, original);

        let serialized_tsv = write_csv_string(&original, b'\t').expect("serialize TSV");
        let round_tripped_tsv = read_tsv_bytes(serialized_tsv.as_bytes()).expect("round-trip TSV");
        assert_eq!(round_tripped_tsv, original);

        let empty_out = write_csv_string(&DenseTable::empty(), b',').expect("serialize empty");
        assert_eq!(empty_out, "");
    }
}
