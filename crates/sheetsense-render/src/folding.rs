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

#[inline]
fn update_max_dash_run_before_gt(s: &str, max_run: &mut usize) {
    let bytes = s.as_bytes();
    if !bytes.contains(&b'>') {
        return;
    }
    let mut run = 0usize;
    for &b in bytes {
        if b == b'-' {
            run += 1;
        } else if b == b'>' {
            if run > *max_run {
                *max_run = run;
            }
            run = 0;
        } else {
            run = 0;
        }
    }
}

/// Computes a dynamic transition separator (`"->"`, `"-->"`, `"--->"`, ...) guaranteed not to
/// appear as a substring inside any column header name or cell value in `diff`.
///
/// Runs in a single $O(\text{bytes})$ pass by finding the longest contiguous `'-'` run immediately
/// preceding `'>'` across all headers and cells: if the maximum observed run is `k >= 1`,
/// `"-".repeat(k + 1) + ">"` cannot appear anywhere in `diff`.
pub fn compute_collision_free_arrow(diff: &StructuredDiff) -> String {
    let mut max_run = 0usize;

    for col in &diff.columns {
        if let Some(s) = col.old_name.as_deref() {
            update_max_dash_run_before_gt(s, &mut max_run);
        }
        if let Some(s) = col.new_name.as_deref() {
            update_max_dash_run_before_gt(s, &mut max_run);
        }
    }

    for row in &diff.rows {
        for cell in &row.cells {
            match cell {
                CellDiff::Unchanged(s) | CellDiff::Inserted(s) | CellDiff::Deleted(s) => {
                    update_max_dash_run_before_gt(s, &mut max_run);
                }
                CellDiff::Modified { old, new } => {
                    update_max_dash_run_before_gt(old, &mut max_run);
                    update_max_dash_run_before_gt(new, &mut max_run);
                }
                CellDiff::Absent => {}
            }
        }
    }

    let dashes = max_run.saturating_add(1);
    let mut arrow = String::with_capacity(dashes.saturating_add(1));
    for _ in 0..dashes {
        arrow.push('-');
    }
    arrow.push('>');
    arrow
}

/// Computes visible row entries according to `options.show_unchanged_rows` and `options.context_rows`.
///
/// - Frozen header rows (`RowKind::Header`) are always retained.
/// - Stationary `RowKind::Unchanged` rows that populate non-empty values in newly inserted columns
///   (`CellDiff::Inserted(s)` where `!s.is_empty()`) are treated as changed rows so added-column
///   values remain visible and patchable (`+` row tag in Highlighter).
/// - Uses a linear $O(H)$ difference array so arbitrarily large `context_rows` never degrade quadratically.
pub fn compute_visible_rows(diff: &StructuredDiff, options: &CompareOptions) -> Vec<VisibleItem> {
    let total = diff.rows.len();
    if total == 0 {
        return Vec::new();
    }
    if options.show_unchanged_rows {
        return (0..total).map(VisibleItem::Index).collect();
    }

    let check_added_col_values = diff.summary.inserted_cols > 0;
    let mut delta = vec![0isize; total + 1];

    for (idx, row) in diff.rows.iter().enumerate() {
        if row.kind == RowKind::Header {
            delta[idx] += 1;
            delta[idx + 1] -= 1;
            continue;
        }
        let has_added_col_val = check_added_col_values
            && row
                .cells
                .iter()
                .any(|c| matches!(c, CellDiff::Inserted(s) if !s.is_empty()));
        let is_changed = row.kind != RowKind::Unchanged || row.is_moved || has_added_col_val;
        if is_changed {
            let start = idx.saturating_sub(options.context_rows);
            let end_excl = idx
                .saturating_add(options.context_rows)
                .min(total - 1)
                .saturating_add(1);
            delta[start] += 1;
            delta[end_excl] -= 1;
        }
    }

    pack_visible_from_delta(&delta, total)
}

/// Computes visible column entries according to `options.show_unchanged_cols` and `options.context_cols`.
///
/// Always retains primary/alignment key columns (`ColumnDiff::is_key`) along with `±options.context_cols`
/// neighbors so folded outputs preserve row identity (`P2-06`), and uses a single row-major pass plus
/// $O(W)$ difference array (`P2-05`).
pub fn compute_visible_cols(diff: &StructuredDiff, options: &CompareOptions) -> Vec<VisibleItem> {
    let total = diff.columns.len();
    if total == 0 {
        return Vec::new();
    }
    if options.show_unchanged_cols {
        return (0..total).map(VisibleItem::Index).collect();
    }

    let mut interesting: Vec<bool> = diff
        .columns
        .iter()
        .map(|col| col.has_schema_change() || col.is_key)
        .collect();

    for row in &diff.rows {
        if matches!(row.kind, RowKind::Inserted | RowKind::Deleted) {
            continue;
        }
        for (col_idx, cell) in row.cells.iter().enumerate() {
            if let Some(flag) = interesting.get_mut(col_idx) {
                if !*flag
                    && matches!(
                        cell,
                        CellDiff::Modified { .. } | CellDiff::Inserted(_) | CellDiff::Deleted(_)
                    )
                {
                    *flag = true;
                }
            }
        }
    }

    let mut delta = vec![0isize; total + 1];
    let mut any_kept = false;
    for (col_idx, &is_int) in interesting.iter().enumerate() {
        if is_int {
            any_kept = true;
            let start = col_idx.saturating_sub(options.context_cols);
            let end_excl = col_idx
                .saturating_add(options.context_cols)
                .min(total - 1)
                .saturating_add(1);
            delta[start] += 1;
            delta[end_excl] -= 1;
        }
    }

    // Fallback when no key or modified column exists (e.g. headerless row insertions/deletions).
    if !any_kept && (diff.summary.has_changes() || diff.columns.iter().any(|c| c.unit.is_matched()))
    {
        let fallback = options.context_cols.max(1).min(total);
        delta[0] += 1;
        delta[fallback] -= 1;
    }

    pack_visible_from_delta(&delta, total)
}

fn pack_visible_from_delta(delta: &[isize], total: usize) -> Vec<VisibleItem> {
    let mut out = Vec::with_capacity(total);
    let mut running = 0isize;
    let mut elided_run = 0usize;

    for (idx, &d) in delta.iter().take(total).enumerate() {
        running += d;
        if running > 0 {
            if elided_run > 0 {
                out.push(VisibleItem::Elided {
                    skipped: elided_run,
                });
                elided_run = 0;
            }
            out.push(VisibleItem::Index(idx));
        } else {
            elided_run += 1;
        }
    }
    if elided_run > 0 {
        out.push(VisibleItem::Elided {
            skipped: elided_run,
        });
    }

    out
}
