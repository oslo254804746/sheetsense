use std::collections::HashMap;

use crate::align::{align_tables, units_for_strategy, AlignmentResult};
use crate::options::{CompareOptions, MoveDisplayStrategy, Unit};
use crate::table::{cells_equal, TableView};

/// Cell-level difference operation ordered by strict priority:
/// `DiffOp::Deleted < DiffOp::Added < DiffOp::Modified`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DiffOp {
    /// Cell belongs to a deleted row or deleted column (`"d"`).
    #[cfg_attr(feature = "serde", serde(rename = "d"))]
    Deleted,
    /// Cell belongs to an inserted row or inserted column (`"a"`).
    #[cfg_attr(feature = "serde", serde(rename = "a"))]
    Added,
    /// Cell exists in both tables and its value changed (`"m"`).
    #[cfg_attr(feature = "serde", serde(rename = "m"))]
    Modified,
}

impl DiffOp {
    /// Returns the compact single-character code (`"d"`, `"a"`, or `"m"`).
    #[inline]
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Deleted => "d",
            Self::Added => "a",
            Self::Modified => "m",
        }
    }
}

/// Metadata describing a moved row or column in a unified grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MoveRecord {
    /// 0-based unified row or column index in the grid.
    pub unified_index: usize,
    /// Original 0-based physical index in the left (old) table.
    pub from_left: usize,
    /// Target 0-based physical index in the right (new) table.
    pub to_right: usize,
}

/// Unified side-by-side comparison grid supporting both `FollowTarget` and `SplitDeleteInsert`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SideBySideGrid {
    /// Unified column count.
    pub width: usize,
    /// Unified row count.
    pub height: usize,
    /// Row-major (`[u_row][u_col]`) cell values projected from the left (old) table (`""` when absent).
    pub left_grid: Vec<Vec<String>>,
    /// Row-major (`[u_row][u_col]`) cell values projected from the right (new) table (`""` when absent).
    pub right_grid: Vec<Vec<String>>,
    /// Unified row alignment units for this grid's `MoveDisplayStrategy`.
    pub row_units: Vec<Unit>,
    /// Unified column alignment units for this grid's `MoveDisplayStrategy`.
    pub col_units: Vec<Unit>,
    /// Unified row indices (`u_row`) of pure inserted rows.
    pub inserted_rows: Vec<usize>,
    /// Unified column indices (`u_col`) of pure inserted columns.
    pub inserted_cols: Vec<usize>,
    /// Unified row indices (`u_row`) of pure deleted rows.
    pub deleted_rows: Vec<usize>,
    /// Unified column indices (`u_col`) of pure deleted columns.
    pub deleted_cols: Vec<usize>,
    /// Moved row records (populated under `FollowTarget`; empty under `SplitDeleteInsert`).
    pub moved_rows: Vec<MoveRecord>,
    /// Moved column records (populated under `FollowTarget`; empty under `SplitDeleteInsert`).
    pub moved_cols: Vec<MoveRecord>,
    diff_cells: Vec<(usize, usize, DiffOp)>,
}

impl SideBySideGrid {
    /// Returns all changed cell coordinates `(u_row, u_col, DiffOp)` in row-major order.
    ///
    /// Each `(u_row, u_col)` coordinate appears at most once, strictly merged using
    /// `Deleted > Added > Modified` priority.
    #[inline]
    pub fn diff_cells(&self) -> &[(usize, usize, DiffOp)] {
        &self.diff_cells
    }

    /// Extracts non-empty cells from `left_grid` keyed by `(row as u32, col as u32)`.
    pub fn left_sparse(&self) -> HashMap<(u32, u32), String> {
        grid_to_sparse(&self.left_grid)
    }

    /// Extracts non-empty cells from `right_grid` keyed by `(row as u32, col as u32)`.
    pub fn right_sparse(&self) -> HashMap<(u32, u32), String> {
        grid_to_sparse(&self.right_grid)
    }

    /// Safely retrieves the projected left-table cell at `(col, row)`, returning `None` if out of bounds.
    #[inline]
    pub fn left_cell(&self, col: usize, row: usize) -> Option<&str> {
        self.left_grid
            .get(row)
            .and_then(|r| r.get(col))
            .map(String::as_str)
    }

    /// Safely retrieves the projected right-table cell at `(col, row)`, returning `None` if out of bounds.
    #[inline]
    pub fn right_cell(&self, col: usize, row: usize) -> Option<&str> {
        self.right_grid
            .get(row)
            .and_then(|r| r.get(col))
            .map(String::as_str)
    }
}

fn grid_to_sparse(grid: &[Vec<String>]) -> HashMap<(u32, u32), String> {
    let mut map = HashMap::new();
    for (r_idx, row) in grid.iter().enumerate() {
        let Ok(r_u32) = u32::try_from(r_idx) else {
            continue;
        };
        for (c_idx, val) in row.iter().enumerate() {
            if !val.is_empty() {
                if let Ok(c_u32) = u32::try_from(c_idx) {
                    map.insert((r_u32, c_u32), val.clone());
                }
            }
        }
    }
    map
}

/// Aggregate statistics summarizing structural and cell-level changes across two tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DiffSummary {
    /// Number of frozen header rows in the unified view.
    pub header_rows: usize,
    /// Number of paired data rows with no modified cells.
    pub unchanged_rows: usize,
    /// Number of purely inserted data rows.
    pub inserted_rows: usize,
    /// Number of purely deleted data rows.
    pub deleted_rows: usize,
    /// Number of paired data rows with at least one modified cell.
    pub modified_rows: usize,
    /// Number of data rows whose relative order moved (`is_moved == true`).
    pub moved_rows: usize,
    /// Number of modified data cells across paired rows and paired non-ignored columns.
    pub modified_cells: usize,
    /// Number of unchanged columns.
    pub unchanged_cols: usize,
    /// Number of newly inserted columns.
    pub inserted_cols: usize,
    /// Number of deleted columns.
    pub deleted_cols: usize,
    /// Number of renamed columns.
    pub renamed_cols: usize,
    /// Number of moved columns (`is_moved == true`).
    pub moved_cols: usize,
    /// Whether any frozen header row was inserted, deleted, or had a header/metadata cell modified.
    pub has_header_changes: bool,
}

impl DiffSummary {
    /// Returns `true` if any column, header, row, move, or cell difference was detected.
    #[inline]
    pub const fn has_changes(&self) -> bool {
        self.inserted_rows > 0
            || self.deleted_rows > 0
            || self.modified_rows > 0
            || self.moved_rows > 0
            || self.modified_cells > 0
            || self.inserted_cols > 0
            || self.deleted_cols > 0
            || self.renamed_cols > 0
            || self.moved_cols > 0
            || self.has_header_changes
    }
}

/// Schema status of a unified column in `StructuredDiff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ColumnStatus {
    /// Column exists in both tables with the same header name.
    Unchanged,
    /// Column was added in the right (new) table.
    Inserted,
    /// Column was deleted from the left (old) table.
    Deleted,
    /// Column was paired via data overlap while its header name changed.
    Renamed,
}

/// Schema alignment and metadata for a single unified column in `StructuredDiff`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ColumnDiff {
    /// 0-based unified column index.
    pub index: usize,
    /// Left/right physical column mapping.
    pub unit: Unit,
    /// Structural status of the column.
    pub status: ColumnStatus,
    /// Whether this column moved relative to stationary columns.
    pub is_moved: bool,
    /// Whether this column was excluded from cell comparison via `options.ignored_columns`.
    pub is_ignored: bool,
    /// Whether this column served as an explicit or primary heuristic key identifier.
    #[cfg_attr(feature = "serde", serde(default))]
    pub is_key: bool,
    /// Column header name in the left (old) table, if a left header key row exists.
    pub old_name: Option<String>,
    /// Column header name in the right (new) table, if a right header key row exists.
    pub new_name: Option<String>,
}

impl ColumnDiff {
    /// Returns the preferred display header name (`new_name` if present, otherwise `old_name`).
    #[inline]
    pub fn display_name(&self) -> Option<&str> {
        self.new_name.as_deref().or(self.old_name.as_deref())
    }

    /// Returns `true` if this column was inserted, deleted, renamed, or moved.
    #[inline]
    pub const fn has_schema_change(&self) -> bool {
        !matches!(self.status, ColumnStatus::Unchanged) || self.is_moved
    }
}

/// Classification of a unified row in `StructuredDiff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RowKind {
    /// Frozen header or metadata row.
    Header,
    /// Paired data row with no cell modifications on paired non-ignored columns.
    Unchanged,
    /// Purely inserted data row.
    Inserted,
    /// Purely deleted data row.
    Deleted,
    /// Paired data row with at least one modified cell on a paired non-ignored column.
    Modified,
}

/// Typed cell-level difference representation in `StructuredDiff`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CellDiff {
    /// Cell is paired and considered equal under `CompareOptions`.
    Unchanged(String),
    /// Cell is paired and its value changed from `old` to `new`.
    Modified {
        /// Cell value in the left (old) table.
        old: String,
        new: String,
    },
    /// Cell belongs to an inserted row or inserted column (present only in the right table).
    Inserted(String),
    /// Cell belongs to a deleted row or deleted column (present only in the left table).
    Deleted(String),
    /// Intersection of an inserted row with a deleted column (or deleted row with inserted column)
    /// where neither table has a physical cell.
    Absent,
}

impl CellDiff {
    /// Returns `true` if this cell is `CellDiff::Modified`.
    #[inline]
    pub const fn is_modified(&self) -> bool {
        matches!(self, Self::Modified { .. })
    }

    /// Returns `true` if this cell is `Modified`, `Inserted`, or `Deleted`.
    #[inline]
    pub const fn is_changed(&self) -> bool {
        matches!(
            self,
            Self::Modified { .. } | Self::Inserted(_) | Self::Deleted(_)
        )
    }
}

/// Unified row diff record in `StructuredDiff`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RowDiff {
    /// 0-based unified row index.
    pub index: usize,
    /// Left/right physical row mapping.
    pub unit: Unit,
    /// Classification of this row.
    pub kind: RowKind,
    /// Whether this row moved relative to stationary rows.
    pub is_moved: bool,
    /// Per-column cells aligned with `StructuredDiff::columns`.
    pub cells: Vec<CellDiff>,
}

impl RowDiff {
    /// Returns `true` if this row was inserted, deleted, modified, moved, or is a header row with changes.
    pub fn has_changes(&self) -> bool {
        if self.is_moved {
            return true;
        }
        match self.kind {
            RowKind::Inserted | RowKind::Deleted | RowKind::Modified => true,
            RowKind::Unchanged => false,
            RowKind::Header => {
                !self.unit.is_matched() || self.cells.iter().any(CellDiff::is_modified)
            }
        }
    }
}

/// Complete structured AST of a tabular diff built directly from memory alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StructuredDiff {
    /// Aggregate summary statistics.
    pub summary: DiffSummary,
    /// Unified column descriptors ordered under the active `CompareOptions::move_strategy`.
    pub columns: Vec<ColumnDiff>,
    /// Unified row diffs (frozen header rows followed by data rows).
    pub rows: Vec<RowDiff>,
    /// Unified row index in `rows` corresponding to the primary column-name header row, if any.
    pub key_row_index: Option<usize>,
}

impl StructuredDiff {
    /// Returns `true` if any structural or cell-level difference exists.
    #[inline]
    pub const fn has_changes(&self) -> bool {
        self.summary.has_changes()
    }

    /// Returns `true` when both `columns` and `rows` are empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.rows.is_empty()
    }
}

/// Combined output produced by `compare_tables`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CompareOutput {
    /// Low-level 4-stage column and row alignment result.
    pub alignment: AlignmentResult,
    /// High-level structured diff AST and summary statistics.
    pub structured: StructuredDiff,
    /// Side-by-side grid built according to `options.move_strategy`.
    pub side_by_side: SideBySideGrid,
}

struct ProjectedAstUnits<'a> {
    col_units: std::borrow::Cow<'a, [Unit]>,
    col_moved: std::borrow::Cow<'a, [bool]>,
    col_renamed: std::borrow::Cow<'a, [bool]>,
    col_ignored: std::borrow::Cow<'a, [bool]>,
    col_key: std::borrow::Cow<'a, [bool]>,
    row_units: std::borrow::Cow<'a, [Unit]>,
    row_moved: std::borrow::Cow<'a, [bool]>,
    row_is_header: std::borrow::Cow<'a, [bool]>,
}

fn project_ast_units<'a>(
    alignment: &'a AlignmentResult,
    options: &CompareOptions,
) -> ProjectedAstUnits<'a> {
    if !options.ordered || options.move_strategy == MoveDisplayStrategy::FollowTarget {
        return ProjectedAstUnits {
            col_units: std::borrow::Cow::Borrowed(&alignment.col_units_follow),
            col_moved: std::borrow::Cow::Borrowed(&alignment.col_moved_flags),
            col_renamed: std::borrow::Cow::Borrowed(&alignment.col_renamed_flags),
            col_ignored: std::borrow::Cow::Borrowed(&alignment.col_ignored_flags),
            col_key: std::borrow::Cow::Borrowed(&alignment.col_key_flags),
            row_units: std::borrow::Cow::Borrowed(&alignment.row_units_follow),
            row_moved: std::borrow::Cow::Borrowed(&alignment.row_moved_flags),
            row_is_header: std::borrow::Cow::Borrowed(&alignment.row_is_header),
        };
    }

    let (col_units, col_moved) = units_for_strategy(
        &alignment.col_units_follow,
        &alignment.col_moved_flags,
        MoveDisplayStrategy::SplitDeleteInsert,
    );

    let mut paired_meta: rustc_hash::FxHashMap<(usize, usize), (bool, bool, bool)> =
        rustc_hash::FxHashMap::default();
    for (idx, &u) in alignment.col_units_follow.iter().enumerate() {
        if let (Some(ca), Some(cb)) = (u.left, u.right) {
            let ren = alignment
                .col_renamed_flags
                .get(idx)
                .copied()
                .unwrap_or(false);
            let ign = alignment
                .col_ignored_flags
                .get(idx)
                .copied()
                .unwrap_or(false);
            let key = alignment.col_key_flags.get(idx).copied().unwrap_or(false);
            paired_meta.insert((ca, cb), (ren, ign, key));
        }
    }

    let mut col_renamed = Vec::with_capacity(col_units.len());
    let mut col_ignored = Vec::with_capacity(col_units.len());
    let mut col_key = Vec::with_capacity(col_units.len());
    for &u in &col_units {
        if let Some((ca, cb)) = u.left.zip(u.right) {
            let (ren, ign, key) = paired_meta
                .get(&(ca, cb))
                .copied()
                .unwrap_or((false, false, false));
            col_renamed.push(ren);
            col_ignored.push(ign);
            col_key.push(key);
        } else {
            col_renamed.push(false);
            col_ignored.push(false);
            col_key.push(false);
        }
    }

    let (row_units, row_moved, row_is_header) =
        project_rows_for_strategy(alignment, MoveDisplayStrategy::SplitDeleteInsert);

    ProjectedAstUnits {
        col_units: std::borrow::Cow::Owned(col_units),
        col_moved: std::borrow::Cow::Owned(col_moved),
        col_renamed: std::borrow::Cow::Owned(col_renamed),
        col_ignored: std::borrow::Cow::Owned(col_ignored),
        col_key: std::borrow::Cow::Owned(col_key),
        row_units: std::borrow::Cow::Owned(row_units),
        row_moved: std::borrow::Cow::Owned(row_moved),
        row_is_header: std::borrow::Cow::Owned(row_is_header),
    }
}

fn project_rows_for_strategy(
    alignment: &AlignmentResult,
    strategy: MoveDisplayStrategy,
) -> (Vec<Unit>, Vec<bool>, Vec<bool>) {
    let hdr_prefix_len = alignment
        .row_is_header
        .iter()
        .take_while(|&&h| h)
        .count()
        .min(alignment.row_units_follow.len());
    let non_contiguous_headers = alignment
        .row_is_header
        .get(hdr_prefix_len..)
        .is_some_and(|rest| rest.iter().any(|&h| h));

    if non_contiguous_headers {
        let (ru, rm) = units_for_strategy(
            &alignment.row_units_follow,
            &alignment.row_moved_flags,
            strategy,
        );
        let rh = match strategy {
            MoveDisplayStrategy::FollowTarget => (0..ru.len())
                .map(|i| alignment.row_is_header.get(i).copied().unwrap_or(false))
                .collect(),
            MoveDisplayStrategy::SplitDeleteInsert => ru
                .iter()
                .map(|u| {
                    let l_hdr = u.left.is_some_and(|la| la < alignment.frozen_rows_left);
                    let r_hdr = u.right.is_some_and(|rb| rb < alignment.frozen_rows_right);
                    l_hdr || r_hdr
                })
                .collect(),
        };
        (ru, rm, rh)
    } else {
        let hdr_units = alignment
            .row_units_follow
            .get(..hdr_prefix_len)
            .unwrap_or(&[]);
        let data_units_in = alignment
            .row_units_follow
            .get(hdr_prefix_len..)
            .unwrap_or(&[]);
        let data_moved_in = alignment
            .row_moved_flags
            .get(hdr_prefix_len..)
            .unwrap_or(&[]);

        let (data_units, data_moved) = units_for_strategy(data_units_in, data_moved_in, strategy);

        let total_r = hdr_units.len().saturating_add(data_units.len());
        let mut ru = Vec::with_capacity(total_r);
        let mut rm = Vec::with_capacity(total_r);
        let mut rh = Vec::with_capacity(total_r);

        for &u in hdr_units {
            ru.push(u);
            rm.push(false);
            rh.push(true);
        }
        for (u, m) in data_units.into_iter().zip(data_moved) {
            ru.push(u);
            rm.push(m);
            rh.push(false);
        }
        (ru, rm, rh)
    }
}

/// Builds a `StructuredDiff` AST directly in memory from `left`, `right`, and `alignment`
/// without any intermediate string serialization or delimiter splitting.
pub fn build_structured_diff(
    left: &dyn TableView,
    right: &dyn TableView,
    alignment: &AlignmentResult,
    options: &CompareOptions,
) -> StructuredDiff {
    let proj = project_ast_units(alignment, options);
    let num_cols = proj.col_units.len();
    let num_rows = proj.row_units.len();

    let mut summary = DiffSummary::default();
    let mut columns = Vec::with_capacity(num_cols);

    for (c_idx, &c_unit) in proj.col_units.iter().enumerate() {
        let is_moved = proj.col_moved.get(c_idx).copied().unwrap_or(false);
        let is_renamed = proj.col_renamed.get(c_idx).copied().unwrap_or(false);
        let is_ignored = proj.col_ignored.get(c_idx).copied().unwrap_or(false);
        let is_key = proj.col_key.get(c_idx).copied().unwrap_or(false);

        let status = match (c_unit.left, c_unit.right) {
            (Some(_), Some(_)) => {
                if is_renamed {
                    summary.renamed_cols += 1;
                    ColumnStatus::Renamed
                } else {
                    summary.unchanged_cols += 1;
                    ColumnStatus::Unchanged
                }
            }
            (None, Some(_)) => {
                summary.inserted_cols += 1;
                ColumnStatus::Inserted
            }
            (Some(_), None) | (None, None) => {
                summary.deleted_cols += 1;
                ColumnStatus::Deleted
            }
        };

        if is_moved {
            summary.moved_cols += 1;
        }

        let old_name = match (c_unit.left, alignment.key_row_left) {
            (Some(ca), Some(kr_a)) => Some(left.cell(ca, kr_a).unwrap_or("").to_string()),
            _ => None,
        };
        let new_name = match (c_unit.right, alignment.key_row_right) {
            (Some(cb), Some(kr_b)) => Some(right.cell(cb, kr_b).unwrap_or("").to_string()),
            _ => None,
        };

        columns.push(ColumnDiff {
            index: c_idx,
            unit: c_unit,
            status,
            is_moved,
            is_ignored,
            is_key,
            old_name,
            new_name,
        });
    }

    let mut key_row_index: Option<usize> = None;
    let mut rows = Vec::with_capacity(num_rows);

    for (r_idx, &r_unit) in proj.row_units.iter().enumerate() {
        let is_header = proj.row_is_header.get(r_idx).copied().unwrap_or(false);
        let is_moved = proj.row_moved.get(r_idx).copied().unwrap_or(false);

        if is_header
            && key_row_index.is_none()
            && ((alignment.key_row_left.is_some() && r_unit.left == alignment.key_row_left)
                || (alignment.key_row_right.is_some() && r_unit.right == alignment.key_row_right))
        {
            key_row_index = Some(r_idx);
        }

        let mut cells = Vec::with_capacity(num_cols);
        let mut row_modified_cells = 0usize;

        for col in &columns {
            let cell_diff = match (r_unit.left, r_unit.right, col.unit.left, col.unit.right) {
                (Some(ra), Some(rb), Some(ca), Some(cb)) => {
                    let va = left.cell(ca, ra).unwrap_or("");
                    let vb = right.cell(cb, rb).unwrap_or("");
                    let changed = if is_header {
                        !cells_equal(va, vb, options)
                    } else {
                        !col.is_ignored && !cells_equal(va, vb, options)
                    };
                    if changed {
                        row_modified_cells += 1;
                        CellDiff::Modified {
                            old: va.to_string(),
                            new: vb.to_string(),
                        }
                    } else {
                        CellDiff::Unchanged(vb.to_string())
                    }
                }
                (Some(ra), Some(_), Some(ca), None) => {
                    CellDiff::Deleted(left.cell(ca, ra).unwrap_or("").to_string())
                }
                (Some(_), Some(rb), None, Some(cb)) => {
                    CellDiff::Inserted(right.cell(cb, rb).unwrap_or("").to_string())
                }
                (None, Some(rb), _, Some(cb)) => {
                    CellDiff::Inserted(right.cell(cb, rb).unwrap_or("").to_string())
                }
                (None, Some(_), Some(_), None) => CellDiff::Absent,
                (Some(ra), None, Some(ca), _) => {
                    CellDiff::Deleted(left.cell(ca, ra).unwrap_or("").to_string())
                }
                (Some(_), None, None, Some(_)) => CellDiff::Absent,
                _ => CellDiff::Absent,
            };
            cells.push(cell_diff);
        }

        let kind = if is_header {
            summary.header_rows += 1;
            if !r_unit.is_matched() || row_modified_cells > 0 {
                summary.has_header_changes = true;
            }
            RowKind::Header
        } else {
            if is_moved {
                summary.moved_rows += 1;
            }
            match (r_unit.left, r_unit.right) {
                (Some(_), Some(_)) => {
                    if row_modified_cells > 0 {
                        summary.modified_rows += 1;
                        summary.modified_cells += row_modified_cells;
                        RowKind::Modified
                    } else {
                        summary.unchanged_rows += 1;
                        RowKind::Unchanged
                    }
                }
                (None, Some(_)) => {
                    summary.inserted_rows += 1;
                    RowKind::Inserted
                }
                (Some(_), None) | (None, None) => {
                    summary.deleted_rows += 1;
                    RowKind::Deleted
                }
            }
        };

        rows.push(RowDiff {
            index: r_idx,
            unit: r_unit,
            kind,
            is_moved,
            cells,
        });
    }

    StructuredDiff {
        summary,
        columns,
        rows,
        key_row_index,
    }
}

/// Builds a `SideBySideGrid` according to `options.move_strategy` (`FollowTarget` or `SplitDeleteInsert`)
/// in a single $O(H \cdot W)$ pass, merging cell operations with strict `Deleted > Added > Modified` priority.
pub fn build_side_by_side_grid(
    left: &dyn TableView,
    right: &dyn TableView,
    alignment: &AlignmentResult,
    options: &CompareOptions,
) -> SideBySideGrid {
    let (col_units, col_moved) = units_for_strategy(
        &alignment.col_units_follow,
        &alignment.col_moved_flags,
        options.move_strategy,
    );

    let row_strategy = if options.ordered {
        options.move_strategy
    } else {
        MoveDisplayStrategy::SplitDeleteInsert
    };
    let (row_units, row_moved, row_is_header) = project_rows_for_strategy(alignment, row_strategy);

    let width = col_units.len();
    let height = row_units.len();

    if width == 0 || height == 0 {
        return SideBySideGrid {
            width: 0,
            height: 0,
            left_grid: Vec::new(),
            right_grid: Vec::new(),
            row_units: Vec::new(),
            col_units: Vec::new(),
            inserted_rows: Vec::new(),
            inserted_cols: Vec::new(),
            deleted_rows: Vec::new(),
            deleted_cols: Vec::new(),
            moved_rows: Vec::new(),
            moved_cols: Vec::new(),
            diff_cells: Vec::new(),
        };
    }

    // Build an O(1) lookup for ignored paired columns indexed by `right` column index.
    let max_cb = alignment
        .col_units_follow
        .iter()
        .filter_map(|u| u.right)
        .max()
        .map_or(0, |m| m.saturating_add(1));
    let mut ignored_by_right = vec![false; max_cb];
    for (idx, &u) in alignment.col_units_follow.iter().enumerate() {
        if alignment
            .col_ignored_flags
            .get(idx)
            .copied()
            .unwrap_or(false)
        {
            if let Some(cb) = u.right {
                if let Some(slot) = ignored_by_right.get_mut(cb) {
                    *slot = true;
                }
            }
        }
    }

    let mut inserted_cols = Vec::new();
    let mut deleted_cols = Vec::new();
    let mut moved_cols = Vec::new();
    let mut col_ignored = Vec::with_capacity(width);

    for (u_col, &c_unit) in col_units.iter().enumerate() {
        let is_moved = col_moved.get(u_col).copied().unwrap_or(false);
        match (c_unit.left, c_unit.right) {
            (Some(ca), Some(cb)) => {
                if is_moved {
                    moved_cols.push(MoveRecord {
                        unified_index: u_col,
                        from_left: ca,
                        to_right: cb,
                    });
                }
                col_ignored.push(ignored_by_right.get(cb).copied().unwrap_or(false));
            }
            (None, Some(_)) => {
                inserted_cols.push(u_col);
                col_ignored.push(false);
            }
            (Some(_), None) | (None, None) => {
                deleted_cols.push(u_col);
                col_ignored.push(false);
            }
        }
    }

    let mut inserted_rows = Vec::new();
    let mut deleted_rows = Vec::new();
    let mut moved_rows = Vec::new();

    let mut left_grid = Vec::with_capacity(height);
    let mut right_grid = Vec::with_capacity(height);
    let mut diff_cells = Vec::new();

    for (u_row, &r_unit) in row_units.iter().enumerate() {
        let is_moved = row_moved.get(u_row).copied().unwrap_or(false);
        let is_header = row_is_header.get(u_row).copied().unwrap_or(false);

        let row_op = match (r_unit.left, r_unit.right) {
            (Some(ra), Some(rb)) => {
                if is_moved {
                    moved_rows.push(MoveRecord {
                        unified_index: u_row,
                        from_left: ra,
                        to_right: rb,
                    });
                }
                None
            }
            (None, Some(_)) => {
                inserted_rows.push(u_row);
                Some(DiffOp::Added)
            }
            (Some(_), None) | (None, None) => {
                deleted_rows.push(u_row);
                Some(DiffOp::Deleted)
            }
        };

        let mut left_row = Vec::with_capacity(width);
        let mut right_row = Vec::with_capacity(width);

        for (u_col, &c_unit) in col_units.iter().enumerate() {
            let va = match (r_unit.left, c_unit.left) {
                (Some(ra), Some(ca)) => left.cell(ca, ra).unwrap_or(""),
                _ => "",
            };
            let vb = match (r_unit.right, c_unit.right) {
                (Some(rb), Some(cb)) => right.cell(cb, rb).unwrap_or(""),
                _ => "",
            };

            left_row.push(va.to_string());
            right_row.push(vb.to_string());

            let col_op = match (c_unit.left, c_unit.right) {
                (Some(_), Some(_)) => None,
                (None, Some(_)) => Some(DiffOp::Added),
                (Some(_), None) | (None, None) => Some(DiffOp::Deleted),
            };

            // Merge row and column operations with strict `Deleted < Added < Modified` priority.
            let merged_structural = match (row_op, col_op) {
                (Some(ro), Some(co)) => Some(ro.min(co)),
                (Some(ro), None) => Some(ro),
                (None, Some(co)) => Some(co),
                (None, None) => None,
            };

            let final_op = if let Some(op) = merged_structural {
                Some(op)
            } else {
                let is_ignored = col_ignored.get(u_col).copied().unwrap_or(false);
                let is_modified = if is_header {
                    !cells_equal(va, vb, options)
                } else {
                    !is_ignored && !cells_equal(va, vb, options)
                };
                is_modified.then_some(DiffOp::Modified)
            };

            if let Some(op) = final_op {
                diff_cells.push((u_row, u_col, op));
            }
        }

        left_grid.push(left_row);
        right_grid.push(right_row);
    }

    SideBySideGrid {
        width,
        height,
        left_grid,
        right_grid,
        row_units,
        col_units,
        inserted_rows,
        inserted_cols,
        deleted_rows,
        deleted_cols,
        moved_rows,
        moved_cols,
        diff_cells,
    }
}

/// Computes `DiffSummary` directly from `(left, right, alignment, options)` without allocating
/// per-cell `CellDiff` or `String` buffers.
pub fn compute_diff_summary(
    left: &dyn TableView,
    right: &dyn TableView,
    alignment: &AlignmentResult,
    options: &CompareOptions,
) -> DiffSummary {
    let proj = project_ast_units(alignment, options);
    let mut summary = DiffSummary::default();
    let exact_mode =
        !options.ignore_whitespace && !options.ignore_case && options.ignore_epsilon.is_none();

    let mut paired_cols: Vec<(usize, usize, bool)> = Vec::with_capacity(proj.col_units.len());

    for (c_idx, &c_unit) in proj.col_units.iter().enumerate() {
        let is_moved = proj.col_moved.get(c_idx).copied().unwrap_or(false);
        let is_renamed = proj.col_renamed.get(c_idx).copied().unwrap_or(false);
        let is_ignored = proj.col_ignored.get(c_idx).copied().unwrap_or(false);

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

    let left_dense = left.as_dense_cow();
    let right_dense = right.as_dense_cow();
    let wa = left.width();
    let wb = right.width();
    let identity_cols = exact_mode
        && wa == wb
        && paired_cols.len() == wa
        && paired_cols
            .iter()
            .enumerate()
            .all(|(i, &(ca, cb, ig))| ca == i && cb == i && !ig);

    for (r_idx, &r_unit) in proj.row_units.iter().enumerate() {
        let is_header = proj.row_is_header.get(r_idx).copied().unwrap_or(false);
        let is_moved = proj.row_moved.get(r_idx).copied().unwrap_or(false);

        match (r_unit.left, r_unit.right) {
            (Some(ra), Some(rb)) => {
                let row_modified_cells = match (&left_dense, &right_dense) {
                    (Some(da), Some(db)) if identity_cols => {
                        if da.row_equals_exact(ra, db, rb) {
                            0
                        } else {
                            (0..wa)
                                .filter(|&c| da.cell(c, ra) != db.cell(c, rb))
                                .count()
                        }
                    }
                    (Some(da), Some(db)) => {
                        let mut mods = 0usize;
                        for &(ca, cb, is_ignored) in &paired_cols {
                            if !is_header && is_ignored {
                                continue;
                            }
                            let va = da.cell(ca, ra).unwrap_or("");
                            let vb = db.cell(cb, rb).unwrap_or("");
                            let eq = if exact_mode {
                                va == vb
                            } else {
                                cells_equal(va, vb, options)
                            };
                            if !eq {
                                mods += 1;
                            }
                        }
                        mods
                    }
                    _ => {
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
                                cells_equal(va, vb, options)
                            };
                            if !eq {
                                mods += 1;
                            }
                        }
                        mods
                    }
                };

                if is_header {
                    summary.header_rows += 1;
                    if row_modified_cells > 0 {
                        summary.has_header_changes = true;
                    }
                } else {
                    if is_moved {
                        summary.moved_rows += 1;
                    }
                    if row_modified_cells > 0 {
                        summary.modified_rows += 1;
                        summary.modified_cells += row_modified_cells;
                    } else {
                        summary.unchanged_rows += 1;
                    }
                }
            }
            (None, Some(_)) => {
                if is_header {
                    summary.header_rows += 1;
                    summary.has_header_changes = true;
                } else {
                    if is_moved {
                        summary.moved_rows += 1;
                    }
                    summary.inserted_rows += 1;
                }
            }
            (Some(_), None) | (None, None) => {
                if is_header {
                    summary.header_rows += 1;
                    summary.has_header_changes = true;
                } else {
                    if is_moved {
                        summary.moved_rows += 1;
                    }
                    summary.deleted_rows += 1;
                }
            }
        }
    }

    summary
}

/// Runs 4-stage alignment and produces both `StructuredDiff` and `SideBySideGrid` in one call.
pub fn compare_tables(
    left: &dyn TableView,
    right: &dyn TableView,
    options: &CompareOptions,
) -> CompareOutput {
    let alignment = align_tables(left, right, options);
    let structured = build_structured_diff(left, right, &alignment, options);
    let side_by_side = build_side_by_side_grid(left, right, &alignment, options);
    CompareOutput {
        alignment,
        structured,
        side_by_side,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestTable {
        cols: usize,
        rows: Vec<Vec<String>>,
    }

    impl TestTable {
        fn new(data: &[&[&str]]) -> Self {
            let cols = data.iter().map(|r| r.len()).max().unwrap_or(0);
            let rows = data
                .iter()
                .map(|r| {
                    let mut row: Vec<String> = r.iter().map(|&s| s.to_string()).collect();
                    row.resize(cols, String::new());
                    row
                })
                .collect();
            Self { cols, rows }
        }
    }

    impl TableView for TestTable {
        fn width(&self) -> usize {
            self.cols
        }

        fn height(&self) -> usize {
            self.rows.len()
        }

        fn cell(&self, col: usize, row: usize) -> Option<&str> {
            self.rows
                .get(row)
                .and_then(|r| r.get(col))
                .map(String::as_str)
        }
    }

    #[test]
    fn test_diff_op_ordering_and_codes() {
        assert!(DiffOp::Deleted < DiffOp::Added);
        assert!(DiffOp::Added < DiffOp::Modified);
        assert_eq!(DiffOp::Deleted.as_code(), "d");
        assert_eq!(DiffOp::Added.as_code(), "a");
        assert_eq!(DiffOp::Modified.as_code(), "m");

        #[cfg(feature = "serde")]
        {
            assert_eq!(serde_json::to_string(&DiffOp::Deleted).unwrap(), "\"d\"");
            assert_eq!(serde_json::to_string(&DiffOp::Added).unwrap(), "\"a\"");
            assert_eq!(serde_json::to_string(&DiffOp::Modified).unwrap(), "\"m\"");
        }
    }

    #[test]
    fn test_priority_merging_deleted_beats_added_and_modified() {
        // Old has col `legacy` (deleted) and row `2` (deleted).
        // New has col `extra` (inserted) and row `3` (inserted), and row `1` `score` modified.
        let left = TestTable::new(&[
            &["id", "legacy", "score"],
            &["1", "old1", "10"],
            &["2", "old2", "20"],
        ]);
        let right = TestTable::new(&[
            &["id", "score", "extra"],
            &["1", "99", "new1"],
            &["3", "30", "new3"],
        ]);

        let out = compare_tables(&left, &right, &CompareOptions::default());
        let grid = &out.side_by_side;

        assert_eq!(grid.deleted_cols.len(), 1);
        assert_eq!(grid.inserted_cols.len(), 1);
        assert_eq!(grid.deleted_rows.len(), 1);
        assert_eq!(grid.inserted_rows.len(), 1);

        let del_col = grid.deleted_cols[0];
        let ins_col = grid.inserted_cols[0];
        let del_row = grid.deleted_rows[0];
        let ins_row = grid.inserted_rows[0];

        // Each (u_row, u_col) appears at most once in diff_cells
        let mut seen = std::collections::HashSet::new();
        for &(r, c, _) in grid.diff_cells() {
            assert!(seen.insert((r, c)), "duplicate coordinate ({r}, {c})");
        }

        let lookup_op = |r: usize, c: usize| -> Option<DiffOp> {
            grid.diff_cells()
                .iter()
                .find(|&&(ur, uc, _)| ur == r && uc == c)
                .map(|&(_, _, op)| op)
        };

        // Intersection of deleted row & inserted col -> Deleted (`d` > `a`)
        assert_eq!(lookup_op(del_row, ins_col), Some(DiffOp::Deleted));
        // Intersection of inserted row & deleted col -> Deleted (`d` > `a`)
        assert_eq!(lookup_op(ins_row, del_col), Some(DiffOp::Deleted));
        // Unchanged header cell `(0, 0)` ("id" == "id") is NOT in diff_cells
        assert_eq!(lookup_op(0, 0), None);

        // StructuredDiff Absent cells at impossible intersections
        assert_eq!(
            out.structured.rows[del_row].cells[ins_col],
            CellDiff::Absent
        );
        assert_eq!(
            out.structured.rows[ins_row].cells[del_col],
            CellDiff::Absent
        );
    }

    #[test]
    fn test_follow_target_vs_split_delete_insert_grid_and_sparse() {
        let left = TestTable::new(&[
            &["id", "name"],
            &["1", "Alice"],
            &["2", "Bob"],
            &["3", "Carol"],
            &["4", "Dave"],
        ]);
        // Row "4" ("Dave") moved to top and modified to "David"!
        let right = TestTable::new(&[
            &["id", "name"],
            &["4", "David"],
            &["1", "Alice"],
            &["2", "Bob"],
            &["3", "Carol"],
        ]);

        let opts_follow = CompareOptions {
            move_strategy: MoveDisplayStrategy::FollowTarget,
            ..CompareOptions::default()
        };
        let out_follow = compare_tables(&left, &right, &opts_follow);
        assert_eq!(
            out_follow.side_by_side.moved_rows,
            vec![MoveRecord {
                unified_index: 1,
                from_left: 4,
                to_right: 1,
            }]
        );
        // Under FollowTarget, only `(1, 1)` ("Dave" -> "David") is Modified!
        assert_eq!(
            out_follow.side_by_side.diff_cells(),
            &[(1, 1, DiffOp::Modified)]
        );
        assert_eq!(out_follow.side_by_side.left_cell(1, 1), Some("Dave"));
        assert_eq!(out_follow.side_by_side.right_cell(1, 1), Some("David"));
        assert_eq!(out_follow.side_by_side.left_cell(99, 99), None);
        assert_eq!(
            out_follow
                .side_by_side
                .left_sparse()
                .get(&(1, 1))
                .map(String::as_str),
            Some("Dave")
        );
        assert_eq!(
            out_follow
                .side_by_side
                .right_sparse()
                .get(&(1, 1))
                .map(String::as_str),
            Some("David")
        );

        // Under SplitDeleteInsert, moved row becomes inserted at row 1 + deleted at row 5
        let opts_split = CompareOptions {
            move_strategy: MoveDisplayStrategy::SplitDeleteInsert,
            ..CompareOptions::default()
        };
        let grid_split = build_side_by_side_grid(&left, &right, &out_follow.alignment, &opts_split);
        assert!(grid_split.moved_rows.is_empty());
        assert_eq!(grid_split.inserted_rows, vec![1]);
        assert_eq!(grid_split.deleted_rows, vec![5]);
        assert_eq!(grid_split.right_cell(1, 1), Some("David"));
        assert_eq!(grid_split.left_cell(1, 1), Some(""));
        assert_eq!(grid_split.left_cell(1, 5), Some("Dave"));
        assert_eq!(grid_split.right_cell(1, 5), Some(""));
    }

    #[test]
    fn test_header_rename_and_luban_desc_edit_and_ignored_columns() {
        let left = TestTable::new(&[
            &["##var", "id", "old_hp", "updated_at"],
            &["##desc", "ID", "Health", "Timestamp"],
            &["", "1", "100", "2026-01-01"],
            &["", "2", "200", "2026-01-01"],
        ]);
        let right = TestTable::new(&[
            &["##var", "id", "max_hp", "updated_at"],
            &["##desc", "ID", "Max Health", "Timestamp"],
            &["", "1", "100", "2026-12-31"],
            &["", "2", "200", "2026-12-31"],
        ]);

        let opts = CompareOptions {
            ignored_columns: vec!["updated_at".to_string()],
            ..CompareOptions::default()
        };
        let out = compare_tables(&left, &right, &opts);

        // Column 2 renamed `old_hp` -> `max_hp`; `updated_at` changes ignored on data rows!
        assert_eq!(out.structured.summary.renamed_cols, 1);
        assert_eq!(out.structured.summary.modified_rows, 0);
        assert_eq!(out.structured.summary.modified_cells, 0);
        assert!(out.structured.summary.has_header_changes);
        assert!(out.structured.has_changes());

        // In SideBySideGrid, only `(0, 2)` ("old_hp"->"max_hp") and `(1, 2)` ("Health"->"Max Health") are Modified!
        assert_eq!(
            out.side_by_side.diff_cells(),
            &[(0, 2, DiffOp::Modified), (1, 2, DiffOp::Modified)]
        );
    }
}
