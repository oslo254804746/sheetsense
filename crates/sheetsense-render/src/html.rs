//! HTML fragment and standalone page renderer with strict XSS escaping,
//! character-level `<del>`/`<ins>` inline diffing, and whitespace-only change visualization.

use sheetsense_core::{
    CellDiff, ColumnDiff, ColumnStatus, CompareOptions, DiffSummary, RowDiff, RowKind,
    StructuredDiff,
};
use similar::{ChangeTag, TextDiff};

use crate::folding::{compute_visible_cols, compute_visible_rows, VisibleItem};
use crate::highlighter::classify_meta_header_marker;

/// Configuration options controlling HTML diff rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlOptions {
    /// Document title rendered in `<title>` and page header for standalone HTML pages.
    pub title: String,
    /// Whether modified cells highlight fine-grained character-level `<del>` and `<ins>` spans.
    pub inline_diff: bool,
    /// Whether cells differing solely in whitespace render visible symbols (`␣`, `⇥`, `↵`).
    pub visualize_whitespace: bool,
}

impl Default for HtmlOptions {
    fn default() -> Self {
        Self {
            title: "SheetSense Diff Report".to_string(),
            inline_diff: true,
            visualize_whitespace: true,
        }
    }
}

/// Strictly escapes HTML special characters to prevent XSS injection, neutralizes Unicode Bidi
/// directional overrides (`[U+XXXX]`), and strips non-whitespace C0/C1 control characters.
///
/// Maps `&` -> `&amp;`, `<` -> `&lt;`, `>` -> `&gt;`, `"` -> `&quot;`, and `'` -> `&#39;`.
pub fn escape_html(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c if crate::ansi::is_bidi_control(c) => {
                escaped.push_str(&format!("[U+{:04X}]", c as u32));
            }
            c if c.is_control() && !matches!(c, '\n' | '\r' | '\t') => {}
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Renders an embeddable `<table class="sheetsense-diff">...</table>` HTML fragment
/// using [`HtmlOptions::default()`].
pub fn render_html_fragment(diff: &StructuredDiff, options: &CompareOptions) -> String {
    render_html_fragment_with_options(diff, options, &HtmlOptions::default())
}

/// Renders an embeddable `<table class="sheetsense-diff">...</table>` HTML fragment
/// with custom [`HtmlOptions`].
pub fn render_html_fragment_with_options(
    diff: &StructuredDiff,
    options: &CompareOptions,
    html_opts: &HtmlOptions,
) -> String {
    let visible_cols = compute_visible_cols(diff, options);
    let visible_rows = compute_visible_rows(diff, options);

    let mut out = String::with_capacity(512);
    out.push_str("<table class=\"sheetsense-diff\">\n<thead>\n");

    if !visible_cols.is_empty() {
        let has_schema_changes = diff.columns.iter().any(ColumnDiff::has_schema_change);
        if has_schema_changes {
            render_schema_row(&mut out, diff, &visible_cols);
        }

        for vis_row in &visible_rows {
            if let VisibleItem::Index(r_idx) = *vis_row {
                if let Some(row) = diff.rows.get(r_idx) {
                    if row.kind == RowKind::Header {
                        render_header_row(&mut out, diff, row, r_idx, &visible_cols, html_opts);
                    }
                }
            }
        }
    }

    out.push_str("</thead>\n<tbody>\n");

    if !visible_cols.is_empty() {
        for vis_row in &visible_rows {
            match *vis_row {
                VisibleItem::Index(r_idx) => {
                    if let Some(row) = diff.rows.get(r_idx) {
                        if row.kind != RowKind::Header {
                            render_data_row(&mut out, row, &visible_cols, html_opts);
                        }
                    }
                }
                VisibleItem::Elided { skipped } => {
                    render_elided_row(&mut out, skipped, &visible_cols);
                }
            }
        }
    }

    out.push_str("</tbody>\n</table>");
    out
}

/// Renders a complete standalone HTML5 document with modern CSS styling and sticky headers
/// using [`HtmlOptions::default()`].
pub fn render_html_page(diff: &StructuredDiff, options: &CompareOptions) -> String {
    render_html_page_with_options(diff, options, &HtmlOptions::default())
}

/// Renders a complete standalone HTML5 document with modern CSS styling and sticky headers
/// using custom [`HtmlOptions`].
pub fn render_html_page_with_options(
    diff: &StructuredDiff,
    options: &CompareOptions,
    html_opts: &HtmlOptions,
) -> String {
    let safe_title = crate::ansi::sanitize_inline_text(&html_opts.title);
    let escaped_title = escape_html(&safe_title);
    let fragment = render_html_fragment_with_options(diff, options, html_opts);

    let mut page = String::with_capacity(fragment.len().saturating_add(2048));
    page.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    page.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    page.push_str("<title>");
    page.push_str(&escaped_title);
    page.push_str("</title>\n<style>\n");
    page.push_str(STANDALONE_CSS);
    page.push_str("</style>\n</head>\n<body>\n<main class=\"ss-container\">\n<header class=\"ss-page-header\">\n<h1>");
    page.push_str(&escaped_title);
    page.push_str("</h1>\n");
    render_summary_bar(&mut page, &diff.summary);
    page.push_str("</header>\n<div class=\"ss-table-wrap\">\n");
    page.push_str(&fragment);
    page.push_str("\n</div>\n</main>\n</body>\n</html>\n");
    page
}

const STANDALONE_CSS: &str = r#":root {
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
}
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

fn render_summary_bar(out: &mut String, summary: &DiffSummary) {
    out.push_str("<div class=\"ss-summary\">");
    out.push_str(&format!(
        "<span class=\"ss-badge\">+{} inserted rows</span>",
        summary.inserted_rows
    ));
    out.push_str(&format!(
        "<span class=\"ss-badge\">-{} deleted rows</span>",
        summary.deleted_rows
    ));
    out.push_str(&format!(
        "<span class=\"ss-badge\">~{} modified rows ({} cells)</span>",
        summary.modified_rows, summary.modified_cells
    ));
    if summary.moved_rows > 0 {
        out.push_str(&format!(
            "<span class=\"ss-badge\">{} moved rows</span>",
            summary.moved_rows
        ));
    }
    if summary.inserted_cols > 0
        || summary.deleted_cols > 0
        || summary.renamed_cols > 0
        || summary.moved_cols > 0
    {
        out.push_str(&format!(
            "<span class=\"ss-badge\">cols: +{} / -{} / ~{} renamed / {} moved</span>",
            summary.inserted_cols, summary.deleted_cols, summary.renamed_cols, summary.moved_cols
        ));
    }
    out.push_str("</div>\n");
}

fn render_schema_row(out: &mut String, diff: &StructuredDiff, visible_cols: &[VisibleItem]) {
    out.push_str("<tr class=\"ss-schema-row\"><th class=\"ss-marker\">!</th>");
    for vis_col in visible_cols {
        match *vis_col {
            VisibleItem::Elided { .. } => {
                out.push_str("<th class=\"ss-elided\">...</th>");
            }
            VisibleItem::Index(c_idx) => {
                if let Some(col) = diff.columns.get(c_idx) {
                    let (class_name, raw_label) = match col.status {
                        ColumnStatus::Inserted => ("ss-col-ins", "+++".to_string()),
                        ColumnStatus::Deleted => ("ss-col-del", "---".to_string()),
                        ColumnStatus::Renamed => {
                            let old = col.old_name.as_deref().unwrap_or("");
                            if col.is_moved {
                                ("ss-col-ren ss-col-moved", format!(":({old})"))
                            } else {
                                ("ss-col-ren", format!("({old})"))
                            }
                        }
                        ColumnStatus::Unchanged => {
                            if col.is_moved {
                                ("ss-col-moved", ":".to_string())
                            } else {
                                ("ss-col-unchanged", String::new())
                            }
                        }
                    };
                    out.push_str("<th class=\"");
                    out.push_str(class_name);
                    out.push_str("\">");
                    out.push_str(&escape_html(&raw_label));
                    out.push_str("</th>");
                } else {
                    out.push_str("<th></th>");
                }
            }
        }
    }
    out.push_str("</tr>\n");
}

fn render_header_row(
    out: &mut String,
    diff: &StructuredDiff,
    row: &RowDiff,
    r_idx: usize,
    visible_cols: &[VisibleItem],
    html_opts: &HtmlOptions,
) {
    let row_class = match (row.unit.left, row.unit.right) {
        (None, Some(_)) => "ss-header-row ss-row-ins",
        (Some(_), None) => "ss-header-row ss-row-del",
        _ => "ss-header-row",
    };
    let is_key_row = match diff.key_row_index {
        Some(kr) => kr == r_idx,
        None => true,
    };
    let hdr_marker = if is_key_row {
        "@@".to_string()
    } else {
        classify_meta_header_marker(row, "->")
    };
    out.push_str("<tr class=\"");
    out.push_str(row_class);
    out.push_str("\"><th class=\"ss-marker\">");
    out.push_str(&escape_html(&hdr_marker));
    out.push_str("</th>");

    for vis_col in visible_cols {
        match *vis_col {
            VisibleItem::Elided { .. } => {
                out.push_str("<th class=\"ss-elided\">...</th>");
            }
            VisibleItem::Index(c_idx) => {
                let cell = row.cells.get(c_idx).unwrap_or(&CellDiff::Absent);
                let col_is_renamed = diff
                    .columns
                    .get(c_idx)
                    .is_some_and(|c| c.status == ColumnStatus::Renamed);

                // On the primary key header row, a renamed column already displays `(old_name)`
                // in the `!` schema row directly above, while secondary frozen header rows
                // render full modified diffs. Both paths strictly HTML-escape all text.
                if is_key_row && col_is_renamed {
                    if let CellDiff::Modified { new, .. } = cell {
                        out.push_str("<th class=\"ss-col-ren\">");
                        out.push_str(&escape_html(new));
                        out.push_str("</th>");
                        continue;
                    }
                }

                let (cell_class, inner_html) = render_cell_html(cell, html_opts);
                out.push_str("<th class=\"");
                out.push_str(cell_class);
                out.push_str("\">");
                out.push_str(&inner_html);
                out.push_str("</th>");
            }
        }
    }
    out.push_str("</tr>\n");
}

fn render_data_row(
    out: &mut String,
    row: &RowDiff,
    visible_cols: &[VisibleItem],
    html_opts: &HtmlOptions,
) {
    let (row_class, raw_marker) = match (row.kind, row.is_moved) {
        (RowKind::Inserted, _) => ("ss-row-ins", "+++"),
        (RowKind::Deleted, _) => ("ss-row-del", "---"),
        (RowKind::Modified, true) => ("ss-row-mod ss-row-moved", ":->"),
        (RowKind::Modified, false) => ("ss-row-mod", "->"),
        (RowKind::Unchanged | RowKind::Header, true) => ("ss-row-unchanged ss-row-moved", ":"),
        (RowKind::Unchanged | RowKind::Header, false) => {
            if row.cells.iter().any(|c| matches!(c, CellDiff::Inserted(_))) {
                ("ss-row-unchanged ss-row-col-ins", "+")
            } else {
                ("ss-row-unchanged", "")
            }
        }
    };

    out.push_str("<tr class=\"");
    out.push_str(row_class);
    out.push_str("\"><td class=\"ss-marker\">");
    out.push_str(&escape_html(raw_marker));
    out.push_str("</td>");

    for vis_col in visible_cols {
        match *vis_col {
            VisibleItem::Elided { .. } => {
                out.push_str("<td class=\"ss-elided\">...</td>");
            }
            VisibleItem::Index(c_idx) => {
                let cell = row.cells.get(c_idx).unwrap_or(&CellDiff::Absent);
                let (cell_class, inner_html) = render_cell_html(cell, html_opts);
                out.push_str("<td class=\"");
                out.push_str(cell_class);
                out.push_str("\">");
                out.push_str(&inner_html);
                out.push_str("</td>");
            }
        }
    }

    out.push_str("</tr>\n");
}

fn render_elided_row(out: &mut String, skipped: usize, visible_cols: &[VisibleItem]) {
    out.push_str(&format!(
        "<tr class=\"ss-row-elided\" data-skipped=\"{skipped}\"><td class=\"ss-marker\">...</td>"
    ));
    for _ in visible_cols {
        out.push_str("<td class=\"ss-elided\">...</td>");
    }
    out.push_str("</tr>\n");
}

fn render_cell_html(cell: &CellDiff, html_opts: &HtmlOptions) -> (&'static str, String) {
    match cell {
        CellDiff::Unchanged(val) => ("ss-cell-unchanged", escape_html(val)),
        CellDiff::Inserted(val) => ("ss-cell-ins", escape_html(val)),
        CellDiff::Deleted(val) => ("ss-cell-del", escape_html(val)),
        CellDiff::Absent => ("ss-cell-absent", String::new()),
        CellDiff::Modified { old, new } => {
            let ws_only = html_opts.visualize_whitespace && is_whitespace_only_diff(old, new);
            let (old_disp, new_disp) = if ws_only {
                (
                    visualize_whitespace_chars(old),
                    visualize_whitespace_chars(new),
                )
            } else {
                (old.clone(), new.clone())
            };

            let inner = if html_opts.inline_diff {
                render_inline_char_diff(&old_disp, &new_disp)
            } else {
                render_whole_cell_diff(&old_disp, &new_disp)
            };

            let class_name = if ws_only {
                "ss-cell-mod ss-ws-diff"
            } else {
                "ss-cell-mod"
            };
            (class_name, inner)
        }
    }
}

#[inline]
fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn is_whitespace_only_diff(old: &str, new: &str) -> bool {
    old != new
        && old
            .chars()
            .filter(|c| !c.is_whitespace() && !is_invisible_format_char(*c))
            .eq(new
                .chars()
                .filter(|c| !c.is_whitespace() && !is_invisible_format_char(*c)))
}

fn visualize_whitespace_chars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().saturating_add(4));
    for ch in raw.chars() {
        match ch {
            ' ' => out.push('\u{2423}'),
            '\t' => out.push('\u{21e5}'),
            '\r' => out.push('\u{240d}'),
            '\n' => out.push_str("\u{21b5}\n"),
            '\u{00a0}' => out.push('\u{237d}'),
            '\u{3000}' => out.push('\u{2b1a}'),
            c if c.is_whitespace() || is_invisible_format_char(c) => {
                out.push_str(&format!("[U+{:04X}]", c as u32));
            }
            _ => out.push(ch),
        }
    }
    out
}

fn render_inline_char_diff(old: &str, new: &str) -> String {
    let diff = TextDiff::from_chars(old, new);
    let mut out = String::with_capacity(old.len().saturating_add(new.len()).saturating_add(16));
    let mut active_tag: Option<ChangeTag> = None;
    let mut chunk = String::new();

    for change in diff.iter_all_changes() {
        let tag = change.tag();
        if active_tag != Some(tag) {
            flush_diff_chunk(&mut out, active_tag, &mut chunk);
            active_tag = Some(tag);
        }
        chunk.push_str(change.value());
    }
    flush_diff_chunk(&mut out, active_tag, &mut chunk);
    out
}

fn flush_diff_chunk(out: &mut String, tag: Option<ChangeTag>, chunk: &mut String) {
    if chunk.is_empty() {
        return;
    }
    let escaped = escape_html(chunk);
    match tag {
        Some(ChangeTag::Delete) => {
            out.push_str("<del>");
            out.push_str(&escaped);
            out.push_str("</del>");
        }
        Some(ChangeTag::Insert) => {
            out.push_str("<ins>");
            out.push_str(&escaped);
            out.push_str("</ins>");
        }
        Some(ChangeTag::Equal) | None => {
            out.push_str(&escaped);
        }
    }
    chunk.clear();
}

fn render_whole_cell_diff(old: &str, new: &str) -> String {
    match (old.is_empty(), new.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("<ins>{}</ins>", escape_html(new)),
        (false, true) => format!("<del>{}</del>", escape_html(old)),
        (false, false) => format!(
            "<del>{}</del><span class=\"ss-arrow\"> \u{2192} </span><ins>{}</ins>",
            escape_html(old),
            escape_html(new)
        ),
    }
}

#[cfg(test)]
mod tests {
    use sheetsense_core::{compare_tables, CompareOptions, DenseTable};

    use super::*;

    fn make_table(rows: &[&[&str]]) -> DenseTable {
        DenseTable::new(
            rows.iter()
                .map(|r| r.iter().map(|s| (*s).to_string()).collect())
                .collect(),
        )
    }

    #[test]
    fn escape_html_escapes_all_five_special_chars() {
        let raw = "<script>alert(\"xss\" & 'pwn')</script>";
        assert_eq!(
            escape_html(raw),
            "&lt;script&gt;alert(&quot;xss&quot; &amp; &#39;pwn&#39;)&lt;/script&gt;"
        );
    }

    #[test]
    fn xss_injection_neutralized_across_title_headers_unchanged_and_modified_cells() {
        let payload = "<script>alert(\"xss\")</script>";
        let left = make_table(&[
            &["id", payload, "bio", "<img src=x onerror=alert('old')>"],
            &["1", payload, "safe <script>old('x')</script>", "col_old"],
            &["2", "deleted <script>row</script>", "bye", "d"],
        ]);
        let right = make_table(&[
            &["id", payload, "bio", "<img src=x onerror=alert('new')>"],
            &["1", payload, "safe <script>new(\"y\")</script>", "col_new"],
            &["3", "added <script>row</script>", "hi", "a"],
        ]);

        let opts = CompareOptions {
            show_unchanged_rows: true,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;

        let html_opts = HtmlOptions {
            title: format!("Report {payload}"),
            inline_diff: true,
            visualize_whitespace: true,
        };
        let page = render_html_page_with_options(&diff, &opts, &html_opts);

        assert!(!page.contains("<script>"));
        assert!(!page.contains("</script>"));
        assert!(!page.contains("<img "));
        assert!(page.contains("&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"));
        assert!(page.contains("&lt;img src=x onerror=alert(&#39;"));
        assert!(page.contains(
            "safe &lt;script&gt;<del>old</del><ins>new</ins>(<del>&#39;x&#39;</del><ins>&quot;y&quot;</ins>)&lt;/script&gt;"
        ));
    }

    #[test]
    fn inline_diff_coalesces_consecutive_deletes_and_inserts() {
        let left = make_table(&[&["id", "val"], &["1", "abc"]]);
        let right = make_table(&[&["id", "val"], &["1", "axyd"]]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let fragment = render_html_fragment(&diff, &opts);
        assert!(
            fragment.contains("a<del>bc</del><ins>xyd</ins>"),
            "expected coalesced inline diff in fragment: {fragment}"
        );
    }

    #[test]
    fn whitespace_only_diff_visualizes_spaces_tabs_and_newlines() {
        let left = make_table(&[
            &["id", "text", "multiline"],
            &["1", "hello world", "line1\nline2"],
        ]);
        let right = make_table(&[
            &["id", "text", "multiline"],
            &["1", "hello  world\t", "line1\n\nline2"],
        ]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let fragment = render_html_fragment(&diff, &opts);
        assert!(
            fragment.contains('\u{2423}'),
            "expected open-box space symbol in fragment: {fragment}"
        );
        assert!(
            fragment.contains("<ins>\u{2423}</ins>") || fragment.contains("\u{2423}<ins>"),
            "expected visible space diff in fragment: {fragment}"
        );
        assert!(
            fragment.contains('\u{21e5}'),
            "expected visible tab symbol in fragment: {fragment}"
        );
        assert!(
            fragment.contains('\u{21b5}'),
            "expected visible newline symbol in fragment: {fragment}"
        );
    }

    #[test]
    fn standalone_page_includes_doctype_and_sticky_header_css() {
        let left = make_table(&[&["id", "name"], &["1", "Alice"]]);
        let right = make_table(&[&["id", "name", "role"], &["1", "Alicia", "eng"]]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let page = render_html_page(&diff, &opts);
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(page.contains("position: sticky;"));
        assert!(page.contains("top: 0;"));
        assert!(page.contains("<tr class=\"ss-schema-row\"><th class=\"ss-marker\">!</th>"));
        assert!(page.contains("<th class=\"ss-marker\">@@</th>"));
    }

    #[test]
    fn empty_tables_render_valid_html_fragment() {
        let empty = DenseTable::empty();
        let opts = CompareOptions::default();
        let diff = compare_tables(&empty, &empty, &opts).structured;

        let fragment = render_html_fragment(&diff, &opts);
        assert_eq!(
            fragment,
            "<table class=\"sheetsense-diff\">\n<thead>\n</thead>\n<tbody>\n</tbody>\n</table>"
        );
    }

    #[test]
    fn test_n16a_zero_width_and_bidi_format_chars_symbolized_in_html_diffs() {
        let left = make_table(&[
            &["id", "v"],
            &["zwsp", "ab"],
            &["zwnj", "ab"],
            &["zwj", "ab"],
            &["wj", "ab"],
            &["bom", "id1"],
            &["shy", "ab"],
            &["rlo", "abc"],
            &["lri", "abc"],
            &["alm", "abc"],
            &["lrm", "abc"],
            &["rlm", "abc"],
            &["emoji", "👩‍💻"],
        ]);
        let right = make_table(&[
            &["id", "v"],
            &["zwsp", "a\u{200B}b"],
            &["zwnj", "a\u{200C}b"],
            &["zwj", "a\u{200D}b"],
            &["wj", "a\u{2060}b"],
            &["bom", "\u{FEFF}id1"],
            &["shy", "a\u{00AD}b"],
            &["rlo", "a\u{202E}bc"],
            &["lri", "a\u{2066}bc"],
            &["alm", "a\u{061C}bc"],
            &["lrm", "a\u{200E}bc"],
            &["rlm", "a\u{200F}bc"],
            &["emoji", "🧑‍🔬"],
        ]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        for inline in [true, false] {
            let html = render_html_fragment_with_options(
                &diff,
                &opts,
                &HtmlOptions {
                    inline_diff: inline,
                    visualize_whitespace: true,
                    ..HtmlOptions::default()
                },
            );
            for expected in [
                "[U+200B]", "[U+200C]", "[U+200D]", "[U+2060]", "[U+FEFF]", "[U+00AD]", "[U+202E]",
                "[U+2066]", "[U+061C]", "[U+200E]", "[U+200F]",
            ] {
                assert!(
                    html.contains(expected),
                    "expected visible codepoint {expected} in HTML (inline={inline}):\n{html}"
                );
            }
            // Genuine visible emoji change must NOT be tagged as whitespace-only or mangled into `[U+200D]`.
            let emoji_row = html
                .lines()
                .find(|l| l.contains(">emoji<"))
                .expect("emoji row present");
            assert!(
                !emoji_row.contains("[U+200D]") && !emoji_row.contains("ss-ws-diff"),
                "genuine emoji diff should remain intact (inline={inline}):\n{emoji_row}"
            );
        }
    }
}
