use sheetsense_core::{
    CellDiff, ColumnDiff, ColumnStatus, CompareOptions, DenseTable, RowDiff, RowKind,
    StructuredDiff,
};

use crate::error::RenderError;
use crate::folding::{
    compute_collision_free_arrow, compute_visible_cols, compute_visible_rows_for_highlighter,
    VisibleItem,
};

/// Options controlling Daff-compatible Highlighter table construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HighlighterOptions {
    /// Emit Coopy/Daff `--index` dual-management-column coordinates (`@:@` at `(0, 0)`,
    /// `left:right` row coordinates in column `0`, and row action markers in column `1`).
    pub always_include_index_row: bool,
    /// Emit SheetSense extended markers (`@` / `@+++` / `@---` / `@->` / `@+` on secondary
    /// frozen metadata header rows and `:->` on moved+modified rows) instead of strict
    /// Daff 1.4 `daff patch`-compatible standard markers (`""` / `"+++"` / `"---"` / `"->"` / `"+"`).
    ///
    /// Defaults to `false` so default Highlighter CSV/TSV replays losslessly with `daff 1.4.2 patch`.
    pub extended_markers: bool,
}

/// Action marker placed in the action column of each row in a Highlighter diff table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HighlighterRowTag {
    /// Top-left index coordinate row (`"@:@"`), emitted when `HighlighterOptions::always_include_index_row` is `true`.
    IndexHeader,
    /// Column schema action row (`"!"`), emitted when columns are added, deleted, renamed, or moved.
    ColumnSchema,
    /// Primary column-name header row (`"@@"`).
    Header,
    /// Secondary frozen metadata header row.
    ///
    /// In default Daff 1.4 patch-compatible mode (`HighlighterOptions::extended_markers == false`),
    /// uses standard Daff row markers (`""` unchanged, `"+++"` inserted, `"---"` deleted,
    /// `"{arrow}"` modified, `"+"` column addition, `":"` moved).
    /// With `extended_markers: true`, uses `@`-prefixed markers (`"@"` / `"@+++"` / `"@---"` /
    /// `"@{arrow}"` / `"@+"`).
    MetaHeader(String),
    /// Newly inserted data row (`"+++"`).
    Inserted,
    /// Deleted data row (`"---"`).
    Deleted,
    /// Modified stationary data row using the collision-free arrow (e.g. `"->"` or `"-->"`).
    Modified(String),
    /// Stationary otherwise-unchanged data row carrying values for newly added columns (`"+"`),
    /// required by `daff patch` so added-column values are populated instead of `null`.
    ColumnAddition,
    /// Moved data row with no cell modifications (`":"`).
    Moved,
    /// Moved data row that also has modified cells.
    ///
    /// In default Daff 1.4 patch-compatible mode (`extended_markers == false`), renders as the
    /// collision-free arrow (`"->"` / `"-->"` / ...) so `daff 1.4.2 patch` applies BOTH the row
    /// move (via anchor ordering) and all cell modifications; with `extended_markers: true`,
    /// renders as `":{arrow}"` (e.g. `":->"`).
    MovedModified(String),
    /// Folded run of omitted unchanged context rows (`"..."`).
    Elided,
    /// Unchanged context row (`""`).
    Unchanged,
}

impl HighlighterRowTag {
    /// Returns the string representation rendered into the action column of the Highlighter table.
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::IndexHeader => "@:@",
            Self::ColumnSchema => "!",
            Self::Header => "@@",
            Self::MetaHeader(tag) => tag.as_str(),
            Self::Inserted => "+++",
            Self::Deleted => "---",
            Self::Modified(arrow) => arrow.as_str(),
            Self::ColumnAddition => "+",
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
    /// Rectangular table including action markers (plus coordinate column when `always_include_index_row` is `true`) and all visible data/elided columns.
    pub table: DenseTable,
    /// Row-level semantic tags aligned 1-to-1 with the rows of `table`.
    pub row_tags: Vec<HighlighterRowTag>,
}

/// Builds a Daff-compatible [`HighlighterOutput`] using default [`HighlighterOptions`].
pub fn build_highlighter(diff: &StructuredDiff, options: &CompareOptions) -> HighlighterOutput {
    build_highlighter_with_options(diff, options, &HighlighterOptions::default())
}

fn excel_col_label(mut idx: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push(char::from(b'A' + (idx % 26) as u8));
        if idx < 26 {
            break;
        }
        idx = (idx / 26) - 1;
    }
    chars.iter().rev().collect()
}

fn format_col_coord(col: Option<&ColumnDiff>) -> String {
    let Some(c) = col else {
        return "-:-".to_string();
    };
    let l = c.unit.left.map_or_else(|| "-".to_string(), excel_col_label);
    let r = c
        .unit
        .right
        .map_or_else(|| "-".to_string(), excel_col_label);
    format!("{l}:{r}")
}

fn format_row_coord(row: &RowDiff) -> String {
    if row.kind == RowKind::Header {
        return String::new();
    }
    let l = row
        .unit
        .left
        .map_or_else(|| "-".to_string(), |idx| idx.saturating_add(1).to_string());
    let r = row
        .unit
        .right
        .map_or_else(|| "-".to_string(), |idx| idx.saturating_add(1).to_string());
    format!("{l}:{r}")
}

fn cell_left_value(cell: Option<&CellDiff>) -> Option<&str> {
    match cell {
        Some(CellDiff::Unchanged(s) | CellDiff::Deleted(s)) => Some(s.as_str()),
        Some(CellDiff::Modified { old, .. }) => Some(old.as_str()),
        Some(CellDiff::Inserted(_) | CellDiff::Absent) | None => None,
    }
}

fn cell_right_value(cell: Option<&CellDiff>) -> Option<&str> {
    match cell {
        Some(CellDiff::Unchanged(s) | CellDiff::Inserted(s)) => Some(s.as_str()),
        Some(CellDiff::Modified { new, .. }) => Some(new.as_str()),
        Some(CellDiff::Deleted(_) | CellDiff::Absent) | None => None,
    }
}

fn push_with_optional_coord(
    rows_out: &mut Vec<Vec<String>>,
    row_tags: &mut Vec<HighlighterRowTag>,
    with_index_col: bool,
    coord: String,
    tag: HighlighterRowTag,
    payload: Vec<String>,
) {
    let mut row_cells = Vec::with_capacity(payload.len() + 1 + usize::from(with_index_col));
    if with_index_col {
        row_cells.push(coord);
    }
    row_cells.push(tag.as_str().to_string());
    row_cells.extend(payload);
    row_tags.push(tag);
    rows_out.push(row_cells);
}

fn try_build_headerless_daff_patch_compatible(
    diff: &StructuredDiff,
    arrow: &str,
    with_index_col: bool,
) -> Option<HighlighterOutput> {
    if diff.rows.is_empty() || diff.columns.is_empty() {
        return None;
    }

    let num_cols = diff.columns.len();
    let all_inserted = diff
        .rows
        .iter()
        .all(|r| r.unit.left.is_none() && r.unit.right.is_some());
    let all_deleted = diff
        .rows
        .iter()
        .all(|r| r.unit.left.is_some() && r.unit.right.is_none());

    let mut rows_out: Vec<Vec<String>> = Vec::with_capacity(diff.rows.len() + 2);
    let mut row_tags: Vec<HighlighterRowTag> = Vec::with_capacity(diff.rows.len() + 2);

    if with_index_col {
        let mut idx_row = Vec::with_capacity(num_cols + 2);
        idx_row.push("@:@".to_string());
        idx_row.push(String::new());
        for c_idx in 0..num_cols {
            idx_row.push(format_col_coord(diff.columns.get(c_idx)));
        }
        row_tags.push(HighlighterRowTag::IndexHeader);
        rows_out.push(idx_row);
    }

    if all_inserted {
        let r0_pos = diff
            .rows
            .iter()
            .position(|r| r.unit.right == Some(0))
            .unwrap_or(0);
        if diff.columns.iter().any(ColumnDiff::has_schema_change) {
            let schema_payload: Vec<String> = diff
                .columns
                .iter()
                .map(format_column_schema_marker)
                .collect();
            push_with_optional_coord(
                &mut rows_out,
                &mut row_tags,
                with_index_col,
                String::new(),
                HighlighterRowTag::ColumnSchema,
                schema_payload,
            );
        }
        let hdr_payload: Vec<String> = (0..num_cols)
            .map(|c| {
                cell_right_value(diff.rows[r0_pos].cells.get(c))
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        push_with_optional_coord(
            &mut rows_out,
            &mut row_tags,
            with_index_col,
            String::new(),
            HighlighterRowTag::Header,
            hdr_payload,
        );
        for (idx, row) in diff.rows.iter().enumerate() {
            if idx == r0_pos {
                continue;
            }
            let payload: Vec<String> = (0..num_cols)
                .map(|c| format_data_cell(row.cells.get(c), arrow))
                .collect();
            push_with_optional_coord(
                &mut rows_out,
                &mut row_tags,
                with_index_col,
                format_row_coord(row),
                HighlighterRowTag::Inserted,
                payload,
            );
        }
        return Some(HighlighterOutput {
            arrow: arrow.to_string(),
            table: DenseTable::new(rows_out),
            row_tags,
        });
    }

    if all_deleted {
        let l0_pos = diff
            .rows
            .iter()
            .position(|r| r.unit.left == Some(0))
            .unwrap_or(0);
        if diff.columns.iter().any(ColumnDiff::has_schema_change) {
            let schema_payload: Vec<String> = diff
                .columns
                .iter()
                .map(format_column_schema_marker)
                .collect();
            push_with_optional_coord(
                &mut rows_out,
                &mut row_tags,
                with_index_col,
                String::new(),
                HighlighterRowTag::ColumnSchema,
                schema_payload,
            );
        }
        let hdr_payload: Vec<String> = (0..num_cols)
            .map(|c| {
                cell_left_value(diff.rows[l0_pos].cells.get(c))
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        push_with_optional_coord(
            &mut rows_out,
            &mut row_tags,
            with_index_col,
            String::new(),
            HighlighterRowTag::Header,
            hdr_payload,
        );
        for (idx, row) in diff.rows.iter().enumerate() {
            if idx == l0_pos {
                continue;
            }
            let payload: Vec<String> = (0..num_cols)
                .map(|c| format_data_cell(row.cells.get(c), arrow))
                .collect();
            push_with_optional_coord(
                &mut rows_out,
                &mut row_tags,
                with_index_col,
                format_row_coord(row),
                HighlighterRowTag::Deleted,
                payload,
            );
        }
        return Some(HighlighterOutput {
            arrow: arrow.to_string(),
            table: DenseTable::new(rows_out),
            row_tags,
        });
    }

    let l0_pos = diff.rows.iter().position(|r| r.unit.left == Some(0))?;
    let r0_pos = diff.rows.iter().position(|r| r.unit.right == Some(0))?;

    let mut seen_pre = std::collections::HashSet::with_capacity(num_cols);
    let mut seen_post = std::collections::HashSet::with_capacity(num_cols);
    let mut l0_vals: Vec<&str> = Vec::with_capacity(num_cols);
    let mut r0_vals: Vec<&str> = Vec::with_capacity(num_cols);

    for (c_idx, col) in diff.columns.iter().enumerate() {
        let lv = cell_left_value(diff.rows[l0_pos].cells.get(c_idx)).unwrap_or("");
        let rv = cell_right_value(diff.rows[r0_pos].cells.get(c_idx)).unwrap_or("");
        if col.status != ColumnStatus::Inserted && (lv.is_empty() || !seen_pre.insert(lv)) {
            return None;
        }
        if col.status != ColumnStatus::Deleted && (rv.is_empty() || !seen_post.insert(rv)) {
            return None;
        }
        l0_vals.push(lv);
        r0_vals.push(rv);
    }

    let mut schema_markers: Vec<String> = Vec::with_capacity(num_cols);
    for (c_idx, col) in diff.columns.iter().enumerate() {
        let marker = match col.status {
            ColumnStatus::Inserted => "+++".to_string(),
            ColumnStatus::Deleted => "---".to_string(),
            ColumnStatus::Renamed | ColumnStatus::Unchanged => {
                let lv = l0_vals[c_idx];
                let rv = r0_vals[c_idx];
                if lv != rv {
                    if col.is_moved {
                        format!(":({lv})")
                    } else {
                        format!("({lv})")
                    }
                } else if col.is_moved {
                    ":".to_string()
                } else {
                    String::new()
                }
            }
        };
        schema_markers.push(marker);
    }

    if schema_markers.iter().any(|m| !m.is_empty()) {
        push_with_optional_coord(
            &mut rows_out,
            &mut row_tags,
            with_index_col,
            String::new(),
            HighlighterRowTag::ColumnSchema,
            schema_markers,
        );
    }

    let hdr_payload: Vec<String> = diff
        .columns
        .iter()
        .enumerate()
        .map(|(c_idx, col)| {
            if col.status == ColumnStatus::Deleted {
                l0_vals[c_idx].to_string()
            } else {
                r0_vals[c_idx].to_string()
            }
        })
        .collect();
    push_with_optional_coord(
        &mut rows_out,
        &mut row_tags,
        with_index_col,
        String::new(),
        HighlighterRowTag::Header,
        hdr_payload,
    );

    for (idx, row) in diff.rows.iter().enumerate() {
        if l0_pos == r0_pos && idx == l0_pos {
            continue;
        }
        if idx == l0_pos {
            if row.unit.right.is_some() {
                let payload: Vec<String> = (0..num_cols)
                    .map(|c| cell_right_value(row.cells.get(c)).unwrap_or("").to_string())
                    .collect();
                push_with_optional_coord(
                    &mut rows_out,
                    &mut row_tags,
                    with_index_col,
                    format_row_coord(row),
                    HighlighterRowTag::Inserted,
                    payload,
                );
            }
            continue;
        }
        if idx == r0_pos {
            if row.unit.left.is_some() {
                let payload: Vec<String> = (0..num_cols)
                    .map(|c| cell_left_value(row.cells.get(c)).unwrap_or("").to_string())
                    .collect();
                push_with_optional_coord(
                    &mut rows_out,
                    &mut row_tags,
                    with_index_col,
                    format_row_coord(row),
                    HighlighterRowTag::Deleted,
                    payload,
                );
            }
            continue;
        }

        let tag = classify_row_tag(row, false, arrow, false);
        let payload: Vec<String> = (0..num_cols)
            .map(|c| format_data_cell(row.cells.get(c), arrow))
            .collect();
        push_with_optional_coord(
            &mut rows_out,
            &mut row_tags,
            with_index_col,
            format_row_coord(row),
            tag,
            payload,
        );
    }

    Some(HighlighterOutput {
        arrow: arrow.to_string(),
        table: DenseTable::new(rows_out),
        row_tags,
    })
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
    let has_header = diff.rows.iter().any(|r| r.kind == RowKind::Header);

    if !has_header && !hl_opts.extended_markers {
        if let Some(projected) = try_build_headerless_daff_patch_compatible(
            diff,
            &arrow,
            hl_opts.always_include_index_row,
        ) {
            return projected;
        }
    }

    let vis_cols = compute_visible_cols(diff, options);
    let vis_rows = compute_visible_rows_for_highlighter(diff, options);

    let has_col_schema_change = diff.columns.iter().any(ColumnDiff::has_schema_change);
    let with_index_col = hl_opts.always_include_index_row;

    let estimated_rows = vis_rows
        .len()
        .saturating_add(usize::from(with_index_col))
        .saturating_add(usize::from(has_col_schema_change));
    let out_width = vis_cols
        .len()
        .saturating_add(1)
        .saturating_add(usize::from(with_index_col));

    let mut rows_out: Vec<Vec<String>> = Vec::with_capacity(estimated_rows);
    let mut row_tags: Vec<HighlighterRowTag> = Vec::with_capacity(estimated_rows);

    if with_index_col {
        let tag = HighlighterRowTag::IndexHeader;
        let mut row_cells = Vec::with_capacity(out_width);
        row_cells.push(tag.as_str().to_string());
        row_cells.push(String::new());
        for col_item in &vis_cols {
            match col_item {
                VisibleItem::Index(c_idx) => {
                    row_cells.push(format_col_coord(diff.columns.get(*c_idx)));
                }
                VisibleItem::Elided { .. } => row_cells.push("...".to_string()),
            }
        }
        row_tags.push(tag);
        rows_out.push(row_cells);
    }

    if has_col_schema_change {
        let mut payload = Vec::with_capacity(vis_cols.len());
        for col_item in &vis_cols {
            match col_item {
                VisibleItem::Elided { .. } => payload.push("...".to_string()),
                VisibleItem::Index(c_idx) => {
                    let marker = match diff.columns.get(*c_idx) {
                        Some(col) => format_column_schema_marker(col),
                        None => String::new(),
                    };
                    payload.push(marker);
                }
            }
        }
        push_with_optional_coord(
            &mut rows_out,
            &mut row_tags,
            with_index_col,
            String::new(),
            HighlighterRowTag::ColumnSchema,
            payload,
        );
    }

    for row_item in &vis_rows {
        match row_item {
            VisibleItem::Elided { .. } => {
                push_with_optional_coord(
                    &mut rows_out,
                    &mut row_tags,
                    with_index_col,
                    "...".to_string(),
                    HighlighterRowTag::Elided,
                    vec!["...".to_string(); vis_cols.len()],
                );
            }
            VisibleItem::Index(r_idx) => {
                let Some(row) = diff.rows.get(*r_idx) else {
                    continue;
                };
                let is_key_row = match diff.key_row_index {
                    Some(kr) => kr == *r_idx,
                    None => true,
                };
                let tag = classify_row_tag(row, is_key_row, &arrow, hl_opts.extended_markers);

                let mut payload = Vec::with_capacity(vis_cols.len());
                for col_item in &vis_cols {
                    match col_item {
                        VisibleItem::Elided { .. } => payload.push("...".to_string()),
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
                            payload.push(cell_str);
                        }
                    }
                }

                push_with_optional_coord(
                    &mut rows_out,
                    &mut row_tags,
                    with_index_col,
                    format_row_coord(row),
                    tag,
                    payload,
                );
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

/// Computes the extended `@`-prefixed column-0 marker for a secondary frozen metadata header row
/// (`!is_key_row`), used by human-oriented renderers (ANSI/HTML/Markdown) and extended Highlighter mode.
pub(crate) fn classify_meta_header_marker(row: &RowDiff, arrow: &str) -> String {
    match (row.unit.left, row.unit.right) {
        (None, Some(_)) => "@+++".to_string(),
        (Some(_), None) => "@---".to_string(),
        _ => {
            let has_mod = row
                .cells
                .iter()
                .any(|c| matches!(c, CellDiff::Modified { .. }));
            if has_mod {
                format!("@{arrow}")
            } else if row.cells.iter().any(|c| matches!(c, CellDiff::Inserted(_))) {
                "@+".to_string()
            } else {
                "@".to_string()
            }
        }
    }
}

/// Computes the Daff 1.4 `daff patch`-compatible column-0 marker for a secondary frozen metadata
/// header row (`!is_key_row`).
fn classify_meta_header_marker_daff(row: &RowDiff, arrow: &str) -> String {
    match (row.unit.left, row.unit.right) {
        (None, Some(_)) => "+++".to_string(),
        (Some(_), None) => "---".to_string(),
        _ => {
            let has_mod = row
                .cells
                .iter()
                .any(|c| matches!(c, CellDiff::Modified { .. }));
            if has_mod {
                arrow.to_string()
            } else if row.is_moved {
                ":".to_string()
            } else if row.cells.iter().any(|c| matches!(c, CellDiff::Inserted(_))) {
                "+".to_string()
            } else {
                String::new()
            }
        }
    }
}

fn classify_row_tag(
    row: &RowDiff,
    is_key_row: bool,
    arrow: &str,
    extended_markers: bool,
) -> HighlighterRowTag {
    match row.kind {
        RowKind::Header => {
            if is_key_row {
                HighlighterRowTag::Header
            } else if extended_markers {
                HighlighterRowTag::MetaHeader(classify_meta_header_marker(row, arrow))
            } else {
                HighlighterRowTag::MetaHeader(classify_meta_header_marker_daff(row, arrow))
            }
        }
        RowKind::Inserted => HighlighterRowTag::Inserted,
        RowKind::Deleted => HighlighterRowTag::Deleted,
        RowKind::Modified => {
            if row.is_moved {
                let tag = if extended_markers {
                    format!(":{arrow}")
                } else {
                    arrow.to_string()
                };
                HighlighterRowTag::MovedModified(tag)
            } else {
                HighlighterRowTag::Modified(arrow.to_string())
            }
        }
        RowKind::Unchanged => {
            if row.is_moved {
                HighlighterRowTag::Moved
            } else if row.cells.iter().any(|c| matches!(c, CellDiff::Inserted(_))) {
                HighlighterRowTag::ColumnAddition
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
        assert_eq!(hl.table.cell(2, 1), Some("Lv1->Lv2"));
        assert_eq!(hl.table.cell(4, 1), Some("..."));
        assert_eq!(hl.table.cell(3, 1), Some("10-->18"));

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
    fn test_p1_01_added_column_emits_plus_row_tag_and_retains_values_when_folded() {
        let left = make_table(&[
            &["id", "name", "score"],
            &["1", "Alice", "10"],
            &["2", "Bob", "20"],
            &["3", "Chao", "30"],
        ]);
        let right = make_table(&[
            &["id", "name", "region", "score"],
            &["1", "Alice", "CN", "10"],
            &["2", "Bob", "US", "20"],
            &["3", "Chao", "CN", "30"],
        ]);

        let opts = CompareOptions::default(); // `show_unchanged_rows: false`
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);
        assert_eq!(
            hl.row_tags,
            vec![
                HighlighterRowTag::ColumnSchema,
                HighlighterRowTag::Header,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
            ]
        );
        let csv_out = render_highlighter_csv(&diff, &opts).expect("CSV render");
        assert!(csv_out.contains("+,1,Alice,CN,10"));
        assert!(csv_out.contains("+,2,Bob,US,20"));
        assert!(csv_out.contains("+,3,Chao,CN,30"));
    }

    #[test]
    fn test_column_schema_row_renamed_moved_inserted_deleted_and_luban_headers() {
        let left = make_table(&[
            &["##var", "legacy", "atk", "hp", "def"],
            &["##desc", "旧字段", "攻击", "生命", "防御"],
            &["1", "x", "10", "100", "5"],
            &["2", "y", "20", "200", "8"],
            &["3", "z", "30", "300", "12"],
        ]);
        let right = make_table(&[
            &["##var", "attack", "def", "hp", "crit"],
            &["##tag", "client", "client", "client", "client"],
            &["##desc", "物理攻击", "防御", "生命", "暴击"],
            &["1", "10", "5", "100", "5%"],
            &["2", "20", "8", "200", "10%"],
            &["3", "30", "12", "300", "15%"],
        ]);

        let opts = CompareOptions::default();
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        assert_eq!(hl.row_tags.first(), Some(&HighlighterRowTag::ColumnSchema));
        assert_eq!(hl.table.cell(0, 0), Some("!"));

        let header_row_idx = hl
            .row_tags
            .iter()
            .position(|t| *t == HighlighterRowTag::Header)
            .expect("should have primary @@ header row");
        // Default Daff 1.4 patch-compatible markers: inserted `##tag` uses `+++`, modified `##desc` uses `->`.
        assert_eq!(
            hl.row_tags.get(header_row_idx + 1),
            Some(&HighlighterRowTag::MetaHeader("+++".to_string()))
        );
        let desc_row_idx = header_row_idx + 2;
        assert_eq!(
            hl.row_tags.get(desc_row_idx),
            Some(&HighlighterRowTag::MetaHeader("->".to_string()))
        );

        // Extended markers mode preserves `@`-prefixed metadata markers.
        let hl_ext = build_highlighter_with_options(
            &diff,
            &opts,
            &HighlighterOptions {
                extended_markers: true,
                ..HighlighterOptions::default()
            },
        );
        assert_eq!(
            hl_ext.row_tags.get(header_row_idx + 1),
            Some(&HighlighterRowTag::MetaHeader("@+++".to_string()))
        );
        assert_eq!(
            hl_ext.row_tags.get(desc_row_idx),
            Some(&HighlighterRowTag::MetaHeader("@->".to_string()))
        );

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

        let legacy_pos = key_header_row
            .iter()
            .position(|&s| s == "legacy")
            .expect("legacy col present");
        assert_eq!(schema_row.get(legacy_pos).copied(), Some("---"));

        let attack_pos = key_header_row
            .iter()
            .position(|&s| s == "attack")
            .expect("attack col present");
        assert_eq!(schema_row.get(attack_pos).copied(), Some("(atk)"));
        assert_eq!(
            desc_header_row.get(attack_pos).copied(),
            Some("攻击->物理攻击")
        );

        let crit_pos = key_header_row
            .iter()
            .position(|&s| s == "crit")
            .expect("crit col present");
        assert_eq!(schema_row.get(crit_pos).copied(), Some("+++"));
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
        assert_eq!(hl.table.cell(2, 0), Some("(old_b)"));
        assert_eq!(hl.table.cell(2, 1), Some("new_b"));
        assert_eq!(hl.table.cell(3, 0), Some(":(old_a)"));
        assert_eq!(hl.table.cell(3, 1), Some("new_a"));

        assert!(hl.row_tags.contains(&HighlighterRowTag::Moved));
        assert!(hl.row_tags.contains(&HighlighterRowTag::Header));
    }

    #[test]
    fn test_headerless_diff_synthesizes_daff_patch_header_and_dual_col_index_mode() {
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

        // Default mode synthesizes `!` + `@@` without bogus single-column `@:@` so `daff patch` replays cleanly
        assert_eq!(hl.row_tags.first(), Some(&HighlighterRowTag::ColumnSchema));
        assert_eq!(hl.row_tags.get(1), Some(&HighlighterRowTag::Header));
        assert_eq!(hl.table.cell(0, 0), Some("!"));
        assert_eq!(hl.table.cell(1, 0), Some("(0)"));
        assert_eq!(hl.table.cell(0, 1), Some("@@"));
        assert_eq!(hl.table.cell(1, 1), Some("1"));
        assert!(hl.row_tags.contains(&HighlighterRowTag::Deleted));
        assert!(hl.row_tags.contains(&HighlighterRowTag::Inserted));

        // One-sided empty -> populated also synthesizes `!` + `@@` instead of `@:@`
        let empty = DenseTable::empty();
        let added_diff = compare_tables(&empty, &right, &CompareOptions::default()).structured;
        let hl_added = build_highlighter(&added_diff, &CompareOptions::default());
        assert_eq!(
            hl_added.row_tags.first(),
            Some(&HighlighterRowTag::ColumnSchema)
        );
        assert_eq!(hl_added.row_tags.get(1), Some(&HighlighterRowTag::Header));
        assert_eq!(hl_added.table.cell(0, 1), Some("@@"));

        // Explicit `always_include_index_row: true` emits authentic 2-column Coopy `--index` coordinates
        let headed_left = make_table(&[&["id", "val"], &["1", "10"]]);
        let headed_right = make_table(&[&["id", "val"], &["1", "10"]]);
        let headed_diff =
            compare_tables(&headed_left, &headed_right, &CompareOptions::default()).structured;
        let hl_with_idx = build_highlighter_with_options(
            &headed_diff,
            &CompareOptions::default(),
            &HighlighterOptions {
                always_include_index_row: true,
                ..HighlighterOptions::default()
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
        assert_eq!(hl_with_idx.table.cell(0, 0), Some("@:@"));
        assert_eq!(hl_with_idx.table.cell(1, 0), Some(""));
        assert_eq!(hl_with_idx.table.cell(2, 0), Some("A:A"));
        assert_eq!(hl_with_idx.table.cell(3, 0), Some("B:B"));
        assert_eq!(hl_with_idx.table.cell(0, 1), Some(""));
        assert_eq!(hl_with_idx.table.cell(1, 1), Some("@@"));
    }

    #[test]
    fn test_context_folding_retains_key_column_and_renders_csv_tsv() {
        let left = make_table(&[
            &["id", "c1", "c2", "c3", "target"],
            &["1", "a", "b", "c", "10"],
            &["2", "a", "b", "c", "20"],
            &["3", "a", "b", "c", "30"],
            &["4", "a", "b", "c", "40"],
            &["5", "a", "b", "c", "50"],
            &["6", "a", "b", "c", "60"],
        ]);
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

        assert_eq!(
            hl.row_tags,
            vec![
                HighlighterRowTag::Header,
                HighlighterRowTag::MovedModified("->".to_string()),
                HighlighterRowTag::Unchanged,
                HighlighterRowTag::Elided,
            ]
        );
        // Key column `id` is retained (`P2-06`), `c1..c3` fold into `"..."`, keeping `target`!
        assert_eq!(hl.table.cell(1, 0), Some("id"));
        assert_eq!(hl.table.cell(2, 0), Some("..."));
        assert_eq!(hl.table.cell(3, 0), Some("target"));
        assert_eq!(hl.table.cell(3, 1), Some("60->66"));

        let csv_out = render_highlighter_csv(&diff, &opts).expect("CSV render must succeed");
        assert!(csv_out.contains("@@,id,...,target"));
        assert!(csv_out.contains("->,6,...,60->66"));

        let tsv_out = render_highlighter_tsv(&diff, &opts).expect("TSV render must succeed");
        assert!(tsv_out.contains("@@\tid\t...\ttarget"));
        assert!(tsv_out.contains("->\t6\t...\t60->66"));

        // Extended markers option retains `:->` for moved+modified rows.
        let hl_ext = build_highlighter_with_options(
            &diff,
            &opts,
            &HighlighterOptions {
                extended_markers: true,
                ..HighlighterOptions::default()
            },
        );
        assert_eq!(
            hl_ext.row_tags.get(1),
            Some(&HighlighterRowTag::MovedModified(":->".to_string()))
        );
        assert_eq!(hl_ext.table.cell(0, 1), Some(":->"));
    }

    #[test]
    fn test_n08_added_col_empty_string_stationary_rows_never_fold_under_cr0() {
        let left = make_table(&[
            &["id", "name", "score"],
            &["1", "a", "10"],
            &["2", "b", "20"],
            &["3", "c", "30"],
            &["4", "d", "40"],
            &["5", "e", "50"],
            &["6", "f", "60"],
        ]);
        let right = make_table(&[
            &["id", "name", "region", "score"],
            &["1", "a", "CN", "10"],
            &["2", "b", "", "20"],
            &["3", "c", "US", "30"],
            &["4", "d", "", "40"],
            &["5", "e", "", "50"],
            &["6", "f", "EU", "60"],
        ]);

        let opts = CompareOptions {
            show_unchanged_rows: false,
            context_rows: 0,
            show_unchanged_cols: false,
            context_cols: 0,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);

        // No row may fold into `...` because every stationary row must emit `+` so `daff patch`
        // writes `""` instead of `"NULL"` in the newly added `region` column.
        assert!(!hl.row_tags.contains(&HighlighterRowTag::Elided));
        assert_eq!(
            hl.row_tags,
            vec![
                HighlighterRowTag::ColumnSchema,
                HighlighterRowTag::Header,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
                HighlighterRowTag::ColumnAddition,
            ]
        );
        // Under `context_cols = 0`, `name` (left anchor of `region`) must remain visible so
        // `daff patch` inserts `region` after `name` rather than after `id`.
        assert_eq!(hl.table.cell(1, 1), Some("id"));
        assert_eq!(hl.table.cell(2, 1), Some("name"));
        assert_eq!(hl.table.cell(3, 1), Some("region"));
        assert_eq!(hl.table.cell(4, 1), Some("..."));
    }

    #[test]
    fn test_n08_inserted_row_keeps_all_columns_while_update_only_still_folds() {
        // Case 131: inserted row `K99` with `--context-cols 1` must keep every column so
        // `daff patch` does not write `"NULL"` into elided columns.
        let left = make_table(&[
            &["id", "c1", "c2", "c3", "c4", "c5", "c6"],
            &["K1", "a1", "b1", "c1", "d1", "e1", "f1"],
            &["K2", "a2", "b2", "c2", "d2", "e2", "f2"],
            &["K3", "a3", "b3", "c3", "d3", "e3", "f3"],
        ]);
        let right = make_table(&[
            &["id", "c1", "c2", "c3", "c4", "c5", "c6"],
            &["K1", "a1", "b1", "c1", "d1", "e1", "f1"],
            &["K99", "x1", "x2", "x3", "x4", "x5", "x6"],
            &["K2", "a2", "b2", "c2", "d2", "CHANGED", "f2"],
            &["K3", "a3", "b3", "c3", "d3", "e3", "f3"],
        ]);
        let opts = CompareOptions {
            show_unchanged_rows: false,
            context_rows: 0,
            show_unchanged_cols: false,
            context_cols: 1,
            ..CompareOptions::default()
        };
        let diff = compare_tables(&left, &right, &opts).structured;
        let hl = build_highlighter(&diff, &opts);
        // Header row has all 7 columns (`+1` action tag column = width 8), no `...` column elision.
        assert_eq!(hl.table.width(), 8);
        assert_eq!(hl.table.cell(3, 0), Some("c2"));
        assert_eq!(hl.table.cell(4, 0), Some("c3"));
        let csv_out = render_highlighter_csv(&diff, &opts).expect("CSV render");
        assert!(csv_out.contains("+++,K99,x1,x2,x3,x4,x5,x6"));
        // Even under `context_rows = 0`, `K1` is kept as the positional anchor before `K99`.
        assert!(csv_out.contains(",K1,a1,b1,c1,d1,e1,f1"));

        // Safe update-only table (Case 11 style) still folds unchanged columns while keeping key `id`.
        let right_update_only = make_table(&[
            &["id", "c1", "c2", "c3", "c4", "c5", "c6"],
            &["K1", "a1", "b1", "c1", "d1", "e1", "f1"],
            &["K2", "a2", "b2", "c2", "d2", "CHANGED", "f2"],
            &["K3", "a3", "b3", "c3", "d3", "e3", "f3"],
        ]);
        let diff_upd = compare_tables(&left, &right_update_only, &opts).structured;
        let csv_upd = render_highlighter_csv(&diff_upd, &opts).expect("CSV render");
        assert!(csv_upd.contains("@@,id,c1,...,c4,c5,c6"));
    }

    #[test]
    fn test_n07_multi_row_luban_headers_emit_daff_compatible_markers() {
        let old = make_table(&[
            &["##var", "id", "name", "atk"],
            &["##type", "int", "string", "int"],
            &["##desc", "编号", "名称", "攻击"],
            &["", "101", "剑", "20"],
            &["", "102", "盾", "5"],
        ]);
        let new = make_table(&[
            &["##var", "id", "name", "atk", "crit"],
            &["##type", "int", "string", "int", "float"],
            &["##tag", "c", "c", "s", "s"],
            &["##desc", "编号", "名称", "攻击", ""],
            &["", "101", "剑", "25", "0.1"],
            &["", "102", "盾", "5", ""],
        ]);
        let opts = CompareOptions::default();
        let diff = compare_tables(&old, &new, &opts).structured;
        let hl = build_highlighter(&diff, &opts);
        let csv_out = render_highlighter_csv(&diff, &opts).expect("CSV render");

        // No `@`-prefixed row tags in default Daff-compatible mode.
        assert!(!csv_out.contains("\n@,"));
        assert!(!csv_out.contains("\n@+"));
        assert!(!csv_out.contains("\n@-"));
        // Primary header is `@@`; secondary metadata rows use standard Daff actions `+` and `+++`.
        assert!(csv_out.contains("@@,##var,id,name,atk,crit"));
        assert!(csv_out.contains("+,##type,int,string,int,float"));
        assert!(csv_out.contains("+++,##tag,c,c,s,s"));
        // Even with empty string `""` in added column `crit`, `##desc` emits `+` so `daff patch` writes `""`.
        assert!(csv_out.contains("+,##desc,编号,名称,攻击,"));
        assert_eq!(
            hl.row_tags,
            vec![
                HighlighterRowTag::ColumnSchema,
                HighlighterRowTag::Header,
                HighlighterRowTag::MetaHeader("+".to_string()),
                HighlighterRowTag::MetaHeader("+++".to_string()),
                HighlighterRowTag::MetaHeader("+".to_string()),
                HighlighterRowTag::Modified("->".to_string()),
                HighlighterRowTag::ColumnAddition,
            ]
        );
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
