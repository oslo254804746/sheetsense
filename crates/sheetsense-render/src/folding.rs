use sheetsense_core::{CellDiff, CompareOptions, RowKind, StructuredDiff};

/// Represents either a concrete unified index or a folded run of omitted unchanged items (`...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleItem {
    /// Concrete 0-based index into `StructuredDiff::rows` or `StructuredDiff::columns`.
    Index(usize),
    /// Folded placeholder representing `skipped` omitted unchanged rows or columns.
    Elided {
        /// Number of consecutive unchanged items folded into `...`.
        skipped: usize,
    },
}

/// Computes a dynamic transition separator (`"->"`, `"-->"`, `"--->"`, ...) guaranteed not to
/// appear as a substring inside any column header name or cell value in `diff`.
pub fn compute_collision_free_arrow(diff: &StructuredDiff) -> String {
    let mut arrow = "->".to_string();
    while diff_contains_substring(diff, &arrow) {
        arrow.insert(0, '-');
    }
    arrow
}

fn diff_contains_substring(diff: &StructuredDiff, needle: &str) -> bool {
    for col in &diff.columns {
        if col.old_name.as_deref().is_some_and(|s| s.contains(needle)) {
            return true;
        }
        if col.new_name.as_deref().is_some_and(|s| s.contains(needle)) {
            return true;
        }
    }
    for row in &diff.rows {
        for cell in &row.cells {
            let hit = match cell {
                CellDiff::Unchanged(s) | CellDiff::Inserted(s) | CellDiff::Deleted(s) => {
                    s.contains(needle)
                }
                CellDiff::Modified { old, new } => old.contains(needle) || new.contains(needle),
                CellDiff::Absent => false,
            };
            if hit {
                return true;
            }
        }
    }
    false
}

/// Computes visible row entries according to `options.show_unchanged_rows` and `options.context_rows`.
///
/// Frozen header rows (`RowKind::Header`) are always retained. Unchanged data rows outside
/// `±options.context_rows` of any changed/moved data row are collapsed into `VisibleItem::Elided`.
pub fn compute_visible_rows(diff: &StructuredDiff, options: &CompareOptions) -> Vec<VisibleItem> {
    let total = diff.rows.len();
    if total == 0 {
        return Vec::new();
    }
    if options.show_unchanged_rows {
        return (0..total).map(VisibleItem::Index).collect();
    }

    let mut keep = vec![false; total];
    for (idx, row) in diff.rows.iter().enumerate() {
        if row.kind == RowKind::Header {
            keep[idx] = true;
            continue;
        }
        let is_changed = row.kind != RowKind::Unchanged || row.is_moved;
        if is_changed {
            let start = idx.saturating_sub(options.context_rows);
            let end = idx.saturating_add(options.context_rows).min(total - 1);
            if let Some(slice) = keep.get_mut(start..=end) {
                slice.fill(true);
            }
        }
    }

    pack_visible_items(&keep)
}

/// Computes visible column entries according to `options.show_unchanged_cols` and `options.context_cols`.
pub fn compute_visible_cols(diff: &StructuredDiff, options: &CompareOptions) -> Vec<VisibleItem> {
    let total = diff.columns.len();
    if total == 0 {
        return Vec::new();
    }
    if options.show_unchanged_cols {
        return (0..total).map(VisibleItem::Index).collect();
    }

    let mut keep = vec![false; total];
    for (col_idx, col) in diff.columns.iter().enumerate() {
        let mut interesting = col.has_schema_change();
        if !interesting {
            interesting = diff.rows.iter().any(|r| {
                matches!(
                    r.cells.get(col_idx),
                    Some(CellDiff::Modified { .. } | CellDiff::Inserted(_) | CellDiff::Deleted(_))
                ) && r.kind != RowKind::Inserted
                    && r.kind != RowKind::Deleted
            });
        }
        if interesting {
            let start = col_idx.saturating_sub(options.context_cols);
            let end = col_idx.saturating_add(options.context_cols).min(total - 1);
            if let Some(slice) = keep.get_mut(start..=end) {
                slice.fill(true);
            }
        }
    }

    // If rows were inserted/deleted/moved but no single column had an isolated cell modification,
    // keep at least the first context_cols.max(1) columns so key identifiers are visible.
    if keep.iter().all(|&k| !k) && diff.summary.has_changes() {
        let fallback = options.context_cols.max(1).min(total);
        if let Some(slice) = keep.get_mut(0..fallback) {
            slice.fill(true);
        }
    }

    pack_visible_items(&keep)
}

fn pack_visible_items(keep: &[bool]) -> Vec<VisibleItem> {
    let mut out = Vec::with_capacity(keep.len());
    let mut idx = 0usize;
    while idx < keep.len() {
        if keep[idx] {
            out.push(VisibleItem::Index(idx));
            idx += 1;
        } else {
            let start = idx;
            while idx < keep.len() && !keep[idx] {
                idx += 1;
            }
            out.push(VisibleItem::Elided {
                skipped: idx - start,
            });
        }
    }
    out
}
