#![cfg_attr(test, allow(clippy::unwrap_used))]
//! `sheetsense`: High-level pure-Rust SDK for intelligent CSV, TSV, and multi-sheet Excel
//! structural diffing, side-by-side grid projection, and human-friendly visualization.
//!
//! # Quick Start
//! ```rust
//! use sheetsense::{HeaderMode, MoveDisplayStrategy, SheetSense};
//!
//! let old_csv = b"id,name,atk\n1,Iron Sword,50\n2,Wooden Shield,20\n";
//! let new_csv = b"id,name,atk\n2,Wooden Shield,25\n1,Iron Sword,50\n";
//!
//! let report = SheetSense::builder()
//!     .header_mode(HeaderMode::Auto {
//!         meta_prefix: Some("##".into()),
//!     })
//!     .move_strategy(MoveDisplayStrategy::FollowTarget)
//!     .diff_csv_bytes(old_csv, new_csv)?;
//!
//! assert!(report.has_changes());
//! assert_eq!(report.summary().modified_rows, 1);
//! assert_eq!(report.summary().moved_rows, 1);
//! let _csv_patch = report.render_highlighter_csv()?;
//! # Ok::<(), sheetsense::SheetSenseError>(())
//! ```

use std::path::Path;
use std::sync::OnceLock;

pub mod workbook;

pub use sheetsense_core::{
    align_tables, compare_tables, validate_options_for_tables, AlignmentResult, CellDiff,
    ColumnDiff, ColumnStatus, CompareOptions, CompareOutput, ConfigError, DenseTable, DiffOp,
    DiffSummary, HeaderMode, MoveDisplayStrategy, MoveRecord, RowDiff, RowKind, SideBySideGrid,
    StructuredDiff, TableAllocationError, TableView, Unit, DEFAULT_MAX_TABLE_BYTES,
    DEFAULT_MAX_TABLE_CELLS,
};
pub use sheetsense_io::{
    decode_bytes, decode_bytes_checked, decode_bytes_with_encoding, is_excel_extension,
    read_csv_bytes, read_csv_bytes_with_options, read_csv_file, read_csv_file_with_options,
    read_csv_str, read_excel_bytes, read_excel_bytes_with_options, read_excel_file,
    read_excel_file_with_options, read_excel_sheet_bytes, read_excel_sheet_bytes_with_options,
    read_excel_sheet_file, read_excel_sheet_file_with_options, read_tsv_bytes, sniff_delimiter,
    write_csv_string, CsvReadOptions, DecodeOutcome, DetectedEncoding, ExcelReadOptions, IoError,
    TextEncoding, WorkbookData, WorkbookSheet, DEFAULT_MAX_WORKBOOK_CELLS,
};
pub use sheetsense_render::{
    build_highlighter, escape_html, escape_markdown_cell, pad_or_truncate_visual, render_ansi,
    render_ansi_with_options, render_highlighter_csv, render_highlighter_tsv, render_html_fragment,
    render_html_fragment_with_options, render_html_page, render_html_page_with_options,
    render_json, render_json_pretty, render_markdown, render_markdown_with_options,
    sanitize_inline_text, strip_ansi_codes, AnsiOptions, HighlighterOptions, HighlighterOutput,
    HighlighterRowTag, HtmlOptions, MarkdownOptions, RenderError,
};
pub use workbook::{SheetDiffReport, SheetStatus, WorkbookDiffReport, WorkbookDiffSummary};

/// Unified error type returned by `SheetSense` configuration validation, parsing, filtering, and rendering APIs.
#[derive(Debug, thiserror::Error)]
pub enum SheetSenseError {
    /// Invalid comparison configuration (such as missing, ambiguous, or ignored primary keys).
    #[error("Invalid comparison configuration: {0}")]
    InvalidConfig(#[from] ConfigError),

    /// I/O, encoding, resource-limit, CSV/TSV, or Excel workbook error.
    #[error(transparent)]
    Io(#[from] IoError),

    /// Diff serialization or rendering error.
    #[error(transparent)]
    Render(#[from] RenderError),
}

pub(crate) fn validate_sdk_options(options: &CompareOptions) -> Result<(), SheetSenseError> {
    if let Some(eps) = options.ignore_epsilon {
        if !eps.is_finite() || eps < 0.0 {
            return Err(SheetSenseError::InvalidConfig(ConfigError::InvalidEpsilon(
                format!("{eps}"),
            )));
        }
    }
    for pk in &options.primary_keys {
        if pk.trim().is_empty() {
            return Err(SheetSenseError::InvalidConfig(
                ConfigError::PrimaryKeyNotFound { key: pk.clone() },
            ));
        }
    }
    Ok(())
}

fn materialize_dense_cow(view: &dyn TableView) -> DenseTable {
    if let Some(shared) = view.as_dense_cow() {
        return shared;
    }
    let width = view.width();
    let height = view.height();
    let Some(total) = width.checked_mul(height) else {
        return DenseTable::empty();
    };
    if total == 0 {
        return DenseTable::empty();
    }
    let mut flat = Vec::with_capacity(total);
    for r in 0..height {
        for c in 0..width {
            flat.push(view.cell(c, r).unwrap_or("").to_string());
        }
    }
    DenseTable::from_flat(width, height, flat)
}

#[derive(Default)]
struct RowSummaryAccum {
    header_rows: usize,
    unchanged_rows: usize,
    inserted_rows: usize,
    deleted_rows: usize,
    modified_rows: usize,
    moved_rows: usize,
    modified_cells: usize,
    has_header_changes: bool,
}

impl RowSummaryAccum {
    #[cfg(feature = "rayon")]
    fn merge(&mut self, other: Self) {
        self.header_rows += other.header_rows;
        self.unchanged_rows += other.unchanged_rows;
        self.inserted_rows += other.inserted_rows;
        self.deleted_rows += other.deleted_rows;
        self.modified_rows += other.modified_rows;
        self.moved_rows += other.moved_rows;
        self.modified_cells += other.modified_cells;
        self.has_header_changes |= other.has_header_changes;
    }
}

fn compute_summary_fast(
    left: &DenseTable,
    right: &DenseTable,
    alignment: &AlignmentResult,
    options: &CompareOptions,
) -> DiffSummary {
    // Under ordered `SplitDeleteInsert`, moved rows/columns decompose into deletions + insertions
    // in `StructuredDiff`; delegate to `compute_diff_summary` so `report.summary()` and
    // `report.structured_diff().summary` always match 100% (`P3-01`).
    if options.ordered && options.move_strategy == MoveDisplayStrategy::SplitDeleteInsert {
        return sheetsense_core::compute_diff_summary(left, right, alignment, options);
    }

    let mut summary = DiffSummary::default();
    let mut paired_cols: Vec<(usize, usize, bool)> =
        Vec::with_capacity(alignment.col_units_follow.len());

    for (c_idx, &c_unit) in alignment.col_units_follow.iter().enumerate() {
        let is_moved = alignment
            .col_moved_flags
            .get(c_idx)
            .copied()
            .unwrap_or(false);
        let is_renamed = alignment
            .col_renamed_flags
            .get(c_idx)
            .copied()
            .unwrap_or(false);
        let is_ignored = alignment
            .col_ignored_flags
            .get(c_idx)
            .copied()
            .unwrap_or(false);

        match (c_unit.left, c_unit.right) {
            (Some(ca), Some(cb)) => {
                if is_renamed {
                    summary.renamed_cols += 1;
                } else {
                    summary.unchanged_cols += 1;
                }
                paired_cols.push((ca, cb, is_ignored));
            }
            (None, Some(_)) => summary.inserted_cols += 1,
            (Some(_), None) | (None, None) => summary.deleted_cols += 1,
        }
        if is_moved {
            summary.moved_cols += 1;
        }
    }

    let exact_mode =
        !options.ignore_whitespace && !options.ignore_case && options.ignore_epsilon.is_none();
    let wa = left.width();
    let wb = right.width();
    let identity_cols = exact_mode
        && wa == wb
        && paired_cols.len() == wa
        && paired_cols
            .iter()
            .enumerate()
            .all(|(i, &(ca, cb, ig))| ca == i && cb == i && !ig);

    let scan_slice = |start_idx: usize, units: &[Unit]| -> RowSummaryAccum {
        let mut acc = RowSummaryAccum::default();
        for (offset, &r_unit) in units.iter().enumerate() {
            let r_idx = start_idx + offset;
            let is_header = alignment.row_is_header.get(r_idx).copied().unwrap_or(false);
            let is_moved = alignment
                .row_moved_flags
                .get(r_idx)
                .copied()
                .unwrap_or(false);

            match (r_unit.left, r_unit.right) {
                (Some(ra), Some(rb)) => {
                    let row_mods = if identity_cols {
                        if left.row_equals_exact(ra, right, rb) {
                            0
                        } else {
                            (0..wa)
                                .filter(|&c| left.cell(c, ra) != right.cell(c, rb))
                                .count()
                        }
                    } else {
                        let mut mods = 0usize;
                        for &(ca, cb, is_ignored) in &paired_cols {
                            if !is_header && is_ignored {
                                continue;
                            }
                            let va = left.cell(ca, ra).unwrap_or("");
                            let vb = right.cell(cb, rb).unwrap_or("");
                            let eq = if exact_mode {
                                va == vb
                            } else {
                                sheetsense_core::cells_equal(va, vb, options)
                            };
                            if !eq {
                                mods += 1;
                            }
                        }
                        mods
                    };

                    if is_header {
                        acc.header_rows += 1;
                        if row_mods > 0 {
                            acc.has_header_changes = true;
                        }
                    } else {
                        if is_moved {
                            acc.moved_rows += 1;
                        }
                        if row_mods > 0 {
                            acc.modified_rows += 1;
                            acc.modified_cells += row_mods;
                        } else {
                            acc.unchanged_rows += 1;
                        }
                    }
                }
                (None, Some(_)) => {
                    if is_header {
                        acc.header_rows += 1;
                        acc.has_header_changes = true;
                    } else {
                        if is_moved {
                            acc.moved_rows += 1;
                        }
                        acc.inserted_rows += 1;
                    }
                }
                (Some(_), None) | (None, None) => {
                    if is_header {
                        acc.header_rows += 1;
                        acc.has_header_changes = true;
                    } else {
                        if is_moved {
                            acc.moved_rows += 1;
                        }
                        acc.deleted_rows += 1;
                    }
                }
            }
        }
        acc
    };

    let all_units = alignment.row_units_follow.as_slice();
    #[cfg(feature = "rayon")]
    let row_acc = if (!identity_cols && all_units.len() >= 2048) || all_units.len() >= 65_536 {
        let mid = all_units.len() / 2;
        let (mut left_acc, right_acc) = rayon::join(
            || scan_slice(0, &all_units[..mid]),
            || scan_slice(mid, &all_units[mid..]),
        );
        left_acc.merge(right_acc);
        left_acc
    } else {
        scan_slice(0, all_units)
    };

    #[cfg(not(feature = "rayon"))]
    let row_acc = scan_slice(0, all_units);

    summary.header_rows = row_acc.header_rows;
    summary.unchanged_rows = row_acc.unchanged_rows;
    summary.inserted_rows = row_acc.inserted_rows;
    summary.deleted_rows = row_acc.deleted_rows;
    summary.modified_rows = row_acc.modified_rows;
    summary.moved_rows = row_acc.moved_rows;
    summary.modified_cells = row_acc.modified_cells;
    summary.has_header_changes = row_acc.has_header_changes;
    summary
}

/// Complete diff report for a pair of two-dimensional tables.
///
/// Eagerly computes the 4-stage [`AlignmentResult`] and [`DiffSummary`] alongside $O(1)$
/// reference-counted [`DenseTable`] snapshots, while lazily materializing [`StructuredDiff`] and
/// [`SideBySideGrid`] via [`OnceLock`] on first access.
#[derive(Debug)]
pub struct TableDiffReport {
    left_table: DenseTable,
    right_table: DenseTable,
    alignment: AlignmentResult,
    summary: DiffSummary,
    options: CompareOptions,
    structured: OnceLock<StructuredDiff>,
    side_by_side: OnceLock<SideBySideGrid>,
}

impl Clone for TableDiffReport {
    fn clone(&self) -> Self {
        let structured = OnceLock::new();
        if let Some(s) = self.structured.get() {
            let _ = structured.set(s.clone());
        }
        let side_by_side = OnceLock::new();
        if let Some(grid) = self.side_by_side.get() {
            let _ = side_by_side.set(grid.clone());
        }
        Self {
            left_table: self.left_table.clone(),
            right_table: self.right_table.clone(),
            alignment: self.alignment.clone(),
            summary: self.summary,
            options: self.options.clone(),
            structured,
            side_by_side,
        }
    }
}

impl TableDiffReport {
    pub(crate) fn from_tables(
        left: &dyn TableView,
        right: &dyn TableView,
        options: CompareOptions,
    ) -> Self {
        let left_table = materialize_dense_cow(left);
        let right_table = materialize_dense_cow(right);
        let alignment = align_tables(&left_table, &right_table, &options);
        let summary = compute_summary_fast(&left_table, &right_table, &alignment, &options);
        Self {
            left_table,
            right_table,
            alignment,
            summary,
            options,
            structured: OnceLock::new(),
            side_by_side: OnceLock::new(),
        }
    }

    pub(crate) fn empty(options: CompareOptions) -> Self {
        let empty = DenseTable::empty();
        Self {
            alignment: align_tables(&empty, &empty, &options),
            left_table: empty.clone(),
            right_table: empty,
            summary: DiffSummary::default(),
            options,
            structured: OnceLock::new(),
            side_by_side: OnceLock::new(),
        }
    }

    /// Low-level 4-stage row and column alignment result.
    #[inline]
    pub fn alignment(&self) -> &AlignmentResult {
        &self.alignment
    }

    /// High-level typed [`StructuredDiff`] AST.
    #[inline]
    pub fn structured_diff(&self) -> &StructuredDiff {
        self.structured.get_or_init(|| {
            sheetsense_core::build_structured_diff(
                &self.left_table,
                &self.right_table,
                &self.alignment,
                &self.options,
            )
        })
    }

    /// Unified [`SideBySideGrid`] built under `self.options().move_strategy`.
    #[inline]
    pub fn side_by_side(&self) -> &SideBySideGrid {
        self.side_by_side.get_or_init(|| {
            sheetsense_core::build_side_by_side_grid(
                &self.left_table,
                &self.right_table,
                &self.alignment,
                &self.options,
            )
        })
    }

    /// Aggregate structural and cell-level diff statistics.
    #[inline]
    pub fn summary(&self) -> &DiffSummary {
        &self.summary
    }

    /// Comparison options used to compute this diff report.
    #[inline]
    pub fn options(&self) -> &CompareOptions {
        &self.options
    }

    /// Returns `true` if any row, column, header, move, or cell difference exists.
    #[inline]
    pub fn has_changes(&self) -> bool {
        self.summary.has_changes()
    }

    /// Renders a CJK-aligned ANSI terminal diff table using [`AnsiOptions::default()`].
    pub fn render_ansi(&self) -> String {
        render_ansi(self.structured_diff(), &self.options)
    }

    /// Renders a CJK-aligned ANSI terminal diff table using custom [`AnsiOptions`].
    pub fn render_ansi_with_options(&self, ansi_opts: &AnsiOptions) -> String {
        render_ansi_with_options(self.structured_diff(), &self.options, ansi_opts)
    }

    /// Renders an embeddable `<table class="sheetsense-diff">` HTML fragment using [`HtmlOptions::default()`].
    pub fn render_html_fragment(&self) -> String {
        render_html_fragment(self.structured_diff(), &self.options)
    }

    /// Renders an embeddable `<table class="sheetsense-diff">` HTML fragment using custom [`HtmlOptions`].
    pub fn render_html_fragment_with_options(&self, html_opts: &HtmlOptions) -> String {
        render_html_fragment_with_options(self.structured_diff(), &self.options, html_opts)
    }

    /// Renders a standalone HTML5 diff page with sticky headers and inline character diffs.
    pub fn render_html_page(&self) -> String {
        render_html_page(self.structured_diff(), &self.options)
    }

    /// Renders a standalone HTML5 diff page using custom [`HtmlOptions`].
    pub fn render_html_page_with_options(&self, html_opts: &HtmlOptions) -> String {
        render_html_page_with_options(self.structured_diff(), &self.options, html_opts)
    }

    /// Renders a GitHub / GitLab GFM Markdown diff pipe table using [`MarkdownOptions::default()`].
    pub fn render_markdown(&self) -> String {
        render_markdown(self.structured_diff(), &self.options)
    }

    /// Renders a GFM Markdown diff pipe table using custom [`MarkdownOptions`].
    pub fn render_markdown_with_options(&self, md_opts: &MarkdownOptions) -> String {
        render_markdown_with_options(self.structured_diff(), &self.options, md_opts)
    }

    /// Builds an in-memory Daff-compatible [`HighlighterOutput`] table.
    pub fn render_highlighter(&self) -> HighlighterOutput {
        build_highlighter(self.structured_diff(), &self.options)
    }

    /// Builds an in-memory Daff-compatible [`HighlighterOutput`] table with custom [`HighlighterOptions`].
    pub fn render_highlighter_with_options(
        &self,
        hl_opts: &HighlighterOptions,
    ) -> HighlighterOutput {
        sheetsense_render::build_highlighter_with_options(
            self.structured_diff(),
            &self.options,
            hl_opts,
        )
    }

    /// Renders a comma-separated RFC 4180 Highlighter CSV string.
    pub fn render_highlighter_csv(&self) -> Result<String, SheetSenseError> {
        Ok(render_highlighter_csv(
            self.structured_diff(),
            &self.options,
        )?)
    }

    /// Renders a tab-separated Highlighter TSV string.
    pub fn render_highlighter_tsv(&self) -> Result<String, SheetSenseError> {
        Ok(render_highlighter_tsv(
            self.structured_diff(),
            &self.options,
        )?)
    }

    /// Serializes [`StructuredDiff`] into a compact single-line JSON string.
    pub fn render_json(&self) -> Result<String, SheetSenseError> {
        Ok(render_json(self.structured_diff())?)
    }

    /// Serializes [`StructuredDiff`] into a pretty-printed JSON string.
    pub fn render_json_pretty(&self) -> Result<String, SheetSenseError> {
        Ok(render_json_pretty(self.structured_diff())?)
    }
}

/// Polymorphic diff report covering either a single CSV/TSV [`TableDiffReport`]
/// or a multi-sheet Excel [`WorkbookDiffReport`].
#[derive(Debug, Clone)]
pub enum AnyDiffReport {
    /// Single-table CSV/TSV diff report.
    Table(Box<TableDiffReport>),
    /// Multi-sheet Excel/ODS workbook diff report.
    Workbook(WorkbookDiffReport),
}

impl AnyDiffReport {
    /// Returns `true` if the underlying table or workbook report contains any differences.
    #[inline]
    pub fn has_changes(&self) -> bool {
        match self {
            Self::Table(t) => t.has_changes(),
            Self::Workbook(wb) => wb.has_changes(),
        }
    }

    /// Renders the diff as a CJK-aligned ANSI terminal string using [`AnsiOptions::default()`].
    pub fn render_ansi(&self) -> String {
        match self {
            Self::Table(t) => t.render_ansi(),
            Self::Workbook(wb) => wb.render_ansi(),
        }
    }

    /// Renders the diff as a CJK-aligned ANSI terminal string using custom [`AnsiOptions`].
    pub fn render_ansi_with_options(&self, ansi_opts: &AnsiOptions) -> String {
        match self {
            Self::Table(t) => t.render_ansi_with_options(ansi_opts),
            Self::Workbook(wb) => wb.render_ansi_with_options(ansi_opts),
        }
    }

    /// Renders an embeddable HTML diff fragment using [`HtmlOptions::default()`].
    pub fn render_html_fragment(&self) -> String {
        match self {
            Self::Table(t) => t.render_html_fragment(),
            Self::Workbook(wb) => wb.render_html_fragment(),
        }
    }

    /// Renders an embeddable HTML diff fragment using custom [`HtmlOptions`].
    pub fn render_html_fragment_with_options(&self, html_opts: &HtmlOptions) -> String {
        match self {
            Self::Table(t) => t.render_html_fragment_with_options(html_opts),
            Self::Workbook(wb) => wb.render_html_fragment_with_options(html_opts),
        }
    }

    /// Renders a standalone HTML5 diff page using [`HtmlOptions::default()`].
    pub fn render_html_page(&self) -> String {
        match self {
            Self::Table(t) => t.render_html_page(),
            Self::Workbook(wb) => wb.render_html_page(),
        }
    }

    /// Renders a standalone HTML5 diff page using custom [`HtmlOptions`].
    pub fn render_html_page_with_options(&self, html_opts: &HtmlOptions) -> String {
        match self {
            Self::Table(t) => t.render_html_page_with_options(html_opts),
            Self::Workbook(wb) => wb.render_html_page_with_options(html_opts),
        }
    }

    /// Renders a GFM Markdown diff report using [`MarkdownOptions::default()`].
    pub fn render_markdown(&self) -> String {
        match self {
            Self::Table(t) => t.render_markdown(),
            Self::Workbook(wb) => wb.render_markdown(),
        }
    }

    /// Renders a GFM Markdown diff report using custom [`MarkdownOptions`].
    pub fn render_markdown_with_options(&self, md_opts: &MarkdownOptions) -> String {
        match self {
            Self::Table(t) => t.render_markdown_with_options(md_opts),
            Self::Workbook(wb) => wb.render_markdown_with_options(md_opts),
        }
    }

    /// Renders a Daff-compatible Highlighter CSV string.
    pub fn render_highlighter_csv(&self) -> Result<String, SheetSenseError> {
        match self {
            Self::Table(t) => t.render_highlighter_csv(),
            Self::Workbook(wb) => wb.render_highlighter_csv(),
        }
    }

    /// Renders a Daff-compatible Highlighter TSV string.
    pub fn render_highlighter_tsv(&self) -> Result<String, SheetSenseError> {
        match self {
            Self::Table(t) => t.render_highlighter_tsv(),
            Self::Workbook(wb) => wb.render_highlighter_tsv(),
        }
    }

    /// Serializes the diff report into compact single-line JSON.
    pub fn render_json(&self) -> Result<String, SheetSenseError> {
        match self {
            Self::Table(t) => t.render_json(),
            Self::Workbook(wb) => wb.render_json(),
        }
    }

    /// Serializes the diff report into pretty-printed JSON.
    pub fn render_json_pretty(&self) -> Result<String, SheetSenseError> {
        match self {
            Self::Table(t) => t.render_json_pretty(),
            Self::Workbook(wb) => wb.render_json_pretty(),
        }
    }
}

/// Entry-point facade for configuring and running `SheetSense` tabular diffs.
#[derive(Debug, Clone, Copy, Default)]
pub struct SheetSense;

impl SheetSense {
    /// Creates a chainable [`TableDiffer`] builder initialized with [`CompareOptions::default()`].
    #[inline]
    pub fn builder() -> TableDiffer {
        TableDiffer::new()
    }
}

/// Alias for [`TableDiffer`] used as the fluent SDK builder type.
pub type SheetSenseBuilder = TableDiffer;

/// Alias for [`TableDiffer`] when orchestrating multi-sheet workbook comparisons.
pub type WorkbookDiffer = TableDiffer;

/// Fluent builder for configuring [`CompareOptions`], I/O options, and executing table or workbook comparisons.
#[derive(Debug, Clone, Default)]
pub struct TableDiffer {
    options: CompareOptions,
    csv_options: CsvReadOptions,
    excel_options: ExcelReadOptions,
}

impl TableDiffer {
    /// Creates a new [`TableDiffer`] with default comparison, CSV, and Excel options.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the entire [`CompareOptions`] configuration.
    #[inline]
    pub fn options(mut self, options: CompareOptions) -> Self {
        self.options = options;
        self
    }

    /// Replaces the [`CsvReadOptions`] used by CSV/TSV reader methods on this builder.
    #[inline]
    pub fn csv_options(mut self, csv_options: CsvReadOptions) -> Self {
        self.csv_options = csv_options;
        self
    }

    /// Replaces the [`ExcelReadOptions`] used by Excel/ODS reader methods on this builder.
    #[inline]
    pub fn excel_options(mut self, excel_options: ExcelReadOptions) -> Self {
        self.excel_options = excel_options;
        self
    }

    /// Overrides the single-byte field delimiter (e.g. `b';'`, `b'\t'`, `b'|'`, `b','`) for CSV inputs.
    #[inline]
    pub fn delimiter(mut self, delimiter: u8) -> Self {
        self.csv_options.delimiter = Some(delimiter);
        self
    }

    /// Sets the requested character encoding policy (`Auto`, `Utf8`, `Utf16Le`, `Utf16Be`, `Gb18030`) for CSV/TSV inputs.
    #[inline]
    pub fn encoding(mut self, encoding: TextEncoding) -> Self {
        self.csv_options.encoding = encoding;
        self
    }

    /// Enables or disables strict character decoding (rejecting invalid byte sequences or truncated UTF-16 trailing bytes).
    #[inline]
    pub fn strict_encoding(mut self, strict: bool) -> Self {
        self.csv_options.strict_encoding = strict;
        self
    }

    /// Sets the header detection and multi-row freezing mode.
    #[inline]
    pub fn header_mode(mut self, header_mode: HeaderMode) -> Self {
        self.options.header_mode = header_mode;
        self
    }

    /// Sets explicit primary key column names for row alignment.
    ///
    /// When explicit primary keys are supplied, prefer fallible entry points such as
    /// [`Self::try_diff_tables`], [`Self::try_diff_workbooks`], [`Self::diff_csv_bytes`],
    /// [`Self::diff_excel_bytes`], or [`Self::diff_paths`] so empty, missing, duplicate, or
    /// ignored key columns return [`SheetSenseError::InvalidConfig`]. Invalid explicit primary
    /// keys never fall back to heuristic primary-key discovery.
    pub fn primary_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.options.primary_keys = keys.into_iter().map(|s| s.as_ref().to_owned()).collect();
        self
    }

    /// Sets column names excluded from key indexing and cell modification checks.
    pub fn ignored_columns<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.options.ignored_columns = columns.into_iter().map(|s| s.as_ref().to_owned()).collect();
        self
    }

    /// Configures whether row/sheet ordering is semantically meaningful (`true` by default).
    #[inline]
    pub fn ordered(mut self, ordered: bool) -> Self {
        self.options.ordered = ordered;
        self
    }

    /// Configures the move presentation strategy (`FollowTarget` or `SplitDeleteInsert`) for `SideBySideGrid`.
    #[inline]
    pub fn move_strategy(mut self, move_strategy: MoveDisplayStrategy) -> Self {
        self.options.move_strategy = move_strategy;
        self
    }

    /// Configures how many unchanged context rows to retain around diffs in folded outputs.
    #[inline]
    pub fn context_rows(mut self, context_rows: usize) -> Self {
        self.options.context_rows = context_rows;
        self
    }

    /// Configures how many unchanged context columns to retain around diffs in folded outputs.
    #[inline]
    pub fn context_cols(mut self, context_cols: usize) -> Self {
        self.options.context_cols = context_cols;
        self
    }

    /// Configures whether to display all unchanged rows without context folding.
    #[inline]
    pub fn show_unchanged_rows(mut self, show_unchanged_rows: bool) -> Self {
        self.options.show_unchanged_rows = show_unchanged_rows;
        self
    }

    /// Configures whether to display all unchanged columns without context folding.
    #[inline]
    pub fn show_unchanged_cols(mut self, show_unchanged_cols: bool) -> Self {
        self.options.show_unchanged_cols = show_unchanged_cols;
        self
    }

    /// Configures whether leading/trailing whitespace is trimmed during cell comparison.
    #[inline]
    pub fn ignore_whitespace(mut self, ignore_whitespace: bool) -> Self {
        self.options.ignore_whitespace = ignore_whitespace;
        self
    }

    /// Configures case-insensitive header and cell comparison.
    #[inline]
    pub fn ignore_case(mut self, ignore_case: bool) -> Self {
        self.options.ignore_case = ignore_case;
        self
    }

    /// Configures optional floating-point numeric tolerance `epsilon` (e.g. `Some(1e-6)`).
    #[inline]
    pub fn ignore_epsilon(mut self, ignore_epsilon: Option<f64>) -> Self {
        self.options.ignore_epsilon = ignore_epsilon;
        self
    }

    /// Compares two in-memory [`TableView`]s directly without I/O.
    ///
    /// This infallible convenience method skips [`ConfigError`] reporting. Whenever explicit
    /// `primary_keys` or `ignore_epsilon` are configured, prefer [`Self::try_diff_tables`] so
    /// missing, empty, ambiguous, or ignored primary keys and invalid `epsilon` values return
    /// `Err(SheetSenseError::InvalidConfig(_))`. Even when called directly with invalid explicit
    /// `primary_keys`, alignment never silently falls back to heuristic primary-key discovery.
    pub fn diff_tables(&self, old: &dyn TableView, new: &dyn TableView) -> TableDiffReport {
        TableDiffReport::from_tables(old, new, self.options.clone())
    }

    /// Strictly validates [`CompareOptions`] (including non-empty `primary_keys` existence,
    /// uniqueness, non-overlap with `ignored_columns`, and finite non-negative `ignore_epsilon`)
    /// against `old` and `new` before computing [`TableDiffReport`].
    ///
    /// Prefer this method over [`Self::diff_tables`] whenever caller-supplied options may be
    /// invalid and should fail fast with [`SheetSenseError::InvalidConfig`].
    pub fn try_diff_tables(
        &self,
        old: &dyn TableView,
        new: &dyn TableView,
    ) -> Result<TableDiffReport, SheetSenseError> {
        validate_sdk_options(&self.options)?;
        validate_options_for_tables(old, new, &self.options)?;
        Ok(self.diff_tables(old, new))
    }

    /// Decodes (UTF-8 / BOM / UTF-16 / GB18030) and diffs two CSV/TSV byte slices.
    pub fn diff_csv_bytes(
        &self,
        old_csv: &[u8],
        new_csv: &[u8],
    ) -> Result<TableDiffReport, SheetSenseError> {
        let old_table = read_csv_bytes_with_options(old_csv, &self.csv_options)?;
        let new_table = read_csv_bytes_with_options(new_csv, &self.csv_options)?;
        self.try_diff_tables(&old_table, &new_table)
    }

    /// Decodes and diffs two tab-separated (`\t`) byte slices.
    pub fn diff_tsv_bytes(
        &self,
        old_tsv: &[u8],
        new_tsv: &[u8],
    ) -> Result<TableDiffReport, SheetSenseError> {
        let mut tsv_opts = self.csv_options;
        if tsv_opts.delimiter.is_none() {
            tsv_opts.delimiter = Some(b'\t');
        }
        let old_table = read_csv_bytes_with_options(old_tsv, &tsv_opts)?;
        let new_table = read_csv_bytes_with_options(new_tsv, &tsv_opts)?;
        self.try_diff_tables(&old_table, &new_table)
    }

    /// Reads and diffs two CSV or TSV files on disk.
    pub fn diff_csv_files(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
    ) -> Result<TableDiffReport, SheetSenseError> {
        let old_table = read_csv_file_with_options(old_path, &self.csv_options)?;
        let new_table = read_csv_file_with_options(new_path, &self.csv_options)?;
        self.try_diff_tables(&old_table, &new_table)
    }

    /// Parses and diffs two optional in-memory Excel/ODS workbooks (`.xlsx`, `.xlsm`, `.xls`, `.xlsb`, `.ods`).
    ///
    /// Passing `None` on either side represents an added or deleted workbook.
    pub fn diff_excel_bytes(
        &self,
        old_xlsx: Option<&[u8]>,
        new_xlsx: Option<&[u8]>,
    ) -> Result<WorkbookDiffReport, SheetSenseError> {
        let old_wb = match old_xlsx {
            Some(bytes) => Some(read_excel_bytes_with_options(bytes, &self.excel_options)?),
            None => None,
        };
        let new_wb = match new_xlsx {
            Some(bytes) => Some(read_excel_bytes_with_options(bytes, &self.excel_options)?),
            None => None,
        };
        workbook::try_diff_workbooks(old_wb.as_ref(), new_wb.as_ref(), &self.options)
    }

    /// Reads and diffs two optional Excel/ODS workbook files on disk.
    ///
    /// Null device paths (`/dev/null` or `NUL`) are treated identically to `None`.
    pub fn diff_excel_files<P1: AsRef<Path>, P2: AsRef<Path>>(
        &self,
        old_path: Option<P1>,
        new_path: Option<P2>,
    ) -> Result<WorkbookDiffReport, SheetSenseError> {
        let eff_old = normalize_side_path(old_path.as_ref().map(AsRef::as_ref));
        let eff_new = normalize_side_path(new_path.as_ref().map(AsRef::as_ref));

        let old_wb = match eff_old {
            Some(p) => Some(read_excel_file_with_options(p, &self.excel_options)?),
            None => None,
        };
        let new_wb = match eff_new {
            Some(p) => Some(read_excel_file_with_options(p, &self.excel_options)?),
            None => None,
        };
        workbook::try_diff_workbooks(old_wb.as_ref(), new_wb.as_ref(), &self.options)
    }

    /// Diffs two pre-parsed [`WorkbookData`] structures (parallelized across worksheets via `rayon`).
    ///
    /// This infallible convenience method skips [`ConfigError`] reporting. Whenever explicit
    /// `primary_keys` or `ignore_epsilon` are configured, prefer [`Self::try_diff_workbooks`] so
    /// invalid options return `Err(SheetSenseError::InvalidConfig(_))` before diffing worksheets.
    /// Even when called directly with invalid explicit `primary_keys`, per-sheet alignment never
    /// silently falls back to heuristic primary-key discovery.
    pub fn diff_workbooks(
        &self,
        old_wb: Option<&WorkbookData>,
        new_wb: Option<&WorkbookData>,
    ) -> WorkbookDiffReport {
        workbook::diff_workbooks(old_wb, new_wb, &self.options)
    }

    /// Strictly validates [`CompareOptions`] across non-empty worksheets (including non-empty
    /// `primary_keys` and finite non-negative `ignore_epsilon`) and diffs two [`WorkbookData`]
    /// structures.
    ///
    /// Prefer this method over [`Self::diff_workbooks`] whenever caller-supplied options may be
    /// invalid and should fail fast with [`SheetSenseError::InvalidConfig`].
    pub fn try_diff_workbooks(
        &self,
        old_wb: Option<&WorkbookData>,
        new_wb: Option<&WorkbookData>,
    ) -> Result<WorkbookDiffReport, SheetSenseError> {
        workbook::try_diff_workbooks(old_wb, new_wb, &self.options)
    }

    /// Diffs two file paths (including Git external-diff invocations with `/dev/null` or `NUL` sides),
    /// auto-dispatching between multi-sheet Excel/ODS and CSV/TSV based on `logical_path_hint`,
    /// `new_path`, then `old_path`.
    ///
    /// When `sheet_filter` is `Some(sheet_name)` on Excel inputs, ONLY `sheet_name` is parsed from
    /// disk (`P2-04`) so unrelated sheets are never materialized.
    pub fn diff_paths(
        &self,
        logical_path_hint: Option<&Path>,
        old_path: Option<&Path>,
        new_path: Option<&Path>,
        sheet_filter: Option<&str>,
    ) -> Result<AnyDiffReport, SheetSenseError> {
        let eff_old = normalize_side_path(old_path);
        let eff_new = normalize_side_path(new_path);

        let kind = [logical_path_hint, eff_new, eff_old]
            .into_iter()
            .flatten()
            .find_map(classify_path_kind)
            .unwrap_or(PathKind::Csv);

        match kind {
            PathKind::Excel => {
                if let Some(sheet_name) = sheet_filter {
                    let old_single = match eff_old {
                        Some(p) => match read_excel_sheet_file_with_options(
                            p,
                            sheet_name,
                            &self.excel_options,
                        ) {
                            Ok(table) => Some(WorkbookData {
                                sheets: vec![WorkbookSheet {
                                    name: sheet_name.to_string(),
                                    table,
                                }],
                            }),
                            Err(IoError::SheetNotFound(_)) => {
                                Some(WorkbookData { sheets: Vec::new() })
                            }
                            Err(e) => return Err(SheetSenseError::Io(e)),
                        },
                        None => None,
                    };
                    let new_single = match eff_new {
                        Some(p) => match read_excel_sheet_file_with_options(
                            p,
                            sheet_name,
                            &self.excel_options,
                        ) {
                            Ok(table) => Some(WorkbookData {
                                sheets: vec![WorkbookSheet {
                                    name: sheet_name.to_string(),
                                    table,
                                }],
                            }),
                            Err(IoError::SheetNotFound(_)) => {
                                Some(WorkbookData { sheets: Vec::new() })
                            }
                            Err(e) => return Err(SheetSenseError::Io(e)),
                        },
                        None => None,
                    };

                    let old_has = old_single.as_ref().is_some_and(|w| !w.sheets.is_empty());
                    let new_has = new_single.as_ref().is_some_and(|w| !w.sheets.is_empty());
                    if !old_has && !new_has && (eff_old.is_some() || eff_new.is_some()) {
                        return Err(SheetSenseError::Io(IoError::SheetNotFound(
                            sheet_name.to_string(),
                        )));
                    }

                    let wb_report = workbook::try_diff_workbooks(
                        old_single.as_ref(),
                        new_single.as_ref(),
                        &self.options,
                    )?;
                    Ok(AnyDiffReport::Workbook(wb_report))
                } else {
                    let wb_report = self.diff_excel_files(eff_old, eff_new)?;
                    Ok(AnyDiffReport::Workbook(wb_report))
                }
            }
            PathKind::Tsv => {
                let mut tsv_opts = self.csv_options;
                if tsv_opts.delimiter.is_none() {
                    tsv_opts.delimiter = Some(b'\t');
                }
                let old_table = match eff_old {
                    Some(p) => {
                        let bytes = std::fs::read(p).map_err(IoError::from)?;
                        read_csv_bytes_with_options(&bytes, &tsv_opts)?
                    }
                    None => DenseTable::empty(),
                };
                let new_table = match eff_new {
                    Some(p) => {
                        let bytes = std::fs::read(p).map_err(IoError::from)?;
                        read_csv_bytes_with_options(&bytes, &tsv_opts)?
                    }
                    None => DenseTable::empty(),
                };
                let _ = sheet_filter;
                Ok(AnyDiffReport::Table(Box::new(
                    self.try_diff_tables(&old_table, &new_table)?,
                )))
            }
            PathKind::Csv => {
                let old_table = match eff_old {
                    Some(p) => read_csv_file_with_options(p, &self.csv_options)?,
                    None => DenseTable::empty(),
                };
                let new_table = match eff_new {
                    Some(p) => read_csv_file_with_options(p, &self.csv_options)?,
                    None => DenseTable::empty(),
                };
                let _ = sheet_filter;
                Ok(AnyDiffReport::Table(Box::new(
                    self.try_diff_tables(&old_table, &new_table)?,
                )))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    Excel,
    Tsv,
    Csv,
}

fn classify_path_kind(path: &Path) -> Option<PathKind> {
    if is_excel_extension(path) {
        return Some(PathKind::Excel);
    }
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("tsv") || ext.eq_ignore_ascii_case("tab") {
        Some(PathKind::Tsv)
    } else if ext.eq_ignore_ascii_case("csv") || ext.eq_ignore_ascii_case("ssv") {
        Some(PathKind::Csv)
    } else {
        None
    }
}

fn normalize_side_path(path: Option<&Path>) -> Option<&Path> {
    let p = path?;
    if p.as_os_str().is_empty() || p == Path::new("/dev/null") {
        return None;
    }
    if p.to_str().is_some_and(|raw| {
        raw.eq_ignore_ascii_case("/dev/null")
            || raw.eq_ignore_ascii_case("nul")
            || raw.eq_ignore_ascii_case(r"\\.\nul")
    }) {
        return None;
    }
    Some(p)
}

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct ReadmeDoctests;

#[cfg(doctest)]
#[doc = include_str!("../../../docs/usage.md")]
struct UsageDoctests;

#[cfg(test)]
mod tests {
    use super::*;

    fn make_table(rows: &[&[&str]]) -> DenseTable {
        DenseTable::new(
            rows.iter()
                .map(|r| r.iter().map(|s| (*s).to_string()).collect())
                .collect(),
        )
    }

    #[test]
    fn public_report_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TableDiffReport>();
        assert_send_sync::<SheetDiffReport>();
        assert_send_sync::<WorkbookDiffReport>();
        assert_send_sync::<AnyDiffReport>();
        assert_send_sync::<SheetSenseError>();
    }

    #[test]
    fn lazy_side_by_side_matches_eager_build_for_both_move_strategies() {
        let left = make_table(&[
            &["##var", "id", "name", "legacy", "score"],
            &["##type", "int", "string", "string", "int"],
            &["", "1", "Alpha", "old_1", "10"],
            &["", "2", "DeletedRow", "old_2", "20"],
            &["", "3", "Gamma", "old_3", "30"],
            &["", "4", "MovedUp", "old_4", "40"],
        ]);
        let right = make_table(&[
            &["##var", "score", "id", "full_name", "added_col"],
            &["##type", "int", "int", "string", "bool"],
            &["", "45", "4", "MovedUp", "true"],
            &["", "10", "1", "Alpha", "false"],
            &["", "30", "3", "Gamma", "true"],
            &["", "50", "5", "InsertedRow", "false"],
        ]);

        for strategy in [
            MoveDisplayStrategy::FollowTarget,
            MoveDisplayStrategy::SplitDeleteInsert,
        ] {
            let report = SheetSense::builder()
                .move_strategy(strategy)
                .diff_tables(&left, &right);

            assert!(report.side_by_side.get().is_none());
            assert_eq!(
                report.summary(),
                &report.structured_diff().summary,
                "fast summary must match StructuredDiff::summary under {strategy:?}"
            );

            let expected = sheetsense_core::build_side_by_side_grid(
                &left,
                &right,
                report.alignment(),
                report.options(),
            );
            let actual = report.side_by_side();
            assert_eq!(actual, &expected, "mismatch under {strategy:?}");
        }
    }

    #[test]
    fn lazy_side_by_side_handles_empty_and_single_sided_tables() {
        let empty = DenseTable::empty();
        let non_empty = make_table(&[&["id", "val"], &["1", "x"]]);

        for (l, r) in [(&empty, &empty), (&empty, &non_empty), (&non_empty, &empty)] {
            for strategy in [
                MoveDisplayStrategy::FollowTarget,
                MoveDisplayStrategy::SplitDeleteInsert,
            ] {
                let report = SheetSense::builder()
                    .move_strategy(strategy)
                    .diff_tables(l, r);
                let expected = sheetsense_core::build_side_by_side_grid(
                    l,
                    r,
                    report.alignment(),
                    report.options(),
                );
                assert_eq!(report.side_by_side(), &expected);
            }
        }
    }

    #[test]
    fn eager_side_by_side_preserves_unnormalized_raw_strings() {
        let left = make_table(&[
            &["id", "name", "updated_at"],
            &["1", "  Alice  ", "2026-01-01"],
        ]);
        let right = make_table(&[&["id", "name", "updated_at"], &["1", "alice", "2026-12-31"]]);

        let report = SheetSense::builder()
            .ignore_whitespace(true)
            .ignore_case(true)
            .ignored_columns(["updated_at"])
            .diff_tables(&left, &right);

        assert!(!report.has_changes());
        assert!(report.side_by_side.get().is_none());
        let grid = report.side_by_side();
        assert_eq!(grid.left_cell(1, 1), Some("  Alice  "));
        assert_eq!(grid.right_cell(1, 1), Some("alice"));
        assert_eq!(grid.left_cell(2, 1), Some("2026-01-01"));
        assert_eq!(grid.right_cell(2, 1), Some("2026-12-31"));
    }

    #[test]
    fn workbook_rename_reorder_and_empty_short_circuit_semantics() {
        // 1. Distinct content -> Legacy Deleted + AddedTab Added
        let old_wb = WorkbookData {
            sheets: vec![
                WorkbookSheet {
                    name: "Config".to_string(),
                    table: make_table(&[&["k", "v"], &["a", "1"]]),
                },
                WorkbookSheet {
                    name: "Blank".to_string(),
                    table: make_table(&[&["", "  "], &["", ""]]),
                },
                WorkbookSheet {
                    name: "Legacy".to_string(),
                    table: make_table(&[&["old_k"], &["old_v"]]),
                },
            ],
        };
        let new_wb = WorkbookData {
            sheets: vec![
                WorkbookSheet {
                    name: "Config".to_string(),
                    table: make_table(&[&["k", "v"], &["a", "2"]]),
                },
                WorkbookSheet {
                    name: "Blank".to_string(),
                    table: DenseTable::empty(),
                },
                WorkbookSheet {
                    name: "AddedTab".to_string(),
                    table: make_table(&[&["new_k"], &["new_v"]]),
                },
            ],
        };

        let wb_report = SheetSense::builder().diff_workbooks(Some(&old_wb), Some(&new_wb));
        assert!(wb_report.has_changes());
        assert_eq!(wb_report.summary().total_sheets, 4);
        assert_eq!(wb_report.summary().modified_sheets, 1);
        assert_eq!(wb_report.summary().empty_sheets, 1);
        assert_eq!(wb_report.summary().deleted_sheets, 1);
        assert_eq!(wb_report.summary().added_sheets, 1);

        let blank = wb_report.sheet("Blank").expect("Blank sheet should exist");
        assert_eq!(blank.status(), SheetStatus::Empty);
        assert!(!blank.has_changes());

        let filtered = wb_report
            .filter_sheet("Config")
            .expect("Config sheet filter should succeed");
        assert_eq!(filtered.sheets().len(), 1);
        assert_eq!(filtered.sheets()[0].name(), "Config");

        let missing_err = wb_report
            .filter_sheet("DoesNotExist")
            .expect_err("missing sheet should error");
        assert!(matches!(
            missing_err,
            SheetSenseError::Io(IoError::SheetNotFound(ref s)) if s == "DoesNotExist"
        ));

        // 2. P1-09 Case 47: Exact name `B` locks first; remaining `A -> C` with identical content pairs as `Renamed`!
        let tbl = make_table(&[&["id", "val"], &["r", "a"]]);
        let wb_47_old = WorkbookData {
            sheets: vec![
                WorkbookSheet {
                    name: "A".into(),
                    table: tbl.clone(),
                },
                WorkbookSheet {
                    name: "B".into(),
                    table: tbl.clone(),
                },
            ],
        };
        let wb_47_new = WorkbookData {
            sheets: vec![
                WorkbookSheet {
                    name: "B".into(),
                    table: tbl.clone(),
                },
                WorkbookSheet {
                    name: "C".into(),
                    table: tbl.clone(),
                },
            ],
        };
        let rep_47 = SheetSense::builder().diff_workbooks(Some(&wb_47_old), Some(&wb_47_new));
        assert!(rep_47.has_changes());
        assert_eq!(rep_47.summary().renamed_sheets, 1);
        assert_eq!(rep_47.summary().unchanged_sheets, 1);
        let sheet_c = rep_47.sheet("C").expect("sheet C");
        assert_eq!(sheet_c.status(), SheetStatus::Renamed);
        assert_eq!(sheet_c.old_name(), Some("A"));
        assert_eq!(sheet_c.new_name(), Some("C"));

        // 3. P1-09 Case 48: Tab reorder only (`[One, Two]` -> `[Two, One]`) marks `moved_sheets == 1` and `has_changes() == true`!
        let wb_48_old = WorkbookData {
            sheets: vec![
                WorkbookSheet {
                    name: "One".into(),
                    table: make_table(&[&["id"], &["1"]]),
                },
                WorkbookSheet {
                    name: "Two".into(),
                    table: make_table(&[&["id"], &["2"]]),
                },
            ],
        };
        let wb_48_new = WorkbookData {
            sheets: vec![
                WorkbookSheet {
                    name: "Two".into(),
                    table: make_table(&[&["id"], &["2"]]),
                },
                WorkbookSheet {
                    name: "One".into(),
                    table: make_table(&[&["id"], &["1"]]),
                },
            ],
        };
        let rep_48 = SheetSense::builder().diff_workbooks(Some(&wb_48_old), Some(&wb_48_new));
        assert!(rep_48.has_changes());
        assert_eq!(rep_48.summary().moved_sheets, 1);
    }

    #[test]
    fn n06_sdk_try_diff_rejects_empty_primary_key_and_non_finite_epsilon() {
        let with_empty_hdr = make_table(&[&["id", "", "val"], &["1", "a", "x"], &["2", "b", "y"]]);
        let with_empty_hdr_new =
            make_table(&[&["id", "", "val"], &["2", "b", "y"], &["1", "a", "X"]]);
        let empty = DenseTable::empty();

        // Empty or whitespace-only explicit primary key must be rejected even when an empty header cell exists or tables are empty.
        for bad_key in ["", "   "] {
            let err = SheetSense::builder()
                .primary_keys([bad_key])
                .try_diff_tables(&with_empty_hdr, &with_empty_hdr_new)
                .expect_err("empty/whitespace primary key must error");
            assert!(matches!(
                err,
                SheetSenseError::InvalidConfig(ConfigError::PrimaryKeyNotFound { .. })
            ));

            let err_empty = SheetSense::builder()
                .primary_keys([bad_key])
                .try_diff_tables(&empty, &empty)
                .expect_err("empty/whitespace primary key on empty tables must error");
            assert!(matches!(
                err_empty,
                SheetSenseError::InvalidConfig(ConfigError::PrimaryKeyNotFound { .. })
            ));

            let err_wb = SheetSense::builder()
                .primary_keys([bad_key])
                .try_diff_workbooks(None, None)
                .expect_err("empty/whitespace primary key on workbooks must error");
            assert!(matches!(
                err_wb,
                SheetSenseError::InvalidConfig(ConfigError::PrimaryKeyNotFound { .. })
            ));
        }

        // Non-finite or negative epsilon must be rejected in both table and workbook fallible entry points.
        for bad_eps in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -0.01] {
            let err_tbl = SheetSense::builder()
                .ignore_epsilon(Some(bad_eps))
                .try_diff_tables(&with_empty_hdr, &with_empty_hdr_new)
                .expect_err("non-finite or negative epsilon must error");
            assert!(matches!(
                err_tbl,
                SheetSenseError::InvalidConfig(ConfigError::InvalidEpsilon(_))
            ));

            let err_wb = SheetSense::builder()
                .ignore_epsilon(Some(bad_eps))
                .try_diff_workbooks(None, None)
                .expect_err("non-finite or negative epsilon must error on workbooks");
            assert!(matches!(
                err_wb,
                SheetSenseError::InvalidConfig(ConfigError::InvalidEpsilon(_))
            ));
        }
    }

    #[test]
    fn n15_workbook_html_and_markdown_sanitize_sheet_names_and_badges() {
        let tbl_old = make_table(&[&["id", "val"], &["1", "a"], &["2", "b"]]);
        let tbl_new = make_table(&[&["id", "val"], &["1", "a"], &["2", "B"]]);
        let old_name = "Old\x1b[31m\x07\u{009b}31m\t\r\n<tag>|\u{202e}txt";
        let new_name = "New\x1b]8;;http://x\x07\u{009b}32m\t\n<script>|\u{202e}exe";

        let old_wb = WorkbookData {
            sheets: vec![WorkbookSheet {
                name: old_name.to_string(),
                table: tbl_old,
            }],
        };
        let new_wb = WorkbookData {
            sheets: vec![WorkbookSheet {
                name: new_name.to_string(),
                table: tbl_new,
            }],
        };

        let report = SheetSense::builder().diff_workbooks(Some(&old_wb), Some(&new_wb));
        assert_eq!(report.summary().renamed_sheets, 1);

        let expected_safe_new = sanitize_inline_text(new_name);
        let raw_badge = format!("Renamed: {old_name}->{new_name}");
        let expected_safe_badge = sanitize_inline_text(&raw_badge);

        let html_frag = report.render_html_fragment();
        assert!(!html_frag.contains('\x1b'));
        assert!(!html_frag.contains('\x07'));
        assert!(!html_frag.contains('\u{009b}'));
        assert!(!html_frag.contains("<script>"));
        assert!(html_frag.contains(&format!(
            "data-sheet=\"{}\"",
            escape_html(&expected_safe_new)
        )));
        assert!(html_frag.contains(&format!(
            "<span class=\"ss-badge\">{}</span>",
            escape_html(&expected_safe_badge)
        )));

        let html_page = report.render_html_page_with_options(&HtmlOptions {
            title: "Title\x1b[31m\x07\n<b>".to_string(),
            ..HtmlOptions::default()
        });
        assert!(!html_page.contains('\x1b'));
        assert!(!html_page.contains('\x07'));
        assert!(!html_page.contains("<b>"));
        assert!(html_page.contains("<title>Title[31m↵&lt;b&gt;</title>"));

        let md = report.render_markdown();
        assert!(!md.contains('\x1b'));
        assert!(!md.contains('\x07'));
        assert!(!md.contains('\u{009b}'));
        assert!(!md.contains("<script>"));
        let expected_md_heading = format!(
            "### {} ({})",
            escape_markdown_cell(&expected_safe_new),
            escape_markdown_cell(&expected_safe_badge)
        );
        assert!(
            md.starts_with(&expected_md_heading),
            "unexpected markdown heading:\n{md}"
        );
    }
}
