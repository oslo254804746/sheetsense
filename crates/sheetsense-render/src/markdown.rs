//! GitHub / GitLab PR & MR comment-friendly GFM Markdown pipe table renderer.

use sheetsense_core::{
    CellDiff, ColumnDiff, ColumnStatus, CompareOptions, DiffSummary, RowDiff, RowKind,
    StructuredDiff,
};

use crate::folding::{
    compute_collision_free_arrow, compute_visible_cols, compute_visible_rows, VisibleItem,
};
use crate::highlighter::classify_meta_header_marker;

/// Configuration options controlling Markdown diff rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MarkdownOptions {
    /// Whether to prepend a concise statistical summary line above the Markdown table.
    pub include_summary: bool,
}

/// Escapes special characters so literal cell text never breaks a GFM pipe table or triggers
/// unintended HTML tags, entities, links, or inline emphasis (`P2-03`).
///
/// - Escapes `\` -> `\\`, `|` -> `\|`, `` ` `` -> `` \` ``, `*` -> `\*`, `_` -> `\_`,
///   `~` -> `\~`, `[` -> `\[`, `]` -> `\]`.
/// - Escapes `&` -> `&amp;` and `<` -> `&lt;` so literal tags (`<b>`) and entities (`&copy;`)
///   render verbatim while preserving readable inline arrows (`Lv1->Lv2`) and renderer `<br>` tags.
/// - Normalizes `\r\n`, `\r`, and `\n` to `<br>`.
pub fn escape_markdown_cell(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '`' => out.push_str("\\`"),
            '*' => out.push_str("\\*"),
            '_' => out.push_str("\\_"),
            '~' => out.push_str("\\~"),
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("<br>");
            }
            '\n' => out.push_str("<br>"),
            c if crate::ansi::is_bidi_control(c) => {
                out.push_str(&format!("[U+{:04X}]", c as u32));
            }
            c if c.is_control() && c != '\t' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Renders a GFM Markdown diff table using [`MarkdownOptions::default()`].
pub fn render_markdown(diff: &StructuredDiff, options: &CompareOptions) -> String {
    render_markdown_with_options(diff, options, &MarkdownOptions::default())
}

/// Renders a GFM Markdown diff table using custom [`MarkdownOptions`].
pub fn render_markdown_with_options(
    diff: &StructuredDiff,
    options: &CompareOptions,
    md_opts: &MarkdownOptions,
) -> String {
    let mut out = String::with_capacity(256);

    if md_opts.include_summary {
        render_summary_line(&mut out, &diff.summary);
    }

    let visible_cols = compute_visible_cols(diff, options);
    if diff.is_empty() || diff.columns.is_empty() || visible_cols.is_empty() {
        out.push_str("_Empty table (no differences)._\n");
        return out;
    }

    let visible_rows = compute_visible_rows(diff, options);
    let arrow = compute_collision_free_arrow(diff);

    // 1. Primary GFM header row: `| Δ | col1 | ... |`
    out.push_str("| \u{0394} |");
    for vis_col in &visible_cols {
        out.push(' ');
        match *vis_col {
            VisibleItem::Elided { .. } => out.push_str("..."),
            VisibleItem::Index(c_idx) => {
                if let Some(col) = diff.columns.get(c_idx) {
                    match col.display_name() {
                        Some(name) => out.push_str(&escape_markdown_cell(name)),
                        None => out.push_str(&escape_markdown_cell(&format!(
                            "col_{}",
                            c_idx.saturating_add(1)
                        ))),
                    }
                }
            }
        }
        out.push_str(" |");
    }
    out.push('\n');

    // 2. GFM alignment separator row: `| :--- | :--- | ... |`
    out.push_str("| :--- |");
    for _ in &visible_cols {
        out.push_str(" :--- |");
    }
    out.push('\n');

    // 3. Optional `!` column schema row when columns were inserted, deleted, renamed, or moved.
    if diff.columns.iter().any(ColumnDiff::has_schema_change) {
        render_schema_row(&mut out, diff, &visible_cols);
    }

    // 4. Additional frozen header rows (for multi-row headers) and visible data / elided rows.
    for vis_row in &visible_rows {
        match *vis_row {
            VisibleItem::Index(r_idx) => {
                if diff.key_row_index == Some(r_idx) {
                    continue;
                }
                if let Some(row) = diff.rows.get(r_idx) {
                    render_row(&mut out, row, &visible_cols, &arrow);
                }
            }
            VisibleItem::Elided { .. } => {
                render_elided_row(&mut out, &visible_cols);
            }
        }
    }

    out
}

fn render_summary_line(out: &mut String, summary: &DiffSummary) {
    if !summary.has_changes() {
        out.push_str(&format!(
            "**Summary:** No differences ({} unchanged rows, {} unchanged columns).\n\n",
            summary.unchanged_rows, summary.unchanged_cols
        ));
        return;
    }

    out.push_str(&format!(
        "**Summary:** +{} inserted rows, -{} deleted rows, ~{} modified rows ({} modified cells), {} moved rows | columns: +{} inserted, -{} deleted, ~{} renamed, {} moved\n\n",
        summary.inserted_rows,
        summary.deleted_rows,
        summary.modified_rows,
        summary.modified_cells,
        summary.moved_rows,
        summary.inserted_cols,
        summary.deleted_cols,
        summary.renamed_cols,
        summary.moved_cols
    ));
}

fn render_schema_row(out: &mut String, diff: &StructuredDiff, visible_cols: &[VisibleItem]) {
    out.push_str("| ! |");
    for vis_col in visible_cols {
        out.push(' ');
        match *vis_col {
            VisibleItem::Elided { .. } => out.push_str("..."),
            VisibleItem::Index(c_idx) => {
                if let Some(col) = diff.columns.get(c_idx) {
                    match col.status {
                        ColumnStatus::Inserted => out.push_str("+++"),
                        ColumnStatus::Deleted => out.push_str("---"),
                        ColumnStatus::Renamed => {
                            let old = escape_markdown_cell(col.old_name.as_deref().unwrap_or(""));
                            if col.is_moved {
                                out.push_str(&format!(":({old})"));
                            } else {
                                out.push_str(&format!("({old})"));
                            }
                        }
                        ColumnStatus::Unchanged => {
                            if col.is_moved {
                                out.push(':');
                            }
                        }
                    }
                }
            }
        }
        out.push_str(" |");
    }
    out.push('\n');
}

fn render_row(out: &mut String, row: &RowDiff, visible_cols: &[VisibleItem], arrow: &str) {
    let marker = match (row.kind, row.is_moved) {
        (RowKind::Header, _) => classify_meta_header_marker(row, arrow),
        (RowKind::Inserted, _) => "+++".to_string(),
        (RowKind::Deleted, _) => "---".to_string(),
        (RowKind::Modified, true) => format!(":{arrow}"),
        (RowKind::Modified, false) => arrow.to_string(),
        (RowKind::Unchanged, true) => ":".to_string(),
        (RowKind::Unchanged, false) => {
            if row.cells.iter().any(|c| matches!(c, CellDiff::Inserted(_))) {
                "+".to_string()
            } else {
                String::new()
            }
        }
    };

    out.push_str("| ");
    out.push_str(&marker);
    out.push_str(" |");

    for vis_col in visible_cols {
        out.push(' ');
        match *vis_col {
            VisibleItem::Elided { .. } => out.push_str("..."),
            VisibleItem::Index(c_idx) => {
                let cell = row.cells.get(c_idx).unwrap_or(&CellDiff::Absent);
                out.push_str(&format_cell_markdown(cell, arrow));
            }
        }
        out.push_str(" |");
    }
    out.push('\n');
}

fn render_elided_row(out: &mut String, visible_cols: &[VisibleItem]) {
    out.push_str("| ... |");
    for _ in visible_cols {
        out.push_str(" ... |");
    }
    out.push('\n');
}

fn format_cell_markdown(cell: &CellDiff, arrow: &str) -> String {
    match cell {
        CellDiff::Unchanged(val) | CellDiff::Inserted(val) | CellDiff::Deleted(val) => {
            escape_markdown_cell(val)
        }
        CellDiff::Absent => String::new(),
        CellDiff::Modified { old, new } => {
            let old_esc = escape_markdown_cell(old);
            let new_esc = escape_markdown_cell(new);
            match (old_esc.is_empty(), new_esc.is_empty()) {
                (true, true) => arrow.to_string(),
                (true, false) => format!("{arrow} {new_esc}"),
                (false, true) => format!("{old_esc} {arrow}"),
                (false, false) => format!("{old_esc} {arrow} {new_esc}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sheetsense_core::{compare_tables, CompareOptions, DenseTable, HeaderMode};

    use super::*;

    fn make_table(rows: &[&[&str]]) -> DenseTable {
        DenseTable::new(
            rows.iter()
                .map(|r| r.iter().map(|s| (*s).to_string()).collect())
                .collect(),
        )
    }

    #[test]
    fn escape_markdown_cell_handles_pipes_backslashes_newlines_html_entities_and_emphasis() {
        assert_eq!(
            escape_markdown_cell("a | b\\c\r\nd\ne\rf\\"),
            "a \\| b\\\\c<br>d<br>e<br>f\\\\"
        );
        let rich = escape_markdown_cell("<b>hi</b> &copy; [x](y) *em* _u_ `code` ~del~");
        assert!(!rich.contains("<b>"));
        assert!(!rich.contains("</b>"));
        assert!(!rich.contains("&copy;"));
        assert!(rich.contains("&lt;b>hi&lt;/b>"));
        assert!(rich.contains("&amp;copy;"));
        assert!(rich.contains("\\[x\\](y)"));
        assert!(rich.contains("\\*em\\*"));
        assert!(rich.contains("\\_u\\_"));
        assert!(rich.contains("\\`code\\`"));
    }

    #[test]
    fn markdown_table_escapes_pipes_and_multiline_cells_without_breaking_columns() {
        let left = make_table(&[&["id", "note | raw"], &["1", "first|part\nsecond"]]);
        let right = make_table(&[&["id", "note | raw"], &["1", "first|part\r\nthird\\"]]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let md = render_markdown(&diff, &opts);
        assert!(md.contains("| \u{0394} | id | note \\| raw |"));
        assert!(md.contains("first\\|part<br>second -> first\\|part<br>third\\\\"));

        for line in md.lines() {
            let unescaped_pipes = count_unescaped_pipes(line);
            assert_eq!(
                unescaped_pipes, 4,
                "broken GFM row pipe count in line: {line}"
            );
        }
    }

    fn count_unescaped_pipes(line: &str) -> usize {
        let mut count = 0usize;
        let mut escaped = false;
        for ch in line.chars() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '|' {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn dynamic_arrow_upgrades_when_cells_contain_arrows() {
        let left = make_table(&[
            &["id", "progression", "unchanged_col"],
            &["1", "Lv1->Lv2", "keep->as->is"],
        ]);
        let right = make_table(&[
            &["id", "progression", "unchanged_col"],
            &["1", "Lv2->Lv3", "keep->as->is"],
        ]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;

        let md = render_markdown(&diff, &opts);
        assert!(
            md.contains("| --> | 1 | Lv1->Lv2 --> Lv2->Lv3 | keep->as->is |"),
            "expected collision-free `-->` arrow in markdown:\n{md}"
        );
    }

    #[test]
    fn include_summary_prepends_statistics_and_handles_multi_row_headers_and_empty_tables() {
        let left = make_table(&[
            &["id", "price"],
            &["##int", "##int"],
            &["1", "100"],
            &["2", "200"],
            &["3", "300"],
            &["4", "400"],
        ]);
        let right = make_table(&[
            &["id", "cost", "tag"],
            &["##int", "##float", "##str"],
            &["1", "120", "promo"],
            &["2", "200", "std"],
            &["3", "300", "std"],
            &["4", "400", "std"],
            &["5", "50", "new"],
        ]);

        let opts = CompareOptions {
            header_mode: HeaderMode::Auto {
                meta_prefix: Some("##".to_string()),
            },
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;

        let md = render_markdown_with_options(
            &diff,
            &opts,
            &MarkdownOptions {
                include_summary: true,
            },
        );
        assert!(md.starts_with("**Summary:** +1 inserted rows, -0 deleted rows, ~1 modified rows"));
        assert!(md.contains("| ! |  | (price) | +++ |"));
        assert!(md.contains("| @-> | ##int | ##int -> ##float | ##str |"));

        let empty = DenseTable::empty();
        let empty_diff = compare_tables(&empty, &empty, &opts).structured;
        let empty_md = render_markdown_with_options(
            &empty_diff,
            &opts,
            &MarkdownOptions {
                include_summary: true,
            },
        );
        assert!(empty_md.contains("**Summary:** No differences"));
        assert!(empty_md.contains("_Empty table (no differences)._"));
    }
}
