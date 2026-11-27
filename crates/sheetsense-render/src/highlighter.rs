use sheetsense_core::{
    CellDiff, ColumnDiff, ColumnStatus, CompareOptions, DenseTable, RowDiff, RowKind,
    StructuredDiff,
};

use crate::error::RenderError;
use crate::folding::{
    compute_collision_free_arrow, compute_visible_cols, compute_visible_rows, VisibleItem,
};

/// Options controlling Daff-compatible Highlighter table construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HighlighterOptions {
    /// Always emit the top `@:@` index row even when a `@@` header row is present.
    pub always_include_index_row: bool,
}

/// Action marker placed in column `0` of each row in a Highlighter diff table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HighlighterRowTag {
    /// Top-left index marker row (`"@:@"`), automatically included on headerless diffs.
    IndexHeader,
    /// Column schema action row (`"!"`), emitted when columns are added, deleted, renamed, or moved.
    ColumnSchema,
    /// Frozen header or metadata row (`"@@"`).
    Header,
    /// Newly inserted data row (`"+++"`).
    Inserted,
    /// Deleted data row (`"---"`).
    Deleted,
    /// Modified stationary data row using the collision-free arrow (e.g. `"->"` or `"-->"`).
    Modified(String),
    /// Moved data row with no cell modifications (`":"`).
    Moved,
    /// Moved data row that also has modified cells (e.g. `":->"` or `":-->"`).
    MovedModified(String),
    /// Folded run of omitted unchanged context rows (`"..."`).
    Elided,
    /// Unchanged context row (`""`).
    Unchanged,
}

impl HighlighterRowTag {
    /// Returns the string representation rendered into column `0` of the Highlighter table.
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::IndexHeader => "@:@",
            Self::ColumnSchema => "!",
            Self::Header => "@@",
            Self::Inserted => "+++",
            Self::Deleted => "---",
            Self::Modified(arrow) => arrow.as_str(),
            Self::Moved => ":",
            Self::MovedModified(tag) => tag.as_str(),
            Self::Elided => "...",
            Self::Unchanged => "",
        }
    }
}

/// Constructed in-memory Highlighter diff table paired with its collision-free separator and row tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlighterOutput {
    /// Collision-free transition arrow (`"->"`, `"-->"`, `"--->"`, ...) used in this diff.
    pub arrow: String,
    /// Rectangular table including column `0` action markers and all visible data/elided columns.
    pub table: DenseTable,
    /// Row-level semantic tags aligned 1-to-1 with the rows of `table`.
    pub row_tags: Vec<HighlighterRowTag>,
}

/// Builds a Daff-compatible [`HighlighterOutput`] using default [`HighlighterOptions`].
pub fn build_highlighter(diff: &StructuredDiff, options: &CompareOptions) -> HighlighterOutput {
    build_highlighter_with_options(diff, options, &HighlighterOptions::default())
}

/// Builds a Daff-compatible [`HighlighterOutput`] directly from [`StructuredDiff`] in memory,
/// dynamically upgrading `"->"` to `"-->"` / `"--->"` whenever cell values or headers collide.
pub fn build_highlighter_with_options(
    diff: &StructuredDiff,
    options: &CompareOptions,
    hl_opts: &HighlighterOptions,
) -> HighlighterOutput {
    if diff.columns.is_empty() && diff.rows.is_empty() {
        return HighlighterOutput {
            arrow: "->".to_string(),
            table: DenseTable::empty(),
            row_tags: Vec::new(),
        };
    }

    let arrow = compute_collision_free_arrow(diff);
    let vis_cols = compute_visible_cols(diff, options);
    let vis_rows = compute_visible_rows(diff, options);

    let has_col_schema_change = diff.columns.iter().any(ColumnDiff::has_schema_change);
    let has_header = diff.rows.iter().any(|r| r.kind == RowKind::Header);
    let include_index_row =
        hl_opts.always_include_index_row || (!has_header && diff.summary.has_changes());

    let estimated_rows = vis_rows
        .len()
        .saturating_add(usize::from(include_index_row))
        .saturating_add(usize::from(has_col_schema_change));
    let out_width = vis_cols.len().saturating_add(1);

    let mut rows_out: Vec<Vec<String>> = Vec::with_capacity(estimated_rows);
    let mut row_tags: Vec<HighlighterRowTag> = Vec::with_capacity(estimated_rows);

    if include_index_row {
        let tag = HighlighterRowTag::IndexHeader;
        let mut row_cells = Vec::with_capacity(out_width);
        row_cells.push(tag.as_str().to_string());
        for col_item in &vis_cols {
            match col_item {
                VisibleItem::Index(_) => row_cells.push(String::new()),
                VisibleItem::Elided { .. } => row_cells.push("...".to_string()),
            }
        }
        row_tags.push(tag);
        rows_out.push(row_cells);
    }

    if has_col_schema_change {
        let tag = HighlighterRowTag::ColumnSchema;
        let mut row_cells = Vec::with_capacity(out_width);
        row_cells.push(tag.as_str().to_string());
        for col_item in &vis_cols {
            match col_item {
                VisibleItem::Elided { .. } => row_cells.push("...".to_string()),
                VisibleItem::Index(c_idx) => {
                    let marker = match diff.columns.get(*c_idx) {
                        Some(col) => format_column_schema_marker(col),
                        None => String::new(),
                    };
                    row_cells.push(marker);
                }
            }
        }
        row_tags.push(tag);
        rows_out.push(row_cells);
    }

    for row_item in &vis_rows {
        match row_item {
            VisibleItem::Elided { .. } => {
                let tag = HighlighterRowTag::Elided;
                let mut row_cells = Vec::with_capacity(out_width);
                row_cells.push(tag.as_str().to_string());
                for _ in &vis_cols {
                    row_cells.push("...".to_string());
                }
                row_tags.push(tag);
                rows_out.push(row_cells);
            }
            VisibleItem::Index(r_idx) => {
                let Some(row) = diff.rows.get(*r_idx) else {
                    continue;
                };
                let tag = classify_row_tag(row, &arrow);
                let is_key_row = match diff.key_row_index {
                    Some(kr) => kr == *r_idx,
                    None => true,
                };

                let mut row_cells = Vec::with_capacity(out_width);
                row_cells.push(tag.as_str().to_string());

                for col_item in &vis_cols {
                    match col_item {
                        VisibleItem::Elided { .. } => row_cells.push("...".to_string()),
                        VisibleItem::Index(c_idx) => {
                            let cell_str = if row.kind == RowKind::Header {
                                format_header_cell(
                                    row.cells.get(*c_idx),
                                    diff.columns.get(*c_idx),
                                    is_key_row,
                                    &arrow,
                                )
                            } else {
                                format_data_cell(row.cells.get(*c_idx), &arrow)
                            };
                            row_cells.push(cell_str);
                        }
                    }
                }

                row_tags.push(tag);
                rows_out.push(row_cells);
            }
        }
    }

    HighlighterOutput {
        arrow,
        table: DenseTable::new(rows_out),
        row_tags,
    }
}

/// Renders `diff` into an RFC 4180 comma-separated Highlighter CSV string.
pub fn render_highlighter_csv(
    diff: &StructuredDiff,
    options: &CompareOptions,
) -> Result<String, RenderError> {
    let hl = build_highlighter(diff, options);
    Ok(sheetsense_io::write_csv_string(&hl.table, b',')?)
}

/// Renders `diff` into a tab-separated Highlighter TSV string.
pub fn render_highlighter_tsv(
    diff: &StructuredDiff,
    options: &CompareOptions,
) -> Result<String, RenderError> {
    let hl = build_highlighter(diff, options);
    Ok(sheetsense_io::write_csv_string(&hl.table, b'\t')?)
}

fn format_column_schema_marker(col: &ColumnDiff) -> String {
    match col.status {
        ColumnStatus::Inserted => "+++".to_string(),
        ColumnStatus::Deleted => "---".to_string(),
        ColumnStatus::Renamed => {
            let old = col.old_name.as_deref().unwrap_or("");
            if col.is_moved {
                format!(":({old})")
            } else {
                format!("({old})")
            }
        }
        ColumnStatus::Unchanged => {
            if col.is_moved {
                ":".to_string()
            } else {
                String::new()
            }
        }
    }
}

fn classify_row_tag(row: &RowDiff, arrow: &str) -> HighlighterRowTag {
    match row.kind {
        RowKind::Header => HighlighterRowTag::Header,
        RowKind::Inserted => HighlighterRowTag::Inserted,
        RowKind::Deleted => HighlighterRowTag::Deleted,
        RowKind::Modified => {
            if row.is_moved {
                HighlighterRowTag::MovedModified(format!(":{arrow}"))
            } else {
                HighlighterRowTag::Modified(arrow.to_string())
            }
        }
        RowKind::Unchanged => {
            if row.is_moved {
                HighlighterRowTag::Moved
            } else {
                HighlighterRowTag::Unchanged
            }
        }
    }
}

fn format_header_cell(
    cell: Option<&CellDiff>,
    col: Option<&ColumnDiff>,
    is_key_row: bool,
    arrow: &str,
) -> String {
    match cell {
        Some(CellDiff::Modified { old, new }) => {
            let already_shown_in_schema = is_key_row
                && col.is_some_and(|c| {
                    c.status == ColumnStatus::Renamed
                        && c.old_name.as_deref() == Some(old.as_str())
                        && c.new_name.as_deref() == Some(new.as_str())
                });
            if already_shown_in_schema {
                new.clone()
            } else {
                format!("{old}{arrow}{new}")
            }
        }
        Some(CellDiff::Unchanged(s) | CellDiff::Inserted(s) | CellDiff::Deleted(s)) => s.clone(),
        Some(CellDiff::Absent) | None => String::new(),
    }
}

fn format_data_cell(cell: Option<&CellDiff>, arrow: &str) -> String {
    match cell {
        Some(CellDiff::Unchanged(s) | CellDiff::Inserted(s) | CellDiff::Deleted(s)) => s.clone(),
        Some(CellDiff::Modified { old, new }) => format!("{old}{arrow}{new}"),
        Some(CellDiff::Absent) | None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use sheetsense_core::{compare_tables, HeaderMode};

    use super::*;

    fn make_table(rows: &[&[&str]]) -> DenseTable {
        DenseTable::new(
            rows.iter()
                .map(|r| r.iter().map(|c| (*c).to_string()).collect())
                .collect(),
        )
    }

    #[test]
    fn test_dynamic_arrow_upgrade_preserves_literal_arrows_and_ellipsis() {
        // Stage 1: Cells contain "Lv1->Lv2" and "..." -> arrow must upgrade to "-->".
        let left = make_table(&[
            &["id", "upgrade_path", "atk", "notes"],
            &["1", "Lv1->Lv2", "10", "..."],
            &["2", "Lv2->Lv3", "25", "keep..."],
        ]);
        let right = make_table(&[
            &["id", "upgrade_path", "atk", "notes"],
            &["1", "Lv1->Lv2", "18", "..."],
            &["2", "Lv2->Lv3", "25", "keep..."],
        ]);

        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        assert_eq!(hl.arrow, "-->");
        assert_eq!(hl.row_tags.len(), hl.table.height());
        assert_eq!(
            hl.row_tags,
            vec![
                HighlighterRowTag::Header,
                HighlighterRowTag::Modified("-->".to_string()),
                HighlighterRowTag::Unchanged,
            ]
        );
        // Unchanged cells with "Lv1->Lv2" and "..." remain completely untouched
        assert_eq!(hl.table.cell(2, 1), Some("Lv1->Lv2"));
        assert_eq!(hl.table.cell(4, 1), Some("..."));
        // Modified cell uses upgraded "-->"
        assert_eq!(hl.table.cell(3, 1), Some("10-->18"));

        // Stage 2: Also include "A-->B" in a cell -> arrow must upgrade to "--->".
        let left2 = make_table(&[
            &["id", "path", "chain", "atk"],
            &["1", "Lv1->Lv2", "A-->B", "10"],
        ]);
        let right2 = make_table(&[
            &["id", "path", "chain", "atk"],
            &["1", "Lv1->Lv2", "A-->B", "20"],
        ]);
        let diff2 = compare_tables(&left2, &right2, &opts).structured;
        let hl2 = build_highlighter(&diff2, &opts);

        assert_eq!(hl2.arrow, "--->");
        assert_eq!(hl2.table.cell(0, 1), Some("--->"));
        assert_eq!(hl2.table.cell(2, 1), Some("Lv1->Lv2"));
        assert_eq!(hl2.table.cell(3, 1), Some("A-->B"));
        assert_eq!(hl2.table.cell(4, 1), Some("10--->20"));
    }

    #[test]
    fn test_column_schema_row_renamed_moved_inserted_deleted_and_luban_headers() {
        // Multi-row Luban header where:
        // - col "legacy" is deleted ("---")
        // - col "atk" is renamed to "attack" ("(atk)") AND its ##desc row is edited
        // - col "def" and "hp" swap order (moved ":")
        // - col "crit" is newly inserted ("+++")
        let left = make_table(&[
            &["##var", "legacy", "atk", "hp", "def"],
            &["##desc", "旧字段", "攻击", "生命", "防御"],
            &["1", "x", "10", "100", "5"],
            &["2", "y", "20", "200", "8"],
            &["3", "z", "30", "300", "12"],
        ]);
        let right = make_table(&[
            &["##var", "attack", "def", "hp", "crit"],
            &["##desc", "物理攻击", "防御", "生命", "暴击"],
            &["1", "10", "5", "100", "5%"],
            &["2", "20", "8", "200", "10%"],
            &["3", "30", "12", "300", "15%"],
        ]);

        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        // Row 0 must be `!` ColumnSchema
        assert_eq!(hl.row_tags.first(), Some(&HighlighterRowTag::ColumnSchema));
        assert_eq!(hl.table.cell(0, 0), Some("!"));

        // Find unified column positions in the highlighter table (offset by +1 for tag col)
        let header_row_idx = hl
            .row_tags
            .iter()
            .position(|t| *t == HighlighterRowTag::Header)
            .expect("should have header row");
        let desc_row_idx = header_row_idx + 1;

        let width = hl.table.width();
        let schema_row: Vec<&str> = (0..width)
            .map(|c| hl.table.cell(c, 0).unwrap_or(""))
            .collect();
        let key_header_row: Vec<&str> = (0..width)
            .map(|c| hl.table.cell(c, header_row_idx).unwrap_or(""))
            .collect();
        let desc_header_row: Vec<&str> = (0..width)
            .map(|c| hl.table.cell(c, desc_row_idx).unwrap_or(""))
            .collect();

        // Deleted `legacy` column has "---" in `!` and "legacy" in `@@`
        let legacy_pos = key_header_row
            .iter()
            .position(|&s| s == "legacy")
            .expect("legacy col present");
        assert_eq!(schema_row.get(legacy_pos).copied(), Some("---"));

        // Renamed `atk` -> `attack` column has "(atk)" in `!`, "attack" in key `@@`,
        // and "攻击->物理攻击" in secondary `##desc` `@@`!
        let attack_pos = key_header_row
            .iter()
            .position(|&s| s == "attack")
            .expect("attack col present");
        assert_eq!(schema_row.get(attack_pos).copied(), Some("(atk)"));
        assert_eq!(
            desc_header_row.get(attack_pos).copied(),
            Some("攻击->物理攻击")
        );

        // Inserted `crit` column has "+++" in `!` and "crit" in `@@`
        let crit_pos = key_header_row
            .iter()
            .position(|&s| s == "crit")
            .expect("crit col present");
        assert_eq!(schema_row.get(crit_pos).copied(), Some("+++"));

        // At least one of `def` / `hp` is marked moved `":"` in `!`
        assert!(schema_row.contains(&":"));
    }

    #[test]
    fn test_moved_and_renamed_column_schema_marker_and_moved_unchanged_row() {
        let left = make_table(&[
            &["id", "old_a", "old_b"],
            &["1", "alpha1", "beta1"],
            &["2", "alpha2", "beta2"],
            &["3", "alpha3", "beta3"],
        ]);
        // Swap `old_a` and `old_b` within the post-`id` gap while renaming both,
        // and move row "3" to the top without modifying any of its cells!
        let right = make_table(&[
            &["id", "new_b", "new_a"],
            &["3", "beta3", "alpha3"],
            &["1", "beta1", "alpha1"],
            &["2", "beta2", "alpha2"],
        ]);

        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        assert_eq!(hl.row_tags.first(), Some(&HighlighterRowTag::ColumnSchema));
        // Col 2 (`new_b`) is renamed `(old_b)`, Col 3 (`new_a`) is moved + renamed `:(old_a)`
        assert_eq!(hl.table.cell(2, 0), Some("(old_b)"));
        assert_eq!(hl.table.cell(2, 1), Some("new_b"));
        assert_eq!(hl.table.cell(3, 0), Some(":(old_a)"));
        assert_eq!(hl.table.cell(3, 1), Some("new_a"));

        // Row "3" moved without cell edits -> `HighlighterRowTag::Moved` (":")
        assert!(hl.row_tags.contains(&HighlighterRowTag::Moved));
        assert!(hl.row_tags.contains(&HighlighterRowTag::Header));
    }

    #[test]
    fn test_headerless_diff_emits_at_index_row() {
        let left = make_table(&[
            &["0", "zero", "5"],
            &["1", "alpha", "10"],
            &["2", "beta", "20"],
        ]);
        let right = make_table(&[
            &["1", "alpha", "15"],
            &["2", "beta", "20"],
            &["3", "gamma", "30"],
        ]);

        let opts = CompareOptions {
            header_mode: HeaderMode::None,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        assert_eq!(hl.row_tags.first(), Some(&HighlighterRowTag::IndexHeader));
        assert_eq!(hl.table.cell(0, 0), Some("@:@"));
        assert_eq!(hl.table.cell(1, 0), Some(""));
        assert!(hl.row_tags.contains(&HighlighterRowTag::Deleted));
        assert!(hl.row_tags.contains(&HighlighterRowTag::Inserted));
        assert!(hl
            .row_tags
            .contains(&HighlighterRowTag::Modified("->".to_string())));

        // Force `@:@` on a headed table with `always_include_index_row: true`
        let headed_left = make_table(&[&["id", "val"], &["1", "10"]]);
        let headed_right = make_table(&[&["id", "val"], &["1", "10"]]);
        let headed_diff =
            compare_tables(&headed_left, &headed_right, &CompareOptions::default()).structured;
        let hl_with_idx = build_highlighter_with_options(
            &headed_diff,
            &CompareOptions::default(),
            &HighlighterOptions {
                always_include_index_row: true,
            },
        );
        assert_eq!(
            hl_with_idx.row_tags.first(),
            Some(&HighlighterRowTag::IndexHeader)
        );
        assert_eq!(
            hl_with_idx.row_tags.get(1),
            Some(&HighlighterRowTag::Header)
        );
    }

    #[test]
    fn test_context_folding_and_moved_rows_and_csv_tsv_rendering() {
        let left = make_table(&[
            &["id", "c1", "c2", "c3", "target"],
            &["1", "a", "b", "c", "10"],
            &["2", "a", "b", "c", "20"],
            &["3", "a", "b", "c", "30"],
            &["4", "a", "b", "c", "40"],
            &["5", "a", "b", "c", "50"],
            &["6", "a", "b", "c", "60"],
        ]);
        // Row 6 moved to top and modified; rows 2..5 unchanged -> middle rows & unchanged cols fold!
        let right = make_table(&[
            &["id", "c1", "c2", "c3", "target"],
            &["6", "a", "b", "c", "66"],
            &["1", "a", "b", "c", "10"],
            &["2", "a", "b", "c", "20"],
            &["3", "a", "b", "c", "30"],
            &["4", "a", "b", "c", "40"],
            &["5", "a", "b", "c", "50"],
        ]);

        let opts = CompareOptions {
            show_unchanged_rows: false,
            context_rows: 1,
            show_unchanged_cols: false,
            context_cols: 0,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        // Expect Header ("@@"), MovedModified (":->"), context row (""), and Elided ("...")
        assert_eq!(
            hl.row_tags,
            vec![
                HighlighterRowTag::Header,
                HighlighterRowTag::MovedModified(":->".to_string()),
                HighlighterRowTag::Unchanged,
                HighlighterRowTag::Elided,
            ]
        );
        // Columns 0..4 (`id, c1, c2, c3`) folded into `"..."`, keeping `target`
        assert_eq!(hl.table.cell(1, 0), Some("..."));
        assert_eq!(hl.table.cell(2, 0), Some("target"));
        assert_eq!(hl.table.cell(2, 1), Some("60->66"));
        assert_eq!(hl.table.cell(0, 3), Some("..."));
        assert_eq!(hl.table.cell(1, 3), Some("..."));
        assert_eq!(hl.table.cell(2, 3), Some("..."));

        let csv_out = render_highlighter_csv(&diff, &opts).expect("CSV render must succeed");
        assert!(csv_out.contains("@@,...,target"));
        assert!(csv_out.contains(":->,...,60->66"));

        let tsv_out = render_highlighter_tsv(&diff, &opts).expect("TSV render must succeed");
        assert!(tsv_out.contains("@@\t...\ttarget"));
        assert!(tsv_out.contains(":->\t...\t60->66"));
    }

    #[test]
    fn test_empty_diff_safety() {
        let empty = DenseTable::empty();
        let opts = CompareOptions::default();
        let diff = compare_tables(&empty, &empty, &opts).structured;

        let hl = build_highlighter(&diff, &opts);
        assert_eq!(hl.arrow, "->");
        assert_eq!(hl.table.width(), 0);
        assert_eq!(hl.table.height(), 0);
        assert!(hl.row_tags.is_empty());

        let csv_out = render_highlighter_csv(&diff, &opts).expect("empty CSV render");
        let tsv_out = render_highlighter_tsv(&diff, &opts).expect("empty TSV render");
        assert_eq!(csv_out, "");
        assert_eq!(tsv_out, "");
    }
}
