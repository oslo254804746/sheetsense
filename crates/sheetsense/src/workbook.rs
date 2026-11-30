//! Multi-sheet workbook matching (exact-name priority + deterministic content-similarity rename
//! detection + tab move tracking), empty-sheet short-circuiting, parallel `rayon` diff orchestration,
//! and multi-sheet rendering for `SheetSense`.

use std::collections::HashMap;

use sheetsense_core::{
    detect_moved_pairs, normalize_cell, stationary_barrier_merge, validate_options_for_tables,
    CompareOptions, DenseTable, DiffSummary, SideBySideGrid, StructuredDiff, TableView, Unit,
};
use sheetsense_io::{write_csv_string, IoError, WorkbookData, WorkbookSheet};
use sheetsense_render::{
    escape_html, escape_markdown_cell, pad_or_truncate_visual, sanitize_inline_text, AnsiOptions,
    HtmlOptions, MarkdownOptions,
};

#[cfg(feature = "serde")]
use sheetsense_render::RenderError;

use crate::{SheetSenseError, TableDiffReport};

/// Minimum symmetric non-empty cell multiset Dice similarity (`(0.5, 1.0]`) required to pair
/// two uniquely best-matching unmatched non-empty worksheets as [`SheetStatus::Renamed`].
const SHEET_RENAME_SIMILARITY_THRESHOLD: f64 = 0.5_f64;

/// Structural diff classification of an individual worksheet within a workbook comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SheetStatus {
    /// Worksheet exists in both workbooks under the same name with non-empty data and zero cell/row/col differences.
    Unchanged,
    /// Worksheet exists in both workbooks under the same name and has structural or cell-level differences.
    Modified,
    /// Unmatched non-empty worksheet paired across workbooks by unique content similarity (`> 0.5`).
    Renamed,
    /// Worksheet exists only in the new (right) workbook.
    Added,
    /// Worksheet exists only in the old (left) workbook.
    Deleted,
    /// Paired worksheet (or auxiliary blank tab on single-sided multi-sheet workbook) is effectively empty.
    Empty,
}

impl SheetStatus {
    /// Returns `true` if this worksheet status itself represents a content or tab-existence change
    /// (`Modified`, `Renamed`, `Added`, or `Deleted`). Note that an `Unchanged` or `Empty` worksheet
    /// may still have `SheetDiffReport::is_moved() == true` when tabs were reordered.
    #[inline]
    pub const fn has_changes(self) -> bool {
        matches!(
            self,
            Self::Modified | Self::Renamed | Self::Added | Self::Deleted
        )
    }

    /// Human-readable PascalCase status label.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "Unchanged",
            Self::Modified => "Modified",
            Self::Renamed => "Renamed",
            Self::Added => "Added",
            Self::Deleted => "Deleted",
            Self::Empty => "Empty",
        }
    }

    /// Compact lowercase status identifier used in HTML `data-status` attributes.
    #[inline]
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Modified => "modified",
            Self::Renamed => "renamed",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Empty => "empty",
        }
    }
}

/// Aggregate worksheet-level counts across a [`WorkbookDiffReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WorkbookDiffSummary {
    /// Total number of unified worksheets in the workbook comparison.
    pub total_sheets: usize,
    /// Number of same-name paired non-empty worksheets with identical content.
    pub unchanged_sheets: usize,
    /// Number of same-name paired worksheets with structural or cell-level changes.
    pub modified_sheets: usize,
    /// Number of non-empty worksheets paired across distinct tab names (`old_name -> new_name`).
    pub renamed_sheets: usize,
    /// Number of paired worksheets whose tab order moved across the workbook (when `options.ordered` is `true`).
    pub moved_sheets: usize,
    /// Number of newly added worksheets.
    pub added_sheets: usize,
    /// Number of deleted worksheets.
    pub deleted_sheets: usize,
    /// Number of effectively empty paired worksheets short-circuited without alignment.
    pub empty_sheets: usize,
}

impl WorkbookDiffSummary {
    /// Returns `true` if any worksheet was modified, renamed, moved, added, or deleted.
    #[inline]
    pub const fn has_changes(&self) -> bool {
        self.modified_sheets > 0
            || self.renamed_sheets > 0
            || self.moved_sheets > 0
            || self.added_sheets > 0
            || self.deleted_sheets > 0
    }

    fn from_sheets(sheets: &[SheetDiffReport]) -> Self {
        let mut summary = Self {
            total_sheets: sheets.len(),
            ..Self::default()
        };
        for sheet in sheets {
            match sheet.status {
                SheetStatus::Unchanged => summary.unchanged_sheets += 1,
                SheetStatus::Modified => summary.modified_sheets += 1,
                SheetStatus::Renamed => summary.renamed_sheets += 1,
                SheetStatus::Added => summary.added_sheets += 1,
                SheetStatus::Deleted => summary.deleted_sheets += 1,
                SheetStatus::Empty => summary.empty_sheets += 1,
            }
            if sheet.is_moved {
                summary.moved_sheets += 1;
            }
        }
        summary
    }
}

/// Diff report for a single named worksheet inside a [`WorkbookDiffReport`].
#[derive(Debug, Clone)]
pub struct SheetDiffReport {
    name: String,
    old_name: Option<String>,
    new_name: Option<String>,
    status: SheetStatus,
    is_moved: bool,
    report: TableDiffReport,
}

impl SheetDiffReport {
    pub(crate) fn new_with_meta(
        name: String,
        old_name: Option<String>,
        new_name: Option<String>,
        status: SheetStatus,
        is_moved: bool,
        report: TableDiffReport,
    ) -> Self {
        Self {
            name,
            old_name,
            new_name,
            status,
            is_moved,
            report,
        }
    }

    /// Canonical worksheet tab name (uses `new_name` when present, otherwise `old_name`).
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Worksheet tab name in the old (left) workbook, if present.
    #[inline]
    pub fn old_name(&self) -> Option<&str> {
        self.old_name.as_deref()
    }

    /// Worksheet tab name in the new (right) workbook, if present.
    #[inline]
    pub fn new_name(&self) -> Option<&str> {
        self.new_name.as_deref()
    }

    /// Worksheet-level diff status (`Unchanged`, `Modified`, `Renamed`, `Added`, `Deleted`, or `Empty`).
    #[inline]
    pub fn status(&self) -> SheetStatus {
        self.status
    }

    /// Returns `true` if this worksheet tab moved relative to stationary tabs in the workbook.
    #[inline]
    pub fn is_moved(&self) -> bool {
        self.is_moved
    }

    /// Returns `true` if this worksheet has any content, existence, rename, or tab-order differences.
    #[inline]
    pub fn has_changes(&self) -> bool {
        self.status.has_changes() || self.is_moved
    }

    /// Underlying [`TableDiffReport`] for this worksheet.
    #[inline]
    pub fn report(&self) -> &TableDiffReport {
        &self.report
    }

    /// Side-by-side comparison grid for this worksheet (lazily materialized on first access).
    #[inline]
    pub fn side_by_side(&self) -> &SideBySideGrid {
        self.report.side_by_side()
    }

    /// Structured diff AST for this worksheet.
    #[inline]
    pub fn structured_diff(&self) -> &StructuredDiff {
        self.report.structured_diff()
    }

    /// Cell and row/column diff summary statistics for this worksheet.
    #[inline]
    pub fn summary(&self) -> &DiffSummary {
        self.report.summary()
    }

    fn status_badge_text(&self) -> String {
        let base = if self.status == SheetStatus::Renamed {
            match (self.old_name(), self.new_name()) {
                (Some(o), Some(n)) => format!("Renamed: {o}->{n}"),
                _ => "Renamed".to_string(),
            }
        } else {
            self.status.label().to_string()
        };
        if self.is_moved {
            format!("{base}, Moved")
        } else {
            base
        }
    }
}

/// Multi-sheet workbook diff report supporting per-sheet inspection, filtering, and unified rendering.
#[derive(Debug, Clone, Default)]
pub struct WorkbookDiffReport {
    sheets: Vec<SheetDiffReport>,
    summary: WorkbookDiffSummary,
}

impl WorkbookDiffReport {
    pub(crate) fn from_sheets(sheets: Vec<SheetDiffReport>) -> Self {
        let summary = WorkbookDiffSummary::from_sheets(&sheets);
        Self { sheets, summary }
    }

    /// Ordered slice of per-worksheet diff reports.
    #[inline]
    pub fn sheets(&self) -> &[SheetDiffReport] {
        &self.sheets
    }

    /// Looks up a worksheet diff report by exact worksheet name (matches canonical `name`, `new_name`, or `old_name`).
    #[inline]
    pub fn sheet(&self, name: &str) -> Option<&SheetDiffReport> {
        self.sheets.iter().find(|s| s.name == name).or_else(|| {
            self.sheets.iter().find(|s| {
                s.new_name.as_deref() == Some(name) || s.old_name.as_deref() == Some(name)
            })
        })
    }

    /// Aggregate worksheet-level summary counts.
    #[inline]
    pub fn summary(&self) -> &WorkbookDiffSummary {
        &self.summary
    }

    /// Returns `true` if at least one worksheet in the workbook has differences.
    #[inline]
    pub fn has_changes(&self) -> bool {
        self.summary.has_changes()
    }

    /// Returns a narrowed [`WorkbookDiffReport`] containing only `sheet_name`, or
    /// `Err(SheetSenseError::Io(IoError::SheetNotFound(...)))` if `sheet_name` is absent.
    pub fn filter_sheet(&self, sheet_name: &str) -> Result<Self, SheetSenseError> {
        let mut found = self
            .sheet(sheet_name)
            .cloned()
            .ok_or_else(|| SheetSenseError::Io(IoError::SheetNotFound(sheet_name.to_string())))?;
        // A single isolated worksheet has no sibling tabs to reorder against.
        found.is_moved = false;
        Ok(Self::from_sheets(vec![found]))
    }

    fn visible_sheets(&self) -> Vec<&SheetDiffReport> {
        if self.has_changes() {
            self.sheets
                .iter()
                .filter(|s| {
                    s.has_changes()
                        || (s.status != SheetStatus::Empty
                            && s.report.options().show_unchanged_rows)
                })
                .collect()
        } else {
            self.sheets
                .iter()
                .filter(|s| s.status != SheetStatus::Empty)
                .collect()
        }
    }

    /// Renders all relevant worksheets as CJK-aligned ANSI terminal tables using [`AnsiOptions::default()`].
    pub fn render_ansi(&self) -> String {
        self.render_ansi_with_options(&AnsiOptions::default())
    }

    /// Renders all relevant worksheets as CJK-aligned ANSI terminal tables using custom [`AnsiOptions`].
    pub fn render_ansi_with_options(&self, ansi_opts: &AnsiOptions) -> String {
        let visible = self.visible_sheets();
        if visible.is_empty() {
            return String::new();
        }

        let mut out = String::new();
        for (idx, sheet) in visible.iter().enumerate() {
            if idx > 0 {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
            }

            let safe_name = sanitize_inline_text(sheet.name());
            let badge_text = sheet.status_badge_text();
            let safe_badge = sanitize_inline_text(&badge_text);
            let raw_banner = format!("=== Sheet: {safe_name} [{safe_badge}] ===");
            let banner = if ansi_opts.max_total_width > 0
                && unicode_width_exceeds(&raw_banner, ansi_opts.max_total_width)
            {
                pad_or_truncate_visual(&raw_banner, ansi_opts.max_total_width)
                    .trim_end()
                    .to_string()
            } else {
                raw_banner
            };

            if ansi_opts.color {
                let code = match sheet.status() {
                    SheetStatus::Added => "\x1b[1;32m",
                    SheetStatus::Deleted => "\x1b[1;31m",
                    SheetStatus::Modified | SheetStatus::Renamed => "\x1b[1;33m",
                    SheetStatus::Unchanged | SheetStatus::Empty => "\x1b[1;36m",
                };
                out.push_str(code);
                out.push_str(&banner);
                out.push_str("\x1b[0m\n");
            } else {
                out.push_str(&banner);
                out.push('\n');
            }

            let body = sheet.report().render_ansi_with_options(ansi_opts);
            out.push_str(&body);
        }
        out
    }

    /// Renders an embeddable HTML fragment containing `<section class="sheetsense-sheet">` blocks.
    pub fn render_html_fragment(&self) -> String {
        self.render_html_fragment_with_options(&HtmlOptions::default())
    }

    /// Renders an embeddable HTML fragment using custom [`HtmlOptions`].
    pub fn render_html_fragment_with_options(&self, html_opts: &HtmlOptions) -> String {
        let visible = self.visible_sheets();
        let mut out = String::with_capacity(512);
        out.push_str("<div class=\"sheetsense-workbook\">\n");
        for sheet in visible {
            let safe_name = sanitize_inline_text(sheet.name());
            let badge_text = sheet.status_badge_text();
            let safe_badge = sanitize_inline_text(&badge_text);
            let escaped_name = escape_html(&safe_name);
            let escaped_badge = escape_html(&safe_badge);
            out.push_str("<section class=\"sheetsense-sheet\" data-sheet=\"");
            out.push_str(&escaped_name);
            out.push_str("\" data-status=\"");
            out.push_str(sheet.status().as_code());
            out.push_str("\" data-moved=\"");
            out.push_str(if sheet.is_moved() { "true" } else { "false" });
            out.push_str("\">\n<h2 class=\"ss-sheet-title\">");
            out.push_str(&escaped_name);
            out.push_str(" <span class=\"ss-badge\">");
            out.push_str(&escaped_badge);
            out.push_str("</span></h2>\n<div class=\"ss-table-wrap\">\n");
            out.push_str(&sheet.report().render_html_fragment_with_options(html_opts));
            out.push_str("\n</div>\n</section>\n");
        }
        out.push_str("</div>");
        out
    }

    /// Renders a complete standalone HTML5 document for the workbook diff.
    pub fn render_html_page(&self) -> String {
        self.render_html_page_with_options(&HtmlOptions::default())
    }

    /// Renders a complete standalone HTML5 document for the workbook diff with custom [`HtmlOptions`].
    pub fn render_html_page_with_options(&self, html_opts: &HtmlOptions) -> String {
        let safe_title = sanitize_inline_text(&html_opts.title);
        let escaped_title = escape_html(&safe_title);
        let fragment = self.render_html_fragment_with_options(html_opts);

        let mut page = String::with_capacity(fragment.len().saturating_add(2560));
        page.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
        page.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
        page.push_str("<title>");
        page.push_str(&escaped_title);
        page.push_str("</title>\n<style>\n");
        page.push_str(WORKBOOK_STANDALONE_CSS);
        page.push_str("</style>\n</head>\n<body>\n<main class=\"ss-container\">\n<header class=\"ss-page-header\">\n<h1>");
        page.push_str(&escaped_title);
        page.push_str("</h1>\n<div class=\"ss-summary\">");
        page.push_str(&format!(
            "<span class=\"ss-badge\">{} sheets ({} modified, ~{} renamed, {} moved, +{} added, -{} deleted)</span>",
            self.summary.total_sheets,
            self.summary.modified_sheets,
            self.summary.renamed_sheets,
            self.summary.moved_sheets,
            self.summary.added_sheets,
            self.summary.deleted_sheets,
        ));
        page.push_str("</div>\n</header>\n");
        page.push_str(&fragment);
        page.push_str("\n</main>\n</body>\n</html>\n");
        page
    }

    /// Renders all relevant worksheets as GitHub/GitLab GFM Markdown sections.
    pub fn render_markdown(&self) -> String {
        self.render_markdown_with_options(&MarkdownOptions::default())
    }

    /// Renders all relevant worksheets as GFM Markdown sections using custom [`MarkdownOptions`].
    pub fn render_markdown_with_options(&self, md_opts: &MarkdownOptions) -> String {
        let visible = self.visible_sheets();
        if visible.is_empty() {
            return "_Empty workbook (no differences)._\n".to_string();
        }

        let mut out = String::with_capacity(512);
        for (idx, sheet) in visible.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            let safe_name = sanitize_inline_text(sheet.name());
            let badge_text = sheet.status_badge_text();
            let safe_badge = sanitize_inline_text(&badge_text);
            out.push_str("### ");
            out.push_str(&escape_markdown_cell(&safe_name));
            out.push_str(" (");
            out.push_str(&escape_markdown_cell(&safe_badge));
            out.push_str(")\n\n");
            out.push_str(&sheet.report().render_markdown_with_options(md_opts));
        }
        out
    }

    /// Renders relevant worksheets in Daff-compatible Highlighter CSV format.
    pub fn render_highlighter_csv(&self) -> Result<String, SheetSenseError> {
        self.render_highlighter_delimited(b',')
    }

    /// Renders relevant worksheets in Daff-compatible Highlighter TSV format.
    pub fn render_highlighter_tsv(&self) -> Result<String, SheetSenseError> {
        self.render_highlighter_delimited(b'\t')
    }

    fn render_highlighter_delimited(&self, delimiter: u8) -> Result<String, SheetSenseError> {
        let visible = self.visible_sheets();
        if visible.is_empty() {
            return Ok(String::new());
        }

        if visible.len() == 1 && self.sheets.len() == 1 {
            return match delimiter {
                b'\t' => visible[0].report().render_highlighter_tsv(),
                _ => visible[0].report().render_highlighter_csv(),
            };
        }

        let mut out = String::new();
        for sheet in visible {
            let header_marker = DenseTable::new(vec![vec![
                "@@@".to_string(),
                sheet.name().to_string(),
                sheet.status_badge_text(),
            ]]);
            let marker_line = write_csv_string(&header_marker, delimiter)?;
            out.push_str(&marker_line);
            let sheet_csv = match delimiter {
                b'\t' => sheet.report().render_highlighter_tsv()?,
                _ => sheet.report().render_highlighter_csv()?,
            };
            out.push_str(&sheet_csv);
        }
        Ok(out)
    }

    /// Serializes all worksheet names, statuses, summaries, and [`StructuredDiff`]s to compact JSON.
    pub fn render_json(&self) -> Result<String, SheetSenseError> {
        #[cfg(feature = "serde")]
        {
            let payload = SerializedWorkbookDiff::from_report(self);
            serde_json::to_string(&payload)
                .map_err(|err| SheetSenseError::Render(RenderError::Json(err)))
        }
        #[cfg(not(feature = "serde"))]
        {
            self.render_json_fallback(false)
        }
    }

    /// Serializes all worksheet names, statuses, summaries, and [`StructuredDiff`]s to pretty-printed JSON.
    pub fn render_json_pretty(&self) -> Result<String, SheetSenseError> {
        #[cfg(feature = "serde")]
        {
            let payload = SerializedWorkbookDiff::from_report(self);
            serde_json::to_string_pretty(&payload)
                .map_err(|err| SheetSenseError::Render(RenderError::Json(err)))
        }
        #[cfg(not(feature = "serde"))]
        {
            self.render_json_fallback(true)
        }
    }

    #[cfg(not(feature = "serde"))]
    fn render_json_fallback(&self, pretty: bool) -> Result<String, SheetSenseError> {
        let mut parts = Vec::with_capacity(self.sheets.len());
        for sheet in &self.sheets {
            let diff_json = if pretty {
                sheet.report().render_json_pretty()?
            } else {
                sheet.report().render_json()?
            };
            let escaped_name = escape_json_str(sheet.name());
            let old_json = match sheet.old_name() {
                Some(o) => format!("\"{}\"", escape_json_str(o)),
                None => "null".to_string(),
            };
            let new_json = match sheet.new_name() {
                Some(n) => format!("\"{}\"", escape_json_str(n)),
                None => "null".to_string(),
            };
            if pretty {
                parts.push(format!(
                    "    {{\n      \"name\": \"{escaped_name}\",\n      \"old_name\": {old_json},\n      \"new_name\": {new_json},\n      \"status\": \"{}\",\n      \"is_moved\": {},\n      \"has_changes\": {},\n      \"diff\": {}\n    }}",
                    sheet.status().label(),
                    sheet.is_moved(),
                    sheet.has_changes(),
                    diff_json
                ));
            } else {
                parts.push(format!(
                    "{{\"name\":\"{escaped_name}\",\"old_name\":{old_json},\"new_name\":{new_json},\"status\":\"{}\",\"is_moved\":{},\"has_changes\":{},\"diff\":{diff_json}}}",
                    sheet.status().label(),
                    sheet.is_moved(),
                    sheet.has_changes(),
                ));
            }
        }
        if pretty {
            Ok(format!(
                "{{\n  \"has_changes\": {},\n  \"summary\": {{\n    \"total_sheets\": {},\n    \"unchanged_sheets\": {},\n    \"modified_sheets\": {},\n    \"renamed_sheets\": {},\n    \"moved_sheets\": {},\n    \"added_sheets\": {},\n    \"deleted_sheets\": {},\n    \"empty_sheets\": {}\n  }},\n  \"sheets\": [\n{}\n  ]\n}}",
                self.has_changes(),
                self.summary.total_sheets,
                self.summary.unchanged_sheets,
                self.summary.modified_sheets,
                self.summary.renamed_sheets,
                self.summary.moved_sheets,
                self.summary.added_sheets,
                self.summary.deleted_sheets,
                self.summary.empty_sheets,
                parts.join(",\n")
            ))
        } else {
            Ok(format!(
                "{{\"has_changes\":{},\"summary\":{{\"total_sheets\":{},\"unchanged_sheets\":{},\"modified_sheets\":{},\"renamed_sheets\":{},\"moved_sheets\":{},\"added_sheets\":{},\"deleted_sheets\":{},\"empty_sheets\":{}}},\"sheets\":[{}]}}",
                self.has_changes(),
                self.summary.total_sheets,
                self.summary.unchanged_sheets,
                self.summary.modified_sheets,
                self.summary.renamed_sheets,
                self.summary.moved_sheets,
                self.summary.added_sheets,
                self.summary.deleted_sheets,
                self.summary.empty_sheets,
                parts.join(",")
            ))
        }
    }
}

fn unicode_width_exceeds(s: &str, max_width: usize) -> bool {
    s.len() > max_width && pad_or_truncate_visual(s, max_width).ends_with('…')
        || s.chars().count() > max_width
}

#[cfg(not(feature = "serde"))]
fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct SerializedWorkbookDiff<'a> {
    has_changes: bool,
    summary: &'a WorkbookDiffSummary,
    sheets: Vec<SerializedSheetDiff<'a>>,
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct SerializedSheetDiff<'a> {
    name: &'a str,
    old_name: Option<&'a str>,
    new_name: Option<&'a str>,
    status: SheetStatus,
    is_moved: bool,
    has_changes: bool,
    diff: &'a StructuredDiff,
}

#[cfg(feature = "serde")]
impl<'a> SerializedWorkbookDiff<'a> {
    fn from_report(report: &'a WorkbookDiffReport) -> Self {
        let sheets = report
            .sheets
            .iter()
            .map(|s| SerializedSheetDiff {
                name: s.name(),
                old_name: s.old_name(),
                new_name: s.new_name(),
                status: s.status(),
                is_moved: s.is_moved(),
                has_changes: s.has_changes(),
                diff: s.structured_diff(),
            })
            .collect();
        Self {
            has_changes: report.has_changes(),
            summary: &report.summary,
            sheets,
        }
    }
}

struct SheetPairTask<'a> {
    name: String,
    old_sheet: Option<&'a WorkbookSheet>,
    new_sheet: Option<&'a WorkbookSheet>,
    is_renamed: bool,
    is_moved: bool,
    both_workbooks_present: bool,
    single_sheet_total: bool,
}

/// Validates `options` across paired/single worksheets and executes multi-sheet workbook diffing.
pub(crate) fn try_diff_workbooks(
    old_wb: Option<&WorkbookData>,
    new_wb: Option<&WorkbookData>,
    options: &CompareOptions,
) -> Result<WorkbookDiffReport, SheetSenseError> {
    crate::validate_sdk_options(options)?;

    let old_sheets: &[WorkbookSheet] = old_wb.map_or(&[], |wb| wb.sheets.as_slice());
    let new_sheets: &[WorkbookSheet] = new_wb.map_or(&[], |wb| wb.sheets.as_slice());

    if old_sheets.is_empty() && new_sheets.is_empty() {
        return Ok(WorkbookDiffReport::default());
    }

    let both_present = old_wb.is_some() && new_wb.is_some();
    let tasks = pair_workbook_sheets(old_sheets, new_sheets, both_present, options);

    // Validate explicit primary keys / epsilon against every non-empty worksheet pair before diffing.
    let empty_tbl = DenseTable::empty();
    for task in &tasks {
        let l_tbl = task.old_sheet.map_or(&empty_tbl, |s| &s.table);
        let r_tbl = task.new_sheet.map_or(&empty_tbl, |s| &s.table);
        if !l_tbl.is_effectively_empty() || !r_tbl.is_effectively_empty() {
            validate_options_for_tables(l_tbl, r_tbl, options)?;
        }
    }

    Ok(execute_sheet_tasks(tasks, options))
}

/// Aligns worksheet tabs across `old_wb` and `new_wb`, short-circuits empty sheets,
/// and diffs worksheets in parallel when the `rayon` feature is enabled.
pub(crate) fn diff_workbooks(
    old_wb: Option<&WorkbookData>,
    new_wb: Option<&WorkbookData>,
    options: &CompareOptions,
) -> WorkbookDiffReport {
    let old_sheets: &[WorkbookSheet] = old_wb.map_or(&[], |wb| wb.sheets.as_slice());
    let new_sheets: &[WorkbookSheet] = new_wb.map_or(&[], |wb| wb.sheets.as_slice());

    if old_sheets.is_empty() && new_sheets.is_empty() {
        return WorkbookDiffReport::default();
    }

    let both_present = old_wb.is_some() && new_wb.is_some();
    let tasks = pair_workbook_sheets(old_sheets, new_sheets, both_present, options);
    execute_sheet_tasks(tasks, options)
}

fn execute_sheet_tasks(
    tasks: Vec<SheetPairTask<'_>>,
    options: &CompareOptions,
) -> WorkbookDiffReport {
    #[cfg(feature = "rayon")]
    let reports: Vec<SheetDiffReport> = {
        use rayon::prelude::*;
        tasks
            .into_par_iter()
            .map(|task| diff_single_sheet_task(task, options))
            .collect()
    };

    #[cfg(not(feature = "rayon"))]
    let reports: Vec<SheetDiffReport> = tasks
        .into_iter()
        .map(|task| diff_single_sheet_task(task, options))
        .collect();

    WorkbookDiffReport::from_sheets(reports)
}

fn build_cell_multiset(
    table: &DenseTable,
    options: &CompareOptions,
) -> (HashMap<String, usize>, usize) {
    let mut freq: HashMap<String, usize> = HashMap::default();
    let mut total = 0usize;
    let h = table.height();
    let w = table.width();
    for r in 0..h {
        for c in 0..w {
            let raw = table.cell(c, r).unwrap_or("");
            let norm = normalize_cell(raw, options.ignore_whitespace, options.ignore_case);
            if norm.trim().is_empty() {
                continue;
            }
            *freq.entry(norm.into_owned()).or_insert(0) += 1;
            total += 1;
        }
    }
    (freq, total)
}

fn multiset_dice_similarity(
    a: &(HashMap<String, usize>, usize),
    b: &(HashMap<String, usize>, usize),
) -> f64 {
    if a.1 == 0 || b.1 == 0 {
        return 0.0;
    }
    let (smaller, larger) = if a.0.len() <= b.0.len() {
        (&a.0, &b.0)
    } else {
        (&b.0, &a.0)
    };
    let mut intersection = 0usize;
    for (k, &cnt_s) in smaller {
        if let Some(&cnt_l) = larger.get(k) {
            intersection += cnt_s.min(cnt_l);
        }
    }
    (2.0_f64 * (intersection as f64)) / ((a.1 + b.1) as f64)
}

fn pair_workbook_sheets<'a>(
    old_sheets: &'a [WorkbookSheet],
    new_sheets: &'a [WorkbookSheet],
    both_workbooks_present: bool,
    options: &CompareOptions,
) -> Vec<SheetPairTask<'a>> {
    let mut old_matched = vec![false; old_sheets.len()];
    let mut new_to_old: Vec<Option<(usize, bool)>> = vec![None; new_sheets.len()];

    // Step 1: Lock exact same-name worksheet pairs first.
    for (new_idx, new_sheet) in new_sheets.iter().enumerate() {
        let matched_old = old_sheets
            .iter()
            .enumerate()
            .find(|&(old_idx, old_sheet)| {
                !old_matched.get(old_idx).copied().unwrap_or(true)
                    && old_sheet.name == new_sheet.name
            })
            .map(|(old_idx, _)| old_idx);

        if let Some(old_idx) = matched_old {
            if let Some(slot) = old_matched.get_mut(old_idx) {
                *slot = true;
            }
            new_to_old[new_idx] = Some((old_idx, false));
        }
    }

    // Step 2: Deterministic content-similarity rename matching among remaining non-empty sheets.
    // Only pairs `(old_idx, new_idx)` that are strictly unique mutual best matches above `> 0.5`
    // are accepted; tied scores (e.g. Case 57) remain unpaired as deterministic Added + Deleted.
    let unmatched_old: Vec<usize> = (0..old_sheets.len())
        .filter(|&i| !old_matched[i] && !old_sheets[i].table.is_effectively_empty())
        .collect();
    let unmatched_new: Vec<usize> = (0..new_sheets.len())
        .filter(|&j| new_to_old[j].is_none() && !new_sheets[j].table.is_effectively_empty())
        .collect();

    if !unmatched_old.is_empty() && !unmatched_new.is_empty() {
        let old_multisets: Vec<(HashMap<String, usize>, usize)> = unmatched_old
            .iter()
            .map(|&i| build_cell_multiset(&old_sheets[i].table, options))
            .collect();
        let new_multisets: Vec<(HashMap<String, usize>, usize)> = unmatched_new
            .iter()
            .map(|&j| build_cell_multiset(&new_sheets[j].table, options))
            .collect();

        let n_o = unmatched_old.len();
        let n_n = unmatched_new.len();
        let mut scores = vec![0.0_f64; n_o * n_n];
        for io in 0..n_o {
            for jn in 0..n_n {
                scores[io * n_n + jn] =
                    multiset_dice_similarity(&old_multisets[io], &new_multisets[jn]);
            }
        }

        for io in 0..n_o {
            let mut best_jn = None;
            let mut best_score = 0.0_f64;
            let mut tied_on_old = false;
            for jn in 0..n_n {
                let s = scores[io * n_n + jn];
                if s > best_score + 1e-12 {
                    best_score = s;
                    best_jn = Some(jn);
                    tied_on_old = false;
                } else if (s - best_score).abs() <= 1e-12 && best_jn.is_some() {
                    tied_on_old = true;
                }
            }

            if tied_on_old || best_score <= SHEET_RENAME_SIMILARITY_THRESHOLD {
                continue;
            }
            let Some(jn) = best_jn else {
                continue;
            };

            // Check strict uniqueness from the new sheet's perspective as well.
            let mut unique_on_new = true;
            for other_io in 0..n_o {
                if other_io == io {
                    continue;
                }
                if scores[other_io * n_n + jn] + 1e-12 >= best_score {
                    unique_on_new = false;
                    break;
                }
            }
            if unique_on_new {
                let old_idx = unmatched_old[io];
                let new_idx = unmatched_new[jn];
                old_matched[old_idx] = true;
                new_to_old[new_idx] = Some((old_idx, true));
            }
        }
    }

    let mut right_units = Vec::with_capacity(new_sheets.len());
    let mut matched_pairs = Vec::new();
    let mut rename_pair_lookup: HashMap<(usize, usize), bool> = HashMap::default();

    for (new_idx, entry) in new_to_old.iter().copied().enumerate() {
        if let Some((old_idx, is_renamed)) = entry {
            matched_pairs.push((old_idx, new_idx));
            rename_pair_lookup.insert((old_idx, new_idx), is_renamed);
            right_units.push(Unit::matched(old_idx, new_idx));
        } else {
            right_units.push(Unit::inserted(new_idx));
        }
    }

    let moved_pair_flags = if options.ordered {
        detect_moved_pairs(&matched_pairs)
    } else {
        vec![false; matched_pairs.len()]
    };
    let mut pair_cursor = 0usize;
    let mut remotes = Vec::with_capacity(right_units.len());
    for unit in right_units {
        if unit.is_matched() {
            let is_moved = moved_pair_flags.get(pair_cursor).copied().unwrap_or(false);
            pair_cursor += 1;
            remotes.push((unit, is_moved));
        } else {
            remotes.push((unit, false));
        }
    }

    let locals: Vec<Unit> = old_matched
        .iter()
        .enumerate()
        .filter_map(|(old_idx, &matched)| (!matched).then_some(Unit::deleted(old_idx)))
        .collect();

    let (unified_units, unified_moved) = stationary_barrier_merge(&remotes, &locals);
    let single_sheet_total = unified_units.len() == 1;

    let mut tasks = Vec::with_capacity(unified_units.len());
    for (u_idx, unit) in unified_units.into_iter().enumerate() {
        let old_sheet = unit.left.and_then(|idx| old_sheets.get(idx));
        let new_sheet = unit.right.and_then(|idx| new_sheets.get(idx));
        let is_moved = unified_moved.get(u_idx).copied().unwrap_or(false);
        let is_renamed = unit
            .left
            .zip(unit.right)
            .and_then(|pair| rename_pair_lookup.get(&pair).copied())
            .unwrap_or(false);
        let name = new_sheet
            .or(old_sheet)
            .map_or_else(String::new, |s| s.name.clone());
        tasks.push(SheetPairTask {
            name,
            old_sheet,
            new_sheet,
            is_renamed,
            is_moved,
            both_workbooks_present,
            single_sheet_total,
        });
    }
    tasks
}

fn diff_single_sheet_task(task: SheetPairTask<'_>, options: &CompareOptions) -> SheetDiffReport {
    match (task.old_sheet, task.new_sheet) {
        (Some(old_s), Some(new_s)) => {
            let old_empty = old_s.table.is_effectively_empty();
            let new_empty = new_s.table.is_effectively_empty();
            if old_empty && new_empty && !task.is_renamed {
                return SheetDiffReport::new_with_meta(
                    task.name,
                    Some(old_s.name.clone()),
                    Some(new_s.name.clone()),
                    SheetStatus::Empty,
                    task.is_moved,
                    TableDiffReport::empty(options.clone()),
                );
            }
            let report = TableDiffReport::from_tables(&old_s.table, &new_s.table, options.clone());
            let status = if task.is_renamed {
                SheetStatus::Renamed
            } else if report.has_changes() {
                SheetStatus::Modified
            } else {
                SheetStatus::Unchanged
            };
            SheetDiffReport::new_with_meta(
                task.name,
                Some(old_s.name.clone()),
                Some(new_s.name.clone()),
                status,
                task.is_moved,
                report,
            )
        }
        (None, Some(new_s)) => {
            if new_s.table.is_effectively_empty()
                && !task.both_workbooks_present
                && !task.single_sheet_total
            {
                return SheetDiffReport::new_with_meta(
                    task.name,
                    None,
                    Some(new_s.name.clone()),
                    SheetStatus::Empty,
                    false,
                    TableDiffReport::empty(options.clone()),
                );
            }
            let empty = DenseTable::empty();
            let report = TableDiffReport::from_tables(&empty, &new_s.table, options.clone());
            SheetDiffReport::new_with_meta(
                task.name,
                None,
                Some(new_s.name.clone()),
                SheetStatus::Added,
                false,
                report,
            )
        }
        (Some(old_s), None) => {
            if old_s.table.is_effectively_empty()
                && !task.both_workbooks_present
                && !task.single_sheet_total
            {
                return SheetDiffReport::new_with_meta(
                    task.name,
                    Some(old_s.name.clone()),
                    None,
                    SheetStatus::Empty,
                    false,
                    TableDiffReport::empty(options.clone()),
                );
            }
            let empty = DenseTable::empty();
            let report = TableDiffReport::from_tables(&old_s.table, &empty, options.clone());
            SheetDiffReport::new_with_meta(
                task.name,
                Some(old_s.name.clone()),
                None,
                SheetStatus::Deleted,
                false,
                report,
            )
        }
        (None, None) => SheetDiffReport::new_with_meta(
            task.name,
            None,
            None,
            SheetStatus::Empty,
            false,
            TableDiffReport::empty(options.clone()),
        ),
    }
}

const WORKBOOK_STANDALONE_CSS: &str = r#":root {
  color-scheme: light;
  --ss-bg: #ffffff;
  --ss-fg: #1f2328;
  --ss-border: #d0d7de;
  --ss-header-bg: #f6f8fa;
  --ss-ins-row-bg: #e6ffec;
  --ss-del-row-bg: #ffebe9;
  --ss-mod-cell-bg: #fff8c5;
  --ss-ins-span-bg: #abf2bc;
  --ss-ins-span-fg: #116329;
  --ss-del-span-bg: #ff818266;
  --ss-del-span-fg: #82071e;
  --ss-muted-bg: #f6f8fa;
  --ss-muted-fg: #57606a;
}
* { box-sizing: border-box; }
body {
  margin: 0;
  padding: 24px;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif;
  font-size: 13px;
  line-height: 1.45;
  color: var(--ss-fg);
  background: var(--ss-bg);
}
.ss-container { max-width: 100%; }
.ss-page-header { margin-bottom: 16px; }
.ss-page-header h1 { margin: 0 0 8px 0; font-size: 18px; font-weight: 600; }
.ss-summary {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  font-size: 12px;
  color: var(--ss-muted-fg);
}
.ss-badge {
  padding: 2px 8px;
  border-radius: 999px;
  border: 1px solid var(--ss-border);
  background: var(--ss-header-bg);
  font-size: 12px;
  font-weight: 500;
}
.sheetsense-sheet { margin-bottom: 24px; }
.ss-sheet-title {
  margin: 0 0 8px 0;
  font-size: 15px;
  font-weight: 600;
  display: flex;
  align-items: center;
  gap: 8px;
}
.ss-table-wrap { overflow-x: auto; }
.sheetsense-diff {
  border-collapse: separate;
  border-spacing: 0;
  width: max-content;
  min-width: 100%;
  border-top: 1px solid var(--ss-border);
  border-left: 1px solid var(--ss-border);
  font-variant-numeric: tabular-nums;
}
.sheetsense-diff th,
.sheetsense-diff td {
  padding: 6px 10px;
  border-right: 1px solid var(--ss-border);
  border-bottom: 1px solid var(--ss-border);
  text-align: left;
  vertical-align: top;
  white-space: pre-wrap;
}
.sheetsense-diff thead th {
  position: sticky;
  top: 0;
  z-index: 2;
  background: var(--ss-header-bg);
  font-weight: 600;
}
.sheetsense-diff .ss-marker {
  font-family: ui-monospace, SFMono-Regular, SFMono, Menlo, Consolas, monospace;
  color: var(--ss-muted-fg);
  background: var(--ss-muted-bg);
  text-align: center;
  white-space: nowrap;
  width: 1%;
}
.sheetsense-diff tr.ss-schema-row th {
  font-family: ui-monospace, SFMono-Regular, SFMono, Menlo, Consolas, monospace;
  font-size: 12px;
}
.sheetsense-diff tr.ss-row-ins td { background: var(--ss-ins-row-bg); }
.sheetsense-diff tr.ss-row-del td { background: var(--ss-del-row-bg); text-decoration: line-through; }
.sheetsense-diff tr.ss-row-del td.ss-marker { text-decoration: none; }
.sheetsense-diff td.ss-cell-ins { background: var(--ss-ins-row-bg); }
.sheetsense-diff td.ss-cell-del { background: var(--ss-del-row-bg); text-decoration: line-through; }
.sheetsense-diff td.ss-cell-mod,
.sheetsense-diff th.ss-cell-mod { background: var(--ss-mod-cell-bg); }
.sheetsense-diff td.ss-cell-absent { background: var(--ss-muted-bg); }
.sheetsense-diff .ss-elided,
.sheetsense-diff tr.ss-row-elided td {
  color: var(--ss-muted-fg);
  background: var(--ss-muted-bg);
  font-style: italic;
}
.sheetsense-diff del {
  background: var(--ss-del-span-bg);
  color: var(--ss-del-span-fg);
  text-decoration: line-through;
  border-radius: 2px;
  padding: 0 1px;
}
.sheetsense-diff ins {
  background: var(--ss-ins-span-bg);
  color: var(--ss-ins-span-fg);
  text-decoration: none;
  font-weight: 600;
  border-radius: 2px;
  padding: 0 1px;
}
"#;
