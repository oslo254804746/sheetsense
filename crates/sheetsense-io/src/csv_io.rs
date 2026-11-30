use std::cmp::Reverse;
use std::path::Path;

use sheetsense_core::{DenseTable, TableView, DEFAULT_MAX_TABLE_BYTES, DEFAULT_MAX_TABLE_CELLS};

use crate::encoding::{decode_bytes_with_encoding, TextEncoding};
use crate::error::IoError;
use crate::excel_guard::dense_arena_bytes;

const CANDIDATE_DELIMITERS: [u8; 4] = *b",\t;|";
const MAX_SNIFF_LINES: usize = 10;
type DelimiterRank = (bool, bool, bool, usize, Reverse<usize>);

/// Options controlling CSV / TSV decoding, delimiter selection, safety bounds, and post-processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsvReadOptions {
    /// Explicit single-byte field delimiter (e.g. `Some(b',')` or `Some(b'\t')`).
    /// When `None`, [`sniff_delimiter`] inspects the input to select a delimiter.
    pub delimiter: Option<u8>,
    /// When `true`, trailing all-blank rows and columns are trimmed via
    /// [`DenseTable::trim_trailing_blank`].
    pub trim_trailing_blank: bool,
    /// Requested character encoding policy (default: [`TextEncoding::Auto`]).
    pub encoding: TextEncoding,
    /// When `true`, malformed byte sequences or truncated UTF-16 code units return
    /// [`IoError::EncodingError`] instead of `U+FFFD` replacement.
    pub strict_encoding: bool,
    /// Upper bound on rectangular cell count (`height * max_width`) enforced while streaming records.
    pub max_cells: usize,
    /// Upper bound on total `DenseTable` arena bytes
    /// (`utf8_bytes + (cells + 1) * size_of::<usize>() + cells * size_of::<u32>()`) enforced while streaming.
    pub max_bytes: usize,
}

impl Default for CsvReadOptions {
    fn default() -> Self {
        Self {
            delimiter: None,
            trim_trailing_blank: false,
            encoding: TextEncoding::Auto,
            strict_encoding: false,
            max_cells: DEFAULT_MAX_TABLE_CELLS,
            max_bytes: DEFAULT_MAX_TABLE_BYTES,
        }
    }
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
    first_count: usize,
    positive_lines: usize,
    tail_min: usize,
    tail_max: usize,
    min_count: usize,
    max_count: usize,
    total_count: usize,
    clean_quotes: bool,
    line_ranges: [(usize, usize); MAX_SNIFF_LINES],
}

/// Samples up to `MAX_SNIFF_LINES` non-empty logical CSV records using the exact same RFC 4180
/// quote transitions as `csv::ReaderBuilder::new()` (in particular, ASCII spaces before `"` in
/// `FieldStart` start an unquoted field rather than a quoted field).
fn sample_delimiter(bytes: &[u8], delim: u8) -> DelimiterSample {
    let mut counts = [0usize; MAX_SNIFF_LINES];
    let mut line_ranges = [(0usize, 0usize); MAX_SNIFF_LINES];
    let mut line_count = 0usize;
    let mut delim_count = 0usize;
    let mut has_content = false;
    let mut line_start = 0usize;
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
                    if !has_content {
                        line_start = idx;
                    }
                    delim_count += 1;
                    has_content = true;
                    idx += 1;
                } else if b == b'"' {
                    if !has_content {
                        line_start = idx;
                    }
                    has_content = true;
                    state = ScanState::InQuotes;
                    idx += 1;
                } else if b == b'\r' {
                    let line_end = idx;
                    if bytes.get(idx + 1) == Some(&b'\n') {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_ranges[line_count] = (line_start, line_end);
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b'\n' {
                    let line_end = idx;
                    idx += 1;
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_ranges[line_count] = (line_start, line_end);
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else {
                    if !has_content {
                        line_start = idx;
                    }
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
                    let line_end = idx;
                    if bytes.get(idx + 1) == Some(&b'\n') {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_ranges[line_count] = (line_start, line_end);
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b'\n' {
                    let line_end = idx;
                    idx += 1;
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_ranges[line_count] = (line_start, line_end);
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
                    let line_end = idx;
                    if bytes.get(idx + 1) == Some(&b'\n') {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_ranges[line_count] = (line_start, line_end);
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
                } else if b == b'\n' {
                    let line_end = idx;
                    idx += 1;
                    if has_content {
                        if let Some(slot) = counts.get_mut(line_count) {
                            *slot = delim_count;
                            line_ranges[line_count] = (line_start, line_end);
                            line_count += 1;
                        }
                        delim_count = 0;
                        has_content = false;
                    }
                    state = ScanState::FieldStart;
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
            line_ranges[line_count] = (line_start, idx);
            line_count += 1;
        }
    }

    let sampled = counts.get(..line_count).unwrap_or(&[]);
    if sampled.is_empty() {
        return DelimiterSample {
            line_count: 0,
            first_count: 0,
            positive_lines: 0,
            tail_min: 0,
            tail_max: 0,
            min_count: 0,
            max_count: 0,
            total_count: 0,
            clean_quotes,
            line_ranges,
        };
    }

    let first_count = sampled[0];
    let positive_lines = sampled.iter().filter(|&&c| c > 0).count();
    let (tail_min, tail_max) = if let Some(tail) = sampled.get(1..) {
        if tail.is_empty() {
            (0, 0)
        } else {
            (
                tail.iter().copied().min().unwrap_or(0),
                tail.iter().copied().max().unwrap_or(0),
            )
        }
    } else {
        (0, 0)
    };
    let min_count = sampled.iter().copied().min().unwrap_or(0);
    let max_count = sampled.iter().copied().max().unwrap_or(0);
    let total_count = sampled.iter().copied().sum();

    DelimiterSample {
        line_count,
        first_count,
        positive_lines,
        tail_min,
        tail_max,
        min_count,
        max_count,
        total_count,
        clean_quotes,
        line_ranges,
    }
}

fn field_is_numeric(field: &str, delim: u8) -> bool {
    let trimmed = field.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
        return true;
    }
    // European semicolon CSVs commonly use `,` as the decimal separator (e.g. `12,50`).
    if delim == b';' && trimmed.contains(',') && !trimmed.contains('.') {
        let normalized = trimmed.replace(',', ".");
        return normalized.parse::<f64>().is_ok_and(f64::is_finite);
    }
    false
}

/// Distinguishes a genuine single-cell title/comment banner preceding a `delim`-separated table
/// (e.g. `Quarterly Report\nid;name;price\n1;Sword;100\n` or `Report\nid;name;price\n1;Sword;100\n`)
/// from a single-column CSV whose column header is a plain identifier and whose data values happen
/// to contain embedded semicolons (e.g. `path\na;b;c\nd;e;f\n`, Case `127g`).
fn is_likely_single_banner_table(bytes: &[u8], sample: &DelimiterSample, delim: u8) -> bool {
    if sample.line_count < 3 {
        return false;
    }
    let (r0_start, r0_end) = sample.line_ranges[0];
    let first_line = bytes
        .get(r0_start..r0_end)
        .and_then(|s| std::str::from_utf8(s).ok())
        .map(str::trim)
        .unwrap_or("");
    let first_unquoted = first_line
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(first_line)
        .trim();

    // 1. Multi-word title, comment prefix, or banner punctuation on row 0.
    let first_is_banner = first_unquoted.chars().any(char::is_whitespace)
        || first_unquoted.starts_with('#')
        || first_unquoted.starts_with("//")
        || first_unquoted.starts_with("--")
        || first_unquoted.starts_with("==")
        || first_unquoted.starts_with('*')
        || first_unquoted
            .chars()
            .any(|c| matches!(c, ':' | '=' | '(' | ')' | '[' | ']' | '!' | '—' | '–'));
    if first_is_banner {
        return true;
    }

    // 2. Tail lines exhibit a clear non-numeric header row (row 1) followed by numeric data (row 2+).
    let delim_char = char::from(delim);
    let (r1_start, r1_end) = sample.line_ranges[1];
    let Some(row1) = bytes
        .get(r1_start..r1_end)
        .and_then(|s| std::str::from_utf8(s).ok())
    else {
        return false;
    };
    let row1_fields: Vec<&str> = row1.split(delim_char).collect();
    let row1_is_text_header = row1_fields.len() >= 2
        && row1_fields.iter().all(|f| {
            let t = f.trim().trim_matches('"').trim();
            !t.is_empty() && !field_is_numeric(t, delim)
        });
    if !row1_is_text_header {
        return false;
    }

    for &(rs, re) in sample.line_ranges.iter().take(sample.line_count).skip(2) {
        if let Some(row_str) = bytes.get(rs..re).and_then(|s| std::str::from_utf8(s).ok()) {
            if row_str
                .split(delim_char)
                .any(|f| field_is_numeric(f, delim))
            {
                return true;
            }
        }
    }

    false
}

/// Sniffs the field delimiter over up to the first 10 non-empty RFC 4180 logical lines.
///
/// Evaluates candidate delimiters `[b',', b'\t', b';', b'|']`:
/// - Prefers candidates with `> 0` unquoted occurrences per line and uniform column width.
/// - Supports jagged multi-column tables (`min_count > 0`) and partial-jagged tables where the
///   first record uses `delim` and at least half of sampled records contain `delim`, or where a
///   single-cell title/comment banner (or header-to-numeric-data transition) precedes `>= 2`
///   uniform `>= 3`-column records.
/// - Preserves single-column CSVs whose header lacks a delimiter and whose data values merely
///   contain embedded semicolons/pipes (`title\na;b\nc;d\n`, `path\na;b;c\nd;e;f\n` -> `b','`).
///   Use [`CsvReadOptions::delimiter`] or CLI `-d` / `--delimiter` when an explicit delimiter is
///   required on ambiguous jagged inputs.
pub fn sniff_delimiter(text: &str) -> u8 {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return b',';
    }

    let mut best: Option<(DelimiterRank, u8)> = None;

    for (priority, &delim) in CANDIDATE_DELIMITERS.iter().enumerate() {
        let sample = sample_delimiter(bytes, delim);
        if sample.line_count == 0 || sample.total_count == 0 {
            continue;
        }

        let has_all_lines = sample.min_count > 0;
        let has_strong_partial = !has_all_lines
            && ((sample.first_count > 0
                && sample.positive_lines.saturating_mul(2) >= sample.line_count)
                || (sample.line_count >= 3
                    && sample.tail_min >= 2
                    && sample.tail_min == sample.tail_max
                    && is_likely_single_banner_table(bytes, &sample, delim)));

        if !has_all_lines && !has_strong_partial {
            continue;
        }

        let is_consistent = has_all_lines && sample.min_count == sample.max_count;
        let magnitude = if is_consistent {
            sample.min_count
        } else {
            sample.total_count
        };
        let rank: DelimiterRank = (
            is_consistent,
            has_all_lines,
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
/// - Enforces `options.max_cells` and `options.max_bytes` incrementally per record **before**
///   rectangular padding so adversarial jagged inputs cannot trigger quadratic OOM allocations.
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
    let mut height = 0usize;
    let mut max_width = 0usize;
    let mut total_utf8_bytes = 0usize;
    let mut record = csv::StringRecord::new();

    while reader.read_record(&mut record)? {
        height = height
            .checked_add(1)
            .ok_or_else(|| IoError::ResourceLimitExceeded {
                context: "CSV".to_string(),
                detail: "row count overflowed usize".to_string(),
            })?;
        if record.len() > max_width {
            max_width = record.len();
        }

        let rect_cells =
            height
                .checked_mul(max_width)
                .ok_or_else(|| IoError::ResourceLimitExceeded {
                    context: "CSV".to_string(),
                    detail: format!("rectangular dimensions {height}x{max_width} overflowed usize"),
                })?;
        if rect_cells > options.max_cells {
            return Err(IoError::ResourceLimitExceeded {
                context: "CSV".to_string(),
                detail: format!(
                    "rectangular dimensions {height}x{max_width} ({rect_cells} cells) exceed max_cells limit ({})",
                    options.max_cells
                ),
            });
        }

        let mut row: Vec<String> = Vec::with_capacity(record.len());
        for field in &record {
            let norm = normalize_cell_newlines(field);
            total_utf8_bytes = total_utf8_bytes.checked_add(norm.len()).ok_or_else(|| {
                IoError::ResourceLimitExceeded {
                    context: "CSV".to_string(),
                    detail: "cell UTF-8 byte count overflowed usize".to_string(),
                }
            })?;
            row.push(norm);
        }

        let est_arena_bytes = dense_arena_bytes(rect_cells, total_utf8_bytes).ok_or_else(|| {
            IoError::ResourceLimitExceeded {
                context: "CSV".to_string(),
                detail: "arena byte estimate overflowed usize".to_string(),
            }
        })?;
        if est_arena_bytes > options.max_bytes {
            return Err(IoError::ResourceLimitExceeded {
                context: "CSV".to_string(),
                detail: format!(
                    "estimated arena footprint ({est_arena_bytes} bytes) exceeds max_bytes limit ({} bytes)",
                    options.max_bytes
                ),
            });
        }

        rows.push(row);
    }

    let mut table = DenseTable::try_new_with_limits(rows, options.max_cells, options.max_bytes)?;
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
    let decoded = decode_bytes_with_encoding(bytes, options.encoding, options.strict_encoding)?;
    read_csv_str(&decoded.text, options)
}

/// Decodes raw bytes and parses CSV/TSV with automatic delimiter sniffing.
pub fn read_csv_bytes(bytes: &[u8]) -> Result<DenseTable, IoError> {
    read_csv_bytes_with_options(bytes, &CsvReadOptions::default())
}

/// Decodes raw bytes and parses tab-separated values (`\t` delimiter).
pub fn read_tsv_bytes(bytes: &[u8]) -> Result<DenseTable, IoError> {
    let options = CsvReadOptions {
        delimiter: Some(b'\t'),
        ..CsvReadOptions::default()
    };
    read_csv_bytes_with_options(bytes, &options)
}

/// Reads a CSV or TSV file from disk with caller-supplied [`CsvReadOptions`].
///
/// When `options.delimiter` is `None` and the file extension is `.tsv` (case-insensitively),
/// `b'\t'` is selected automatically; explicit `options.delimiter` always takes precedence.
pub fn read_csv_file_with_options(
    path: impl AsRef<Path>,
    options: &CsvReadOptions,
) -> Result<DenseTable, IoError> {
    let path = path.as_ref();
    let bytes = std::fs::read(path)?;
    let is_tsv = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tsv"));
    let mut effective = *options;
    if effective.delimiter.is_none() && is_tsv {
        effective.delimiter = Some(b'\t');
    }
    read_csv_bytes_with_options(&bytes, &effective)
}

/// Reads a CSV or TSV file from disk with automatic encoding detection.
///
/// Files whose extension matches `tsv` (case-insensitively) force `delimiter = Some(b'\t')`;
/// all other extensions auto-sniff the delimiter.
pub fn read_csv_file(path: impl AsRef<Path>) -> Result<DenseTable, IoError> {
    read_csv_file_with_options(path, &CsvReadOptions::default())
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
        let csv_text = "meta_key,meta_val\n1,Iron Sword,Weapon,100,Sharp\n2,Potion,Consumable\n";
        let table = read_csv_str(csv_text, &CsvReadOptions::default())
            .expect("jagged CSV should parse cleanly");

        assert_eq!(table.height(), 3);
        assert_eq!(table.width(), 5);
        assert_eq!(table.cell(0, 0), Some("meta_key"));
        assert_eq!(table.cell(1, 0), Some("meta_val"));
        assert_eq!(table.cell(2, 0), Some(""));
        assert_eq!(table.cell(4, 1), Some("Sharp"));
        assert_eq!(table.cell(2, 2), Some("Consumable"));
    }

    #[test]
    fn test_p0_03_jagged_csv_quadratic_expansion_stopped_before_padding() {
        // 20 single-column rows followed by 1 20-column row => 21 * 20 = 420 rectangular cells.
        // With `max_cells = 100`, `read_csv_str` must fail during streaming before materializing `DenseTable`.
        let mut jagged = String::new();
        for _ in 0..20 {
            jagged.push_str("a\n");
        }
        jagged.push_str(&vec!["x"; 20].join(","));
        jagged.push('\n');

        let opts = CsvReadOptions {
            max_cells: 100,
            ..CsvReadOptions::default()
        };
        let err =
            read_csv_str(&jagged, &opts).expect_err("jagged expansion over max_cells must fail");
        assert!(matches!(err, IoError::ResourceLimitExceeded { .. }));
    }

    #[test]
    fn test_p1_10_rfc4180_space_before_quote_and_case37_single_col_semicolon() {
        // Space before `"` is an unquoted field in RFC 4180 (`csv::Reader`), yielding 4x2 with `,` or `;`.
        let space_quote_semi = "\"h\"; \"a\nb\"\n\"r\"; \"c\nd\"\n";
        assert_eq!(sniff_delimiter(space_quote_semi), b';');
        let t_semi = read_csv_str(space_quote_semi, &CsvReadOptions::default())
            .expect("parse space-before-quote semicolon input");
        assert_eq!((t_semi.height(), t_semi.width()), (4, 2));

        let space_quote_comma = "\"h\", \"a\nb\"\n\"r\", \"c\nd\"\n";
        assert_eq!(sniff_delimiter(space_quote_comma), b',');
        let t_comma = read_csv_str(space_quote_comma, &CsvReadOptions::default())
            .expect("parse space-before-quote comma input");
        assert_eq!((t_comma.height(), t_comma.width()), (4, 2));

        // Case 37: single-column CSV whose header has no `;` and whose values contain `;` stays 1 column.
        let case37 = "title\na;b\nc;d\n";
        assert_eq!(sniff_delimiter(case37), b',');
        let t37 = read_csv_str(case37, &CsvReadOptions::default()).expect("parse case37");
        assert_eq!((t37.height(), t37.width()), (3, 1));

        // Explicit delimiter override splits `header\nx;y\n` into 2x2 cleanly.
        let case44 = "header\nx;y\n";
        let t44 = read_csv_str(
            case44,
            &CsvReadOptions {
                delimiter: Some(b';'),
                ..CsvReadOptions::default()
            },
        )
        .expect("parse case44 with explicit ;");
        assert_eq!((t44.height(), t44.width()), (2, 2));
        assert_eq!(t44.cell(1, 1), Some("y"));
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

        let quoted_tsv = "\"Sword, Iron\"\t100\n\"Shield, Steel\"\t150\n";
        assert_eq!(sniff_delimiter(quoted_tsv), b'\t');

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
                ..CsvReadOptions::default()
            },
        )
        .expect("padded CSV should parse");
        assert_eq!(trimmed.height(), 2);
        assert_eq!(trimmed.width(), 2);
        assert_eq!(trimmed.cell(1, 1), Some("Sword"));
    }

    #[test]
    fn test_read_tsv_bytes_and_read_csv_file_extension_dispatch() {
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

    #[test]
    fn test_n16b_single_col_semicolon_paths_vs_genuine_single_banner_tables() {
        // Case 127g: single-column header `path` with semicolon-bearing paths stays single-column (`,`).
        let case_127g = "path\na;b;c\nd;e;f\n";
        assert_eq!(sniff_delimiter(case_127g), b',');
        let t127g = read_csv_str(case_127g, &CsvReadOptions::default()).expect("parse 127g");
        assert_eq!((t127g.height(), t127g.width()), (3, 1));
        assert_eq!(t127g.cell(0, 1), Some("a;b;c"));

        // Single-column numeric-semicolon values also stay single-column.
        let numeric_semi = "codes\n1;2;3\n4;5;6\n";
        assert_eq!(sniff_delimiter(numeric_semi), b',');

        // Genuine single-banner semicolon tables are still detected as `;`.
        let banner_multiword = "Quarterly Report\nid;name;price\n1;Sword;100\n2;Shield;150\n";
        assert_eq!(sniff_delimiter(banner_multiword), b';');

        let banner_comment = "# Exported 2025\na;b;c\nd;e;f\n";
        assert_eq!(sniff_delimiter(banner_comment), b';');

        let banner_colon = "Summary:\na;b;c\nd;e;f\n";
        assert_eq!(sniff_delimiter(banner_colon), b';');

        let banner_single_word_with_numeric_data = "Report\nid;name;price\n1;Sword;100\n";
        assert_eq!(sniff_delimiter(banner_single_word_with_numeric_data), b';');

        // Regression guards: Case 53 (leading blank lines), Case 127h (half-rule), Case 45 (ambiguous).
        assert_eq!(sniff_delimiter("\n\nid;name\n1;old\n"), b';');
        assert_eq!(sniff_delimiter("k;v\nonly\nx;y\n"), b';');
        assert_eq!(sniff_delimiter("id;remark,alias;v\n1;aa,bb;2\n"), b';');

        // Exact DenseArena byte budget alignment (`20 + 300 = 320` for a 1x1 300-byte UTF-8 cell).
        let cell_300b = "中".repeat(100);
        let err_319 = read_csv_str(
            &cell_300b,
            &CsvReadOptions {
                delimiter: Some(b','),
                max_bytes: 319,
                ..CsvReadOptions::default()
            },
        )
        .expect_err("319 bytes must reject 320-byte DenseArena");
        assert!(matches!(err_319, IoError::ResourceLimitExceeded { .. }));
        let ok_320 = read_csv_str(
            &cell_300b,
            &CsvReadOptions {
                delimiter: Some(b','),
                max_bytes: 320,
                ..CsvReadOptions::default()
            },
        )
        .expect("320 bytes must fit exact 320-byte DenseArena");
        assert_eq!(ok_320.cell(0, 0), Some(cell_300b.as_str()));
    }
}
