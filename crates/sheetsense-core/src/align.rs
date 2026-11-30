use std::cmp::Reverse;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

use rustc_hash::{FxHashMap, FxHashSet, FxHasher};

use crate::index::IndexPair;
use crate::mover::detect_moved_pairs;
use crate::options::{CompareOptions, HeaderMode, MoveDisplayStrategy, Unit};
use crate::table::{
    cells_equal, normalize_cell, numbers_within_epsilon, DenseTable, InternedPair, TableView,
};

/// Validation error returned when caller-supplied [`CompareOptions`] conflict with the input tables
/// (for example, requesting a non-existent, duplicate/ambiguous, or ignored primary key column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// `options.ignore_epsilon` was negative or `NaN`.
    InvalidEpsilon(String),
    /// Explicit `primary_keys` were requested with `HeaderMode::None` or no header row could be resolved.
    PrimaryKeyRequiresHeader {
        /// Requested primary key column name.
        key: String,
    },
    /// A column was listed in both `primary_keys` and `ignored_columns`.
    PrimaryKeyIgnored {
        /// Conflicting column name.
        key: String,
    },
    /// A requested `primary_keys` column was not found in the table header(s).
    PrimaryKeyNotFound {
        /// Missing primary key column name.
        key: String,
    },
    /// A requested `primary_keys` column matched multiple duplicate columns or failed to form a single paired column.
    PrimaryKeyAmbiguous {
        /// Ambiguous primary key column name.
        key: String,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEpsilon(msg) => write!(f, "invalid numeric epsilon: {msg}"),
            Self::PrimaryKeyRequiresHeader { key } => write!(
                f,
                "explicit primary key `{key}` requires a table header row (cannot be used when no header row exists)"
            ),
            Self::PrimaryKeyIgnored { key } => write!(
                f,
                "primary key column `{key}` cannot also be listed in ignored columns"
            ),
            Self::PrimaryKeyNotFound { key } => {
                write!(f, "primary key column `{key}` was not found in table headers")
            }
            Self::PrimaryKeyAmbiguous { key } => write!(
                f,
                "primary key column `{key}` is ambiguous (duplicate header or unpaired across tables)"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Strictly validates caller-supplied [`CompareOptions`] against `left` and `right` tables.
///
/// Verifies:
/// 1. `options.ignore_epsilon` (when `Some`) is finite and non-negative.
/// 2. Every requested `options.primary_keys` column is non-blank, not in `options.ignored_columns`,
///    resolves under an active header row, and uniquely identifies a single column (and single paired
///    column when both tables are non-empty).
pub fn validate_options_for_tables(
    left: &dyn TableView,
    right: &dyn TableView,
    options: &CompareOptions,
) -> Result<(), ConfigError> {
    if let Some(eps) = options.ignore_epsilon {
        if !eps.is_finite() || eps < 0.0 {
            return Err(ConfigError::InvalidEpsilon(format!("{eps}")));
        }
    }

    if options.primary_keys.is_empty() {
        return Ok(());
    }

    let ignored_set: FxHashSet<String> = options
        .ignored_columns
        .iter()
        .map(|s| normalize_cell(s, options.ignore_whitespace, options.ignore_case).into_owned())
        .collect();

    for pk in &options.primary_keys {
        if pk.trim().is_empty() {
            return Err(ConfigError::PrimaryKeyNotFound { key: pk.clone() });
        }
        let pk_norm = normalize_cell(pk, options.ignore_whitespace, options.ignore_case);
        if ignored_set.contains(pk_norm.as_ref()) {
            return Err(ConfigError::PrimaryKeyIgnored { key: pk.clone() });
        }
    }

    let a_empty = left.is_effectively_empty();
    let b_empty = right.is_effectively_empty();
    if a_empty && b_empty {
        return Ok(());
    }

    if matches!(options.header_mode, HeaderMode::None) {
        return Err(ConfigError::PrimaryKeyRequiresHeader {
            key: options.primary_keys[0].clone(),
        });
    }

    if a_empty || b_empty {
        let non_empty = if a_empty { right } else { left };
        let single_hdr = detect_headers(non_empty, non_empty, options);
        let Some(kr) = single_hdr.key_row_left else {
            return Err(ConfigError::PrimaryKeyRequiresHeader {
                key: options.primary_keys[0].clone(),
            });
        };
        let w = non_empty.width();
        for pk in &options.primary_keys {
            if pk.trim().is_empty() {
                return Err(ConfigError::PrimaryKeyNotFound { key: pk.clone() });
            }
            let pk_norm = normalize_cell(pk, options.ignore_whitespace, options.ignore_case);
            let matches_count = (0..w)
                .filter(|&c| {
                    let raw = non_empty.cell(c, kr).unwrap_or("");
                    normalize_cell(raw, options.ignore_whitespace, options.ignore_case) == pk_norm
                })
                .count();
            if matches_count == 0 {
                return Err(ConfigError::PrimaryKeyNotFound { key: pk.clone() });
            }
            if matches_count > 1 {
                return Err(ConfigError::PrimaryKeyAmbiguous { key: pk.clone() });
            }
        }
        return Ok(());
    }

    let hdr = detect_headers(left, right, options);
    let (Some(kr_a), Some(kr_b)) = (hdr.key_row_left, hdr.key_row_right) else {
        return Err(ConfigError::PrimaryKeyRequiresHeader {
            key: options.primary_keys[0].clone(),
        });
    };
    let col_align = align_columns(left, right, &hdr, options);

    let wa = left.width();
    let wb = right.width();
    for pk in &options.primary_keys {
        if pk.trim().is_empty() {
            return Err(ConfigError::PrimaryKeyNotFound { key: pk.clone() });
        }
        let pk_norm = normalize_cell(pk, options.ignore_whitespace, options.ignore_case);
        let cnt_a = (0..wa)
            .filter(|&ca| {
                let raw = left.cell(ca, kr_a).unwrap_or("");
                normalize_cell(raw, options.ignore_whitespace, options.ignore_case) == pk_norm
            })
            .count();
        let cnt_b = (0..wb)
            .filter(|&cb| {
                let raw = right.cell(cb, kr_b).unwrap_or("");
                normalize_cell(raw, options.ignore_whitespace, options.ignore_case) == pk_norm
            })
            .count();

        if cnt_a == 0 && cnt_b == 0 {
            return Err(ConfigError::PrimaryKeyNotFound { key: pk.clone() });
        }
        if cnt_a > 1 || cnt_b > 1 {
            return Err(ConfigError::PrimaryKeyAmbiguous { key: pk.clone() });
        }

        let paired_hits = col_align
            .units_follow
            .iter()
            .enumerate()
            .filter(|&(idx, unit)| {
                if col_align.ignored_flags.get(idx).copied().unwrap_or(false) {
                    return false;
                }
                let Some((ca, cb)) = unit.left.zip(unit.right) else {
                    return false;
                };
                let na = normalize_cell(
                    left.cell(ca, kr_a).unwrap_or(""),
                    options.ignore_whitespace,
                    options.ignore_case,
                );
                let nb = normalize_cell(
                    right.cell(cb, kr_b).unwrap_or(""),
                    options.ignore_whitespace,
                    options.ignore_case,
                );
                let is_renamed = col_align.renamed_flags.get(idx).copied().unwrap_or(false);
                (na == pk_norm && nb == pk_norm) || (is_renamed && (na == pk_norm || nb == pk_norm))
            })
            .count();

        if paired_hits == 0 {
            return Err(ConfigError::PrimaryKeyNotFound { key: pk.clone() });
        }
        if paired_hits > 1 {
            return Err(ConfigError::PrimaryKeyAmbiguous { key: pk.clone() });
        }
    }

    Ok(())
}

/// Complete output of the 4-stage tabular column and row alignment engine.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AlignmentResult {
    /// Primary column-name header row index in the left (old) table, if detected or configured.
    pub key_row_left: Option<usize>,
    /// Primary column-name header row index in the right (new) table, if detected or configured.
    pub key_row_right: Option<usize>,
    /// Number of frozen header rows (`0..frozen_rows_left`) at the top of the left table.
    pub frozen_rows_left: usize,
    /// Number of frozen header rows (`0..frozen_rows_right`) at the top of the right table.
    pub frozen_rows_right: usize,
    /// Unified column alignment units ordered under `MoveDisplayStrategy::FollowTarget`.
    pub col_units_follow: Vec<Unit>,
    /// Per-column flag indicating whether the column in `col_units_follow` moved.
    pub col_moved_flags: Vec<bool>,
    /// Per-column flag indicating whether the column in `col_units_follow` was renamed.
    pub col_renamed_flags: Vec<bool>,
    /// Per-column flag indicating whether the column in `col_units_follow` is excluded via `ignored_columns`.
    pub col_ignored_flags: Vec<bool>,
    /// Per-column flag indicating whether the column served as an explicit or primary heuristic key.
    #[cfg_attr(feature = "serde", serde(default))]
    pub col_key_flags: Vec<bool>,
    /// Unified row alignment units (frozen headers followed by data rows) under `FollowTarget`.
    pub row_units_follow: Vec<Unit>,
    /// Per-row flag indicating whether the row in `row_units_follow` moved.
    pub row_moved_flags: Vec<bool>,
    /// Per-row flag indicating whether the row in `row_units_follow` belongs to the frozen header zone.
    pub row_is_header: Vec<bool>,
}

impl AlignmentResult {
    fn empty() -> Self {
        Self {
            key_row_left: None,
            key_row_right: None,
            frozen_rows_left: 0,
            frozen_rows_right: 0,
            col_units_follow: Vec::new(),
            col_moved_flags: Vec::new(),
            col_renamed_flags: Vec::new(),
            col_ignored_flags: Vec::new(),
            col_key_flags: Vec::new(),
            row_units_follow: Vec::new(),
            row_moved_flags: Vec::new(),
            row_is_header: Vec::new(),
        }
    }
}

/// Merges right-present alignment units (`remotes`, sorted by `right` ascending) with pure deletions
/// (`locals`, sorted by `left` ascending) using the Stationary-Barrier rule.
///
/// A deleted unit `locals[at_l]` is emitted before `remotes[at_r]` **only** when `remotes[at_r]`
/// is a stationary (`!is_moved`) bilateral match whose `left` index strictly exceeds `locals[at_l].left`.
/// This prevents an upward-moved row/column (e.g. row 100 moved to row 2) from prematurely dragging
/// intermediate deleted rows (e.g. deleted row 50) upward with it.
pub fn stationary_barrier_merge(
    remotes: &[(Unit, bool)],
    locals: &[Unit],
) -> (Vec<Unit>, Vec<bool>) {
    let total = remotes.len().saturating_add(locals.len());
    let mut units = Vec::with_capacity(total);
    let mut moved_flags = Vec::with_capacity(total);

    let mut at_r = 0usize;
    let mut at_l = 0usize;

    while let (Some(&(ur, is_moved)), Some(&ul)) = (remotes.get(at_r), locals.get(at_l)) {
        let emit_local = !is_moved
            && match (ur.left, ul.left) {
                (Some(l_r), Some(l_l)) => l_r > l_l,
                _ => false,
            };
        if emit_local {
            units.push(ul);
            moved_flags.push(false);
            at_l += 1;
        } else {
            units.push(ur);
            moved_flags.push(is_moved);
            at_r += 1;
        }
    }

    if let Some(rest_r) = remotes.get(at_r..) {
        for &(ur, is_moved) in rest_r {
            units.push(ur);
            moved_flags.push(is_moved);
        }
    }

    if let Some(rest_l) = locals.get(at_l..) {
        for &ul in rest_l {
            units.push(ul);
            moved_flags.push(false);
        }
    }

    (units, moved_flags)
}

fn is_strictly_monotonic_both_sides(units: &[Unit]) -> bool {
    let mut prev_l: Option<usize> = None;
    let mut prev_r: Option<usize> = None;
    for u in units {
        if let Some(l) = u.left {
            if prev_l.is_some_and(|pl| l <= pl) {
                return false;
            }
            prev_l = Some(l);
        }
        if let Some(r) = u.right {
            if prev_r.is_some_and(|pr| r <= pr) {
                return false;
            }
            prev_r = Some(r);
        }
    }
    true
}

/// Adapts a `FollowTarget` unit sequence into the requested `MoveDisplayStrategy`.
///
/// - `MoveDisplayStrategy::FollowTarget`: clones the unified units and moved flags directly.
/// - `MoveDisplayStrategy::SplitDeleteInsert`: decomposes any moved or order-crossing bilateral
///   units `(Some(l), Some(r))` into `Unit::deleted(l)` and `Unit::inserted(r)`, re-sorts
///   `remotes` by `right` and `locals` by `left`, and runs `stationary_barrier_merge`.
///   Guarantees both left and right physical indices in the output are strictly monotonic even
///   when `moved_flags` was cleared under `ordered == false`.
pub fn units_for_strategy(
    units_follow: &[Unit],
    moved_flags: &[bool],
    strategy: MoveDisplayStrategy,
) -> (Vec<Unit>, Vec<bool>) {
    match strategy {
        MoveDisplayStrategy::FollowTarget => {
            let flags = (0..units_follow.len())
                .map(|i| moved_flags.get(i).copied().unwrap_or(false))
                .collect();
            (units_follow.to_vec(), flags)
        }
        MoveDisplayStrategy::SplitDeleteInsert => {
            let has_explicit_moves = moved_flags.iter().any(|&m| m);
            if !has_explicit_moves && is_strictly_monotonic_both_sides(units_follow) {
                return (units_follow.to_vec(), vec![false; units_follow.len()]);
            }

            let mut pairs_by_right: Vec<(usize, usize)> = units_follow
                .iter()
                .filter_map(|u| u.left.zip(u.right))
                .collect();
            pairs_by_right.sort_by_key(|&(_, r)| r);
            let detected_crossing = detect_moved_pairs(&pairs_by_right);

            let mut crossing_set: FxHashSet<(usize, usize)> = FxHashSet::default();
            for (&pair, &is_cross) in pairs_by_right.iter().zip(&detected_crossing) {
                if is_cross {
                    crossing_set.insert(pair);
                }
            }
            for (i, &unit) in units_follow.iter().enumerate() {
                if moved_flags.get(i).copied().unwrap_or(false) {
                    if let (Some(l), Some(r)) = (unit.left, unit.right) {
                        crossing_set.insert((l, r));
                    }
                }
            }

            let mut remotes: Vec<(Unit, bool)> = Vec::with_capacity(units_follow.len());
            let mut locals: Vec<Unit> = Vec::new();

            for &unit in units_follow {
                if let (Some(l), Some(r)) = (unit.left, unit.right) {
                    if crossing_set.contains(&(l, r)) {
                        remotes.push((Unit::inserted(r), false));
                        locals.push(Unit::deleted(l));
                        continue;
                    }
                }
                if unit.right.is_some() {
                    remotes.push((unit, false));
                } else if let Some(l) = unit.left {
                    locals.push(Unit::deleted(l));
                }
            }

            remotes.sort_by_key(|(u, _)| u.right.unwrap_or(usize::MAX));
            locals.sort_by_key(|u| u.left.unwrap_or(usize::MAX));

            stationary_barrier_merge(&remotes, &locals)
        }
    }
}

/// Aligns two tables across all 4 SheetSense stages:
/// 0. Empty / degenerate boundary short-circuit.
/// 1. Header detection (including Luban `##` multi-row metadata freezing) & two-level column alignment.
/// 2. Multi-subset high-cardinality unique key indexing with `f64` quality gating.
/// 3. 4-pass forward/backward neighbor propagation (+ unordered matching fallback when `!ordered`).
/// 4. Minimum-block `Mover` detection + `stationary_barrier_merge` unified ordering.
pub fn align_tables(
    left: &dyn TableView,
    right: &dyn TableView,
    options: &CompareOptions,
) -> AlignmentResult {
    // Stage 0: Empty short-circuit
    let a_empty = left.is_effectively_empty();
    let b_empty = right.is_effectively_empty();
    if a_empty && b_empty {
        return AlignmentResult::empty();
    }
    if a_empty {
        let wb = right.width();
        let hb = right.height();
        return AlignmentResult {
            key_row_left: None,
            key_row_right: None,
            frozen_rows_left: 0,
            frozen_rows_right: 0,
            col_units_follow: (0..wb).map(Unit::inserted).collect(),
            col_moved_flags: vec![false; wb],
            col_renamed_flags: vec![false; wb],
            col_ignored_flags: vec![false; wb],
            col_key_flags: vec![false; wb],
            row_units_follow: (0..hb).map(Unit::inserted).collect(),
            row_moved_flags: vec![false; hb],
            row_is_header: vec![false; hb],
        };
    }
    if b_empty {
        let wa = left.width();
        let ha = left.height();
        return AlignmentResult {
            key_row_left: None,
            key_row_right: None,
            frozen_rows_left: 0,
            frozen_rows_right: 0,
            col_units_follow: (0..wa).map(Unit::deleted).collect(),
            col_moved_flags: vec![false; wa],
            col_renamed_flags: vec![false; wa],
            col_ignored_flags: vec![false; wa],
            col_key_flags: vec![false; wa],
            row_units_follow: (0..ha).map(Unit::deleted).collect(),
            row_moved_flags: vec![false; ha],
            row_is_header: vec![false; ha],
        };
    }

    // Stage 1: Header detection & Two-level column alignment
    let hdr = detect_headers(left, right, options);
    let col_align = align_columns(left, right, &hdr, options);

    // Stage 2a: Frozen header row alignment
    let hdr_row_units = align_frozen_header_rows(&hdr, left, right, options);
    let hdr_len = hdr_row_units.len();

    // Stages 2b, 3, 4: Data row alignment & unified ordering
    let (data_row_units, data_row_moved, used_key_cols) =
        align_data_rows(left, right, &hdr, &col_align, options);

    let key_pair_set: FxHashSet<(usize, usize)> = used_key_cols.into_iter().collect();
    let col_key_flags: Vec<bool> = col_align
        .units_follow
        .iter()
        .map(|u| match (u.left, u.right) {
            (Some(ca), Some(cb)) => key_pair_set.contains(&(ca, cb)),
            _ => false,
        })
        .collect();

    let total_rows = hdr_len.saturating_add(data_row_units.len());
    let mut row_units_follow = Vec::with_capacity(total_rows);
    let mut row_moved_flags = Vec::with_capacity(total_rows);
    let mut row_is_header = Vec::with_capacity(total_rows);

    for unit in hdr_row_units {
        row_units_follow.push(unit);
        row_moved_flags.push(false);
        row_is_header.push(true);
    }
    for (unit, is_moved) in data_row_units.into_iter().zip(data_row_moved) {
        row_units_follow.push(unit);
        row_moved_flags.push(is_moved);
        row_is_header.push(false);
    }

    AlignmentResult {
        key_row_left: hdr.key_row_left,
        key_row_right: hdr.key_row_right,
        frozen_rows_left: hdr.frozen_rows_left,
        frozen_rows_right: hdr.frozen_rows_right,
        col_units_follow: col_align.units_follow,
        col_moved_flags: col_align.moved_flags,
        col_renamed_flags: col_align.renamed_flags,
        col_ignored_flags: col_align.ignored_flags,
        col_key_flags,
        row_units_follow,
        row_moved_flags,
        row_is_header,
    }
}

#[derive(Debug, Clone, Copy)]
struct HeaderDetection {
    key_row_left: Option<usize>,
    key_row_right: Option<usize>,
    frozen_rows_left: usize,
    frozen_rows_right: usize,
}

#[derive(Debug, Clone, Default)]
enum ColOccurrence {
    #[default]
    Absent,
    Unique(usize),
    Duplicate(Vec<usize>),
}

impl ColOccurrence {
    fn record(&mut self, col: usize) {
        match self {
            Self::Absent => *self = Self::Unique(col),
            Self::Unique(first) => *self = Self::Duplicate(vec![*first, col]),
            Self::Duplicate(cols) => cols.push(col),
        }
    }

    fn count(&self) -> usize {
        match self {
            Self::Absent => 0,
            Self::Unique(_) => 1,
            Self::Duplicate(cols) => cols.len(),
        }
    }
}

#[derive(Debug)]
struct RowHeaderProfile {
    occ: FxHashMap<String, ColOccurrence>,
    populated: usize,
    first_populated_col: Option<usize>,
    has_numeric: bool,
    has_digit_cell: bool,
    has_whitespace_cell: bool,
    has_colon_cell: bool,
    all_clean_ident: bool,
    all_lowercase_ident: bool,
    starts_with_meta: bool,
}

fn is_pure_number(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty()
        && trimmed.bytes().any(|b| b.is_ascii_digit())
        && trimmed.parse::<f64>().is_ok_and(|v| v.is_finite())
}

fn is_clean_header_token(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && !trimmed.chars().any(char::is_whitespace)
        && !trimmed.bytes().any(|b| b.is_ascii_digit())
        && !trimmed.contains(':')
        && !trimmed.contains('/')
        && trimmed.chars().any(char::is_alphabetic)
}

fn is_lowercase_ident_token(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        && trimmed.bytes().any(|b| b.is_ascii_lowercase())
}

fn row_followed_by_numeric(table: &dyn TableView, row: usize, meta_pfx: Option<&str>) -> bool {
    let next_r = row.saturating_add(1);
    if next_r >= table.height() {
        return false;
    }
    if meta_pfx.is_some_and(|pfx| col0_starts_with_prefix(table, next_r, pfx)) {
        return false;
    }
    (0..table.width()).any(|c| table.cell(c, next_r).is_some_and(is_pure_number))
}

fn row_populated_count(table: &dyn TableView, row: usize) -> usize {
    if row >= table.height() {
        return 0;
    }
    (0..table.width())
        .filter(|&c| table.cell(c, row).is_some_and(|s| !s.trim().is_empty()))
        .count()
}

fn col0_starts_with_prefix(table: &dyn TableView, row: usize, prefix: &str) -> bool {
    !prefix.is_empty()
        && table
            .cell(0, row)
            .is_some_and(|s| s.trim_start().starts_with(prefix))
}

fn build_row_profile(
    table: &dyn TableView,
    row: usize,
    meta_prefix: Option<&str>,
    options: &CompareOptions,
) -> RowHeaderProfile {
    let w = table.width();
    let mut occ: FxHashMap<String, ColOccurrence> = FxHashMap::default();
    let mut populated = 0usize;
    let mut first_populated_col: Option<usize> = None;
    let mut has_numeric = false;
    let mut has_digit_cell = false;
    let mut has_whitespace_cell = false;
    let mut has_colon_cell = false;
    let mut all_clean_ident = true;
    let mut all_lowercase_ident = true;

    for col in 0..w {
        let raw = table.cell(col, row).unwrap_or("");
        let norm = normalize_cell(raw, options.ignore_whitespace, options.ignore_case);
        let trimmed = raw.trim();
        if !norm.trim().is_empty() {
            if first_populated_col.is_none() {
                first_populated_col = Some(col);
            }
            populated += 1;
            if is_pure_number(raw) {
                has_numeric = true;
            }
            if trimmed.bytes().any(|b| b.is_ascii_digit()) {
                has_digit_cell = true;
            }
            if trimmed.chars().any(char::is_whitespace) {
                has_whitespace_cell = true;
            }
            if trimmed.contains(':') {
                has_colon_cell = true;
            }
            if !is_clean_header_token(trimmed) {
                all_clean_ident = false;
            }
            if !is_lowercase_ident_token(trimmed) {
                all_lowercase_ident = false;
            }
            occ.entry(norm.into_owned()).or_default().record(col);
        }
    }

    if populated == 0 {
        all_clean_ident = false;
        all_lowercase_ident = false;
    }

    let starts_with_meta = meta_prefix.is_some_and(|pfx| col0_starts_with_prefix(table, row, pfx));

    RowHeaderProfile {
        occ,
        populated,
        first_populated_col,
        has_numeric,
        has_digit_cell,
        has_whitespace_cell,
        has_colon_cell,
        all_clean_ident,
        all_lowercase_ident,
        starts_with_meta,
    }
}

fn extend_meta_frozen_rows(
    table: &dyn TableView,
    key_row: usize,
    height: usize,
    meta_prefix: Option<&str>,
) -> usize {
    let mut hdr_end = key_row.saturating_add(1).min(height);
    if let Some(pfx) = meta_prefix.filter(|s| !s.is_empty()) {
        while hdr_end < height && col0_starts_with_prefix(table, hdr_end, pfx) {
            hdr_end += 1;
        }
    }
    hdr_end
}

fn detect_headers(
    left: &dyn TableView,
    right: &dyn TableView,
    options: &CompareOptions,
) -> HeaderDetection {
    let ha = left.height();
    let hb = right.height();

    match &options.header_mode {
        HeaderMode::None => HeaderDetection {
            key_row_left: None,
            key_row_right: None,
            frozen_rows_left: 0,
            frozen_rows_right: 0,
        },
        &HeaderMode::SingleRow(r) => {
            let kr_a = (r < ha).then_some(r);
            let kr_b = (r < hb).then_some(r);
            HeaderDetection {
                key_row_left: kr_a,
                key_row_right: kr_b,
                frozen_rows_left: if kr_a.is_some() { r + 1 } else { 0 },
                frozen_rows_right: if kr_b.is_some() { r + 1 } else { 0 },
            }
        }
        &HeaderMode::MultiRow {
            key_row,
            frozen_rows,
        } => {
            let kr_a = (key_row < ha).then_some(key_row);
            let kr_b = (key_row < hb).then_some(key_row);
            let min_a = if kr_a.is_some() {
                frozen_rows.max(key_row.saturating_add(1))
            } else {
                frozen_rows
            };
            let min_b = if kr_b.is_some() {
                frozen_rows.max(key_row.saturating_add(1))
            } else {
                frozen_rows
            };
            HeaderDetection {
                key_row_left: kr_a,
                key_row_right: kr_b,
                frozen_rows_left: min_a.min(ha),
                frozen_rows_right: min_b.min(hb),
            }
        }
        HeaderMode::Auto { meta_prefix } => {
            const AUTO_HEADER_SCAN_ROWS: usize = 12;
            let meta_pfx = meta_prefix.as_deref().filter(|s| !s.is_empty());
            let scan_a = AUTO_HEADER_SCAN_ROWS.min(ha);
            let scan_b = AUTO_HEADER_SCAN_ROWS.min(hb);
            if scan_a == 0 || scan_b == 0 {
                return HeaderDetection {
                    key_row_left: None,
                    key_row_right: None,
                    frozen_rows_left: 0,
                    frozen_rows_right: 0,
                };
            }

            let wa = left.width();
            let wb = right.width();
            let profiles_a: Vec<RowHeaderProfile> = (0..scan_a)
                .map(|ra| build_row_profile(left, ra, meta_pfx, options))
                .collect();
            let profiles_b: Vec<RowHeaderProfile> = (0..scan_b)
                .map(|rb| build_row_profile(right, rb, meta_pfx, options))
                .collect();

            let is_preamble_banner = |p: &RowHeaderProfile, width: usize| -> bool {
                if p.populated == 0 {
                    return true;
                }
                if p.starts_with_meta || width < 2 {
                    return false;
                }
                if p.populated == 1 {
                    // In 2-column tables, `["", "col_name"]` is a standard unnamed-index header
                    // (e.g. Pandas CSV export), NOT a left-aligned title banner (`["Title", ""]`).
                    if width == 2 && p.first_populated_col == Some(1) {
                        return false;
                    }
                    return true;
                }
                false
            };

            let first_hdr_a = profiles_a
                .iter()
                .position(|p| !is_preamble_banner(p, wa) && !p.has_numeric && p.populated > 0);
            let first_hdr_b = profiles_b
                .iter()
                .position(|p| !is_preamble_banner(p, wb) && !p.has_numeric && p.populated > 0);

            let followed_num_a: Vec<bool> = (0..scan_a)
                .map(|ra| row_followed_by_numeric(left, ra, meta_pfx))
                .collect();
            let followed_num_b: Vec<bool> = (0..scan_b)
                .map(|rb| row_followed_by_numeric(right, rb, meta_pfx))
                .collect();
            let next_pop_a: Vec<usize> = (0..scan_a)
                .map(|ra| row_populated_count(left, ra.saturating_add(1)))
                .collect();
            let next_pop_b: Vec<usize> = (0..scan_b)
                .map(|rb| row_populated_count(right, rb.saturating_add(1)))
                .collect();

            #[derive(Debug, Clone, Copy)]
            struct PairMetrics {
                ra: usize,
                rb: usize,
                ct: usize,
                dup_matches: usize,
                matched_non_numeric: usize,
                has_numeric: bool,
            }

            let mut candidates: Vec<PairMetrics> = Vec::with_capacity(scan_a * scan_b);
            for (ra, pa) in profiles_a.iter().enumerate() {
                for (rb, pb) in profiles_b.iter().enumerate() {
                    let mut ct = 0usize;
                    let mut dup_matches = 0usize;
                    let mut matched_non_numeric = 0usize;
                    for (name, occ_a) in &pa.occ {
                        let occ_b = pb.occ.get(name).unwrap_or(&ColOccurrence::Absent);
                        let cnt_a = occ_a.count();
                        let cnt_b = occ_b.count();
                        if cnt_a > 0 && cnt_b > 0 {
                            let m = cnt_a.min(cnt_b);
                            if !is_pure_number(name) {
                                matched_non_numeric += m;
                            }
                            if matches!(
                                (occ_a, occ_b),
                                (ColOccurrence::Unique(_), ColOccurrence::Unique(_))
                            ) {
                                ct += 1;
                            } else {
                                dup_matches += m;
                            }
                        }
                    }
                    candidates.push(PairMetrics {
                        ra,
                        rb,
                        ct,
                        dup_matches,
                        matched_non_numeric,
                        has_numeric: pa.has_numeric || pb.has_numeric,
                    });
                }
            }

            let chosen_pair: Option<(usize, usize)> = if let (Some(fa), Some(fb)) =
                (first_hdr_a, first_hdr_b)
            {
                let pa_f = &profiles_a[fa];
                let pb_f = &profiles_b[fb];
                let cand_ff = candidates.iter().find(|c| c.ra == fa && c.rb == fb);
                let meta_match = (pa_f.starts_with_meta || pb_f.starts_with_meta)
                    && cand_ff.is_some_and(|cff| cff.matched_non_numeric >= 1);

                let is_kv_boundary_override = |c: &PairMetrics, cff_matched: usize| -> bool {
                    if c.ra < fa
                        || c.rb < fb
                        || (c.ra == fa && c.rb == fb)
                        || c.has_numeric
                        || c.matched_non_numeric < 2
                        || c.dup_matches > 0
                    {
                        return false;
                    }
                    if !(followed_num_a[c.ra] && followed_num_b[c.rb]) {
                        return false;
                    }
                    let shifted_not_at_num =
                        (c.ra == fa || !followed_num_a[fa]) && (c.rb == fb || !followed_num_b[fb]);
                    if !shifted_not_at_num {
                        return false;
                    }
                    let pa_c = &profiles_a[c.ra];
                    let pb_c = &profiles_b[c.rb];
                    if !(pa_c.all_clean_ident && pb_c.all_clean_ident) {
                        return false;
                    }
                    let left_strong = c.ra > fa
                        && (pa_f.has_digit_cell
                            || pa_f.has_colon_cell
                            || (next_pop_a[c.ra] > 0
                                && pa_f.populated != next_pop_a[c.ra]
                                && pa_c.populated == next_pop_a[c.ra]));
                    let right_strong = c.rb > fb
                        && (pb_f.has_digit_cell
                            || pb_f.has_colon_cell
                            || (next_pop_b[c.rb] > 0
                                && pb_f.populated != next_pop_b[c.rb]
                                && pb_c.populated == next_pop_b[c.rb]));
                    let has_ws_preamble = (c.ra > fa && pa_f.has_whitespace_cell)
                        || (c.rb > fb && pb_f.has_whitespace_cell);
                    let kv_text_preamble = has_ws_preamble
                        && pa_c.all_lowercase_ident
                        && pb_c.all_lowercase_ident
                        && pa_c.populated >= 3
                        && pb_c.populated >= 3;
                    let stronger_exact_match = c.matched_non_numeric > cff_matched
                        && c.ct >= pa_c.populated.min(pb_c.populated)
                        && has_ws_preamble;
                    left_strong || right_strong || kv_text_preamble || stronger_exact_match
                };

                if meta_match {
                    Some((fa, fb))
                } else if let Some(cff) =
                    cand_ff.filter(|cff| cff.matched_non_numeric >= 1 && !cff.has_numeric)
                {
                    let wider_later_exists = candidates.iter().any(|c| {
                        c.ra >= fa
                            && c.rb >= fb
                            && (c.ra > fa || c.rb > fb)
                            && !c.has_numeric
                            && c.matched_non_numeric > cff.matched_non_numeric
                            && (profiles_a[c.ra].populated > pa_f.populated
                                || profiles_b[c.rb].populated > pb_f.populated)
                    });
                    let best_kv_boundary = candidates
                        .iter()
                        .filter(|c| is_kv_boundary_override(c, cff.matched_non_numeric))
                        .max_by_key(|c| {
                            (
                                c.matched_non_numeric,
                                c.ct,
                                Reverse(c.ra + c.rb),
                                Reverse(c.ra),
                                Reverse(c.rb),
                            )
                        })
                        .map(|c| (c.ra, c.rb));

                    if !wider_later_exists && best_kv_boundary.is_none() {
                        Some((fa, fb))
                    } else if let Some(kv_pair) = best_kv_boundary {
                        Some(kv_pair)
                    } else {
                        candidates
                            .iter()
                            .filter(|c| {
                                if c.matched_non_numeric == 0 || c.has_numeric {
                                    return false;
                                }
                                if c.ra < fa || c.rb < fb {
                                    return false;
                                }
                                if c.ra > fa
                                    && c.rb > fb
                                    && profiles_a[c.ra].populated <= pa_f.populated
                                    && profiles_b[c.rb].populated <= pb_f.populated
                                {
                                    return false;
                                }
                                true
                            })
                            .max_by_key(|c| {
                                (
                                    c.matched_non_numeric,
                                    c.ct,
                                    c.dup_matches,
                                    Reverse(c.ra + c.rb),
                                    Reverse(c.ra),
                                    Reverse(c.rb),
                                )
                            })
                            .map(|c| (c.ra, c.rb))
                            .or(Some((fa, fb)))
                    }
                } else {
                    candidates
                        .iter()
                        .filter(|c| {
                            if c.matched_non_numeric == 0 || c.has_numeric {
                                return false;
                            }
                            // Preamble banner/blank/numeric rows `< fa` or `< fb` must never
                            // beat `(fa, fb)` as `key_row` (N-12b).
                            if c.ra < fa || c.rb < fb {
                                return false;
                            }
                            // Guard against identical textual data rows `(ra > fa && rb > fb)`
                            // masquerading as headers when both sides already have full-width
                            // or single-empty-col (e.g., unnamed index / trailing blank)
                            // non-numeric headers whose column names were all renamed (N-12a).
                            if c.ra > fa && c.rb > fb {
                                let first_nearly_full = pa_f.populated.saturating_add(1) >= wa
                                    && pb_f.populated.saturating_add(1) >= wb;
                                let same_or_narrower = profiles_a[c.ra].populated <= pa_f.populated
                                    && profiles_b[c.rb].populated <= pb_f.populated;
                                let c_is_kv_boundary = is_kv_boundary_override(c, 0);
                                if (same_or_narrower || first_nearly_full) && !c_is_kv_boundary {
                                    return false;
                                }
                            }
                            true
                        })
                        .max_by_key(|c| {
                            (
                                is_kv_boundary_override(c, 0),
                                c.matched_non_numeric,
                                c.ct,
                                c.dup_matches,
                                Reverse(c.ra + c.rb),
                                Reverse(c.ra),
                                Reverse(c.rb),
                            )
                        })
                        .map(|c| (c.ra, c.rb))
                        .or(Some((fa, fb)))
                }
            } else {
                candidates
                    .iter()
                    .filter(|c| c.matched_non_numeric >= 1 && !c.has_numeric)
                    .max_by_key(|c| {
                        (
                            c.matched_non_numeric,
                            c.ct,
                            c.dup_matches,
                            Reverse(c.ra + c.rb),
                            Reverse(c.ra),
                            Reverse(c.rb),
                        )
                    })
                    .map(|c| (c.ra, c.rb))
            };

            if let Some((ra_best, rb_best)) = chosen_pair {
                let ha_hdr = extend_meta_frozen_rows(left, ra_best, ha, meta_pfx);
                let hb_hdr = extend_meta_frozen_rows(right, rb_best, hb, meta_pfx);
                HeaderDetection {
                    key_row_left: Some(ra_best),
                    key_row_right: Some(rb_best),
                    frozen_rows_left: ha_hdr,
                    frozen_rows_right: hb_hdr,
                }
            } else {
                HeaderDetection {
                    key_row_left: None,
                    key_row_right: None,
                    frozen_rows_left: 0,
                    frozen_rows_right: 0,
                }
            }
        }
    }
}

struct ColumnAlignment {
    units_follow: Vec<Unit>,
    moved_flags: Vec<bool>,
    renamed_flags: Vec<bool>,
    ignored_flags: Vec<bool>,
}

struct ColumnDataRange<'a> {
    left: &'a dyn TableView,
    ha_hdr: usize,
    ha: usize,
    right: &'a dyn TableView,
    hb_hdr: usize,
    hb: usize,
    options: &'a CompareOptions,
}

/// Computes the non-empty cell data overlap ratio in `f64` between column `ca` of `left`
/// and column `cb` of `right` over their respective data regions.
fn column_data_overlap_ratio(ctx: &ColumnDataRange<'_>, ca: usize, cb: usize) -> f64 {
    let mut non_empty_a = 0usize;
    let mut multiset_a: FxHashMap<String, Vec<&str>> = FxHashMap::default();

    for ra in ctx.ha_hdr..ctx.ha {
        let raw = ctx.left.cell(ca, ra).unwrap_or("");
        let norm = normalize_cell(raw, ctx.options.ignore_whitespace, ctx.options.ignore_case);
        if !norm.trim().is_empty() {
            non_empty_a += 1;
            multiset_a.entry(norm.into_owned()).or_default().push(raw);
        }
    }

    let mut non_empty_b = 0usize;
    let mut multiset_overlap = 0usize;
    let mut unmatched_b: Vec<&str> = Vec::new();
    for rb in ctx.hb_hdr..ctx.hb {
        let raw = ctx.right.cell(cb, rb).unwrap_or("");
        let norm = normalize_cell(raw, ctx.options.ignore_whitespace, ctx.options.ignore_case);
        if !norm.trim().is_empty() {
            non_empty_b += 1;
            if let Some(vec_a) = multiset_a.get_mut(norm.as_ref()) {
                if vec_a.pop().is_some() {
                    multiset_overlap += 1;
                    continue;
                }
            }
            if ctx.options.ignore_epsilon.is_some() {
                unmatched_b.push(raw);
            }
        }
    }

    let max_non_empty = non_empty_a.max(non_empty_b);
    if max_non_empty == 0 {
        return 0.0_f64;
    }

    if let Some(eps) = ctx
        .options
        .ignore_epsilon
        .filter(|e| !e.is_nan() && *e >= 0.0)
    {
        if !unmatched_b.is_empty() {
            let mut nums_a: Vec<(f64, &str)> = multiset_a
                .values()
                .flat_map(|v| v.iter().copied())
                .filter_map(|s| {
                    s.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .map(|f| (f, s))
                })
                .collect();
            let mut nums_b: Vec<(f64, &str)> = unmatched_b
                .into_iter()
                .filter_map(|s| {
                    s.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .map(|f| (f, s))
                })
                .collect();

            nums_a.sort_by(|a, b| a.0.total_cmp(&b.0));
            nums_b.sort_by(|a, b| a.0.total_cmp(&b.0));

            let mut ia = 0usize;
            let mut ib = 0usize;
            while ia < nums_a.len() && ib < nums_b.len() {
                let (fa, sa) = nums_a[ia];
                let (fb, sb) = nums_b[ib];
                if numbers_within_epsilon(sa, sb, eps) {
                    multiset_overlap += 1;
                    ia += 1;
                    ib += 1;
                } else if fa < fb {
                    ia += 1;
                } else {
                    ib += 1;
                }
            }
        }
    }

    let common_rows = ctx
        .ha
        .saturating_sub(ctx.ha_hdr)
        .min(ctx.hb.saturating_sub(ctx.hb_hdr));
    let mut pos_matches = 0usize;
    for offset in 0..common_rows {
        let ra = ctx.ha_hdr + offset;
        let rb = ctx.hb_hdr + offset;
        let sa = ctx.left.cell(ca, ra).unwrap_or("");
        let sb = ctx.right.cell(cb, rb).unwrap_or("");
        let norm_a = normalize_cell(sa, ctx.options.ignore_whitespace, ctx.options.ignore_case);
        if !norm_a.trim().is_empty() && cells_equal(sa, sb, ctx.options) {
            pos_matches += 1;
        }
    }

    let denom = max_non_empty as f64;
    let pos_ratio = (pos_matches as f64) / denom;
    let multiset_ratio = (multiset_overlap as f64) / denom;
    pos_ratio.max(multiset_ratio)
}

fn align_columns(
    left: &dyn TableView,
    right: &dyn TableView,
    hdr: &HeaderDetection,
    options: &CompareOptions,
) -> ColumnAlignment {
    let wa = left.width();
    let wb = right.width();
    let ha = left.height();
    let hb = right.height();

    let mut col_a_to_b: Vec<Option<usize>> = vec![None; wa];
    let mut col_b_to_a: Vec<Option<usize>> = vec![None; wb];
    let mut renamed_b: Vec<bool> = vec![false; wb];

    let data_ctx = ColumnDataRange {
        left,
        ha_hdr: hdr.frozen_rows_left,
        ha,
        right,
        hb_hdr: hdr.frozen_rows_right,
        hb,
        options,
    };

    let names_a: Option<Vec<String>> = hdr.key_row_left.map(|kr_a| {
        (0..wa)
            .map(|ca| {
                let raw = left.cell(ca, kr_a).unwrap_or("");
                normalize_cell(raw, options.ignore_whitespace, options.ignore_case).into_owned()
            })
            .collect()
    });
    let names_b: Option<Vec<String>> = hdr.key_row_right.map(|kr_b| {
        (0..wb)
            .map(|cb| {
                let raw = right.cell(cb, kr_b).unwrap_or("");
                normalize_cell(raw, options.ignore_whitespace, options.ignore_case).into_owned()
            })
            .collect()
    });

    if let (Some(na), Some(nb), Some(kr_a), Some(kr_b)) =
        (&names_a, &names_b, hdr.key_row_left, hdr.key_row_right)
    {
        // Level 1: Exact unique non-empty header name matching.
        let mut occ_a: FxHashMap<&str, ColOccurrence> = FxHashMap::default();
        let mut occ_b: FxHashMap<&str, ColOccurrence> = FxHashMap::default();

        for (ca, name) in na.iter().enumerate() {
            if !name.trim().is_empty() {
                occ_a.entry(name.as_str()).or_default().record(ca);
            }
        }
        for (cb, name) in nb.iter().enumerate() {
            if !name.trim().is_empty() {
                occ_b.entry(name.as_str()).or_default().record(cb);
            }
        }

        for (ca, name) in na.iter().enumerate() {
            if !name.trim().is_empty() {
                if let (Some(&ColOccurrence::Unique(_)), Some(&ColOccurrence::Unique(cb))) =
                    (occ_a.get(name.as_str()), occ_b.get(name.as_str()))
                {
                    if let (Some(slot_a), Some(slot_b)) =
                        (col_a_to_b.get_mut(ca), col_b_to_a.get_mut(cb))
                    {
                        *slot_a = Some(cb);
                        *slot_b = Some(ca);
                    }
                }
            }
        }

        // Level 2: Stationary-anchor gap fallback (prevents inverted gap bounds when a column moved).
        let mut level1_pairs: Vec<(usize, usize)> = Vec::new();
        for (cb, maybe_ca) in col_b_to_a.iter().copied().enumerate() {
            if let Some(ca) = maybe_ca {
                level1_pairs.push((ca, cb));
            }
        }
        let level1_moved = detect_moved_pairs(&level1_pairs);
        let stationary_anchors: Vec<(usize, usize)> = level1_pairs
            .into_iter()
            .zip(level1_moved)
            .filter_map(|(pair, is_moved)| (!is_moved).then_some(pair))
            .collect();

        let mut start_a = 0usize;
        let mut start_b = 0usize;
        for (anc_a, anc_b) in stationary_anchors
            .into_iter()
            .chain(std::iter::once((wa, wb)))
        {
            let gap_a: Vec<usize> = (start_a..anc_a)
                .filter(|&ca| col_a_to_b.get(ca).copied().flatten().is_none())
                .collect();
            let gap_b: Vec<usize> = (start_b..anc_b)
                .filter(|&cb| col_b_to_a.get(cb).copied().flatten().is_none())
                .collect();

            // 2.1: Pair same-name columns (including duplicate names and empty `""` headers) in relative order.
            let mut queues_b: FxHashMap<&str, VecDeque<usize>> = FxHashMap::default();
            for &cb in &gap_b {
                if let Some(name) = nb.get(cb) {
                    queues_b.entry(name.as_str()).or_default().push_back(cb);
                }
            }
            for &ca in &gap_a {
                if let Some(name) = na.get(ca) {
                    if let Some(q) = queues_b.get_mut(name.as_str()) {
                        if let Some(cb) = q.pop_front() {
                            if let (Some(slot_a), Some(slot_b)) =
                                (col_a_to_b.get_mut(ca), col_b_to_a.get_mut(cb))
                            {
                                *slot_a = Some(cb);
                                *slot_b = Some(ca);
                            }
                        }
                    }
                }
            }

            // 2.2: Greedy column-rename pairing on remaining unpaired columns in the same gap (`overlap > 0.5`).
            let rem_a: Vec<usize> = gap_a
                .into_iter()
                .filter(|&ca| col_a_to_b.get(ca).copied().flatten().is_none())
                .collect();
            let rem_b: Vec<usize> = gap_b
                .into_iter()
                .filter(|&cb| col_b_to_a.get(cb).copied().flatten().is_none())
                .collect();

            if !rem_a.is_empty() && !rem_b.is_empty() {
                let mut candidates: Vec<(usize, usize, f64)> = Vec::new();
                for &ca in &rem_a {
                    for &cb in &rem_b {
                        let ratio = column_data_overlap_ratio(&data_ctx, ca, cb);
                        if ratio > 0.5_f64 {
                            candidates.push((ca, cb, ratio));
                        }
                    }
                }
                candidates.sort_by(|a, b| {
                    b.2.total_cmp(&a.2)
                        .then_with(|| a.0.cmp(&b.0))
                        .then_with(|| a.1.cmp(&b.1))
                });

                for (ca, cb, _) in candidates {
                    if col_a_to_b.get(ca).copied().flatten().is_none()
                        && col_b_to_a.get(cb).copied().flatten().is_none()
                    {
                        if let (Some(slot_a), Some(slot_b)) =
                            (col_a_to_b.get_mut(ca), col_b_to_a.get_mut(cb))
                        {
                            *slot_a = Some(cb);
                            *slot_b = Some(ca);
                            let raw_a = left.cell(ca, kr_a).unwrap_or("");
                            let raw_b = right.cell(cb, kr_b).unwrap_or("");
                            if !cells_equal(raw_a, raw_b, options) {
                                if let Some(ren) = renamed_b.get_mut(cb) {
                                    *ren = true;
                                }
                            }
                        }
                    }
                }
            }

            start_a = anc_a.saturating_add(1);
            start_b = anc_b.saturating_add(1);
        }

        // Residual non-empty duplicate header pairing across gaps (e.g. when a 1-column move tied in Level 1).
        let mut residual_b: FxHashMap<&str, VecDeque<usize>> = FxHashMap::default();
        for (cb, name) in nb.iter().enumerate() {
            if !name.trim().is_empty() && col_b_to_a.get(cb).copied().flatten().is_none() {
                residual_b.entry(name.as_str()).or_default().push_back(cb);
            }
        }
        if !residual_b.is_empty() {
            for (ca, name) in na.iter().enumerate() {
                if !name.trim().is_empty() && col_a_to_b.get(ca).copied().flatten().is_none() {
                    if let Some(q) = residual_b.get_mut(name.as_str()) {
                        if let Some(cb) = q.pop_front() {
                            if let (Some(slot_a), Some(slot_b)) =
                                (col_a_to_b.get_mut(ca), col_b_to_a.get_mut(cb))
                            {
                                *slot_a = Some(cb);
                                *slot_b = Some(ca);
                            }
                        }
                    }
                }
            }
        }
    } else {
        // Headerless mode (`HeaderMode::None` or pure numeric matrix fallback):
        // 1) Greedily pair columns with data overlap `> 0.5_f64` (preferring same column index on ties).
        let mut candidates: Vec<(usize, usize, f64)> = Vec::new();
        for ca in 0..wa {
            for cb in 0..wb {
                let ratio = column_data_overlap_ratio(&data_ctx, ca, cb);
                if ratio > 0.5_f64 {
                    candidates.push((ca, cb, ratio));
                }
            }
        }
        candidates.sort_by(|a, b| {
            b.2.total_cmp(&a.2)
                .then_with(|| (a.0 != a.1).cmp(&(b.0 != b.1)))
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        for (ca, cb, _) in candidates {
            if col_a_to_b.get(ca).copied().flatten().is_none()
                && col_b_to_a.get(cb).copied().flatten().is_none()
            {
                if let (Some(slot_a), Some(slot_b)) =
                    (col_a_to_b.get_mut(ca), col_b_to_a.get_mut(cb))
                {
                    *slot_a = Some(cb);
                    *slot_b = Some(ca);
                }
            }
        }

        // 2) Within stationary gaps between high-overlap columns, pair remaining columns 1-to-1 positionally.
        let mut anchor_pairs: Vec<(usize, usize)> = Vec::new();
        for (cb, maybe_ca) in col_b_to_a.iter().copied().enumerate() {
            if let Some(ca) = maybe_ca {
                anchor_pairs.push((ca, cb));
            }
        }
        let anchor_moved = detect_moved_pairs(&anchor_pairs);
        let stationary_anchors: Vec<(usize, usize)> = anchor_pairs
            .into_iter()
            .zip(anchor_moved)
            .filter_map(|(pair, is_moved)| (!is_moved).then_some(pair))
            .collect();

        let mut start_a = 0usize;
        let mut start_b = 0usize;
        for (anc_a, anc_b) in stationary_anchors
            .into_iter()
            .chain(std::iter::once((wa, wb)))
        {
            let gap_a: Vec<usize> = (start_a..anc_a)
                .filter(|&ca| col_a_to_b.get(ca).copied().flatten().is_none())
                .collect();
            let gap_b: Vec<usize> = (start_b..anc_b)
                .filter(|&cb| col_b_to_a.get(cb).copied().flatten().is_none())
                .collect();

            for (&ca, &cb) in gap_a.iter().zip(gap_b.iter()) {
                if let (Some(slot_a), Some(slot_b)) =
                    (col_a_to_b.get_mut(ca), col_b_to_a.get_mut(cb))
                {
                    *slot_a = Some(cb);
                    *slot_b = Some(ca);
                }
            }

            start_a = anc_a.saturating_add(1);
            start_b = anc_b.saturating_add(1);
        }
    }

    // Order all columns using `detect_moved_pairs` + `stationary_barrier_merge`.
    let mut matched_col_pairs: Vec<(usize, usize)> = Vec::with_capacity(wb);
    for (cb, maybe_ca) in col_b_to_a.iter().copied().enumerate() {
        if let Some(ca) = maybe_ca {
            matched_col_pairs.push((ca, cb));
        }
    }
    let matched_moved = detect_moved_pairs(&matched_col_pairs);

    let mut remotes: Vec<(Unit, bool)> = Vec::with_capacity(wb);
    let mut matched_idx = 0usize;
    for (cb, maybe_ca) in col_b_to_a.iter().copied().enumerate() {
        if let Some(ca) = maybe_ca {
            let is_moved = matched_moved.get(matched_idx).copied().unwrap_or(false);
            matched_idx += 1;
            remotes.push((Unit::matched(ca, cb), is_moved));
        } else {
            remotes.push((Unit::inserted(cb), false));
        }
    }

    let mut locals: Vec<Unit> = Vec::new();
    for (ca, maybe_cb) in col_a_to_b.iter().copied().enumerate() {
        if maybe_cb.is_none() {
            locals.push(Unit::deleted(ca));
        }
    }

    let (units_follow, moved_flags) = stationary_barrier_merge(&remotes, &locals);

    let ignored_set: FxHashSet<String> = options
        .ignored_columns
        .iter()
        .map(|s| normalize_cell(s, options.ignore_whitespace, options.ignore_case).into_owned())
        .collect();

    let mut renamed_flags = Vec::with_capacity(units_follow.len());
    let mut ignored_flags = Vec::with_capacity(units_follow.len());

    for &unit in &units_follow {
        let is_renamed = unit.is_matched()
            && unit
                .right
                .and_then(|cb| renamed_b.get(cb).copied())
                .unwrap_or(false);
        renamed_flags.push(is_renamed);

        let is_ignored = if ignored_set.is_empty() {
            false
        } else {
            let left_ig = unit
                .left
                .and_then(|ca| names_a.as_ref().and_then(|na| na.get(ca)))
                .is_some_and(|name| ignored_set.contains(name.as_str()));
            let right_ig = unit
                .right
                .and_then(|cb| names_b.as_ref().and_then(|nb| nb.get(cb)))
                .is_some_and(|name| ignored_set.contains(name.as_str()));
            left_ig || right_ig
        };
        ignored_flags.push(is_ignored);
    }

    ColumnAlignment {
        units_follow,
        moved_flags,
        renamed_flags,
        ignored_flags,
    }
}

/// Aligns frozen header rows `0..ha_hdr` and `0..hb_hdr` monotonically, anchoring `(key_row_left, key_row_right)`
/// and matching metadata rows (such as `##type`, `##desc`) by column-0 tag or relative position.
fn align_frozen_header_rows(
    hdr: &HeaderDetection,
    left: &dyn TableView,
    right: &dyn TableView,
    options: &CompareOptions,
) -> Vec<Unit> {
    let ha_hdr = hdr.frozen_rows_left;
    let hb_hdr = hdr.frozen_rows_right;
    if ha_hdr == 0 && hb_hdr == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(ha_hdr.max(hb_hdr));

    if let (Some(kr_a), Some(kr_b)) = (hdr.key_row_left, hdr.key_row_right) {
        // 1. Pre-key prefix (`0..kr_a` vs `0..kr_b`): align closest to the key row.
        let pre_common = kr_a.min(kr_b);
        let extra_a = kr_a.saturating_sub(pre_common);
        let extra_b = kr_b.saturating_sub(pre_common);
        for ra in 0..extra_a {
            out.push(Unit::deleted(ra));
        }
        for rb in 0..extra_b {
            out.push(Unit::inserted(rb));
        }
        for i in 0..pre_common {
            out.push(Unit::matched(extra_a + i, extra_b + i));
        }

        // 2. Key row itself.
        out.push(Unit::matched(kr_a, kr_b));

        // 3. Post-key frozen metadata suffix (`(kr_a + 1)..ha_hdr` vs `(kr_b + 1)..hb_hdr`).
        let suf_a: Vec<usize> = (kr_a.saturating_add(1)..ha_hdr).collect();
        let suf_b: Vec<usize> = (kr_b.saturating_add(1)..hb_hdr).collect();
        align_header_suffix(&suf_a, &suf_b, left, right, options, &mut out);
    } else {
        let common = ha_hdr.min(hb_hdr);
        for r in 0..common {
            out.push(Unit::matched(r, r));
        }
        for ra in common..ha_hdr {
            out.push(Unit::deleted(ra));
        }
        for rb in common..hb_hdr {
            out.push(Unit::inserted(rb));
        }
    }

    out
}

/// Aligns post-key frozen metadata rows using LCS over normalized column-0 tags (e.g. `##type`, `##desc`),
/// falling back to 1-to-1 positional pairing within unmatched intervals.
fn align_header_suffix(
    suf_a: &[usize],
    suf_b: &[usize],
    left: &dyn TableView,
    right: &dyn TableView,
    options: &CompareOptions,
    out: &mut Vec<Unit>,
) {
    let m = suf_a.len();
    let n = suf_b.len();
    if m == 0 && n == 0 {
        return;
    }
    if m == 0 {
        for &rb in suf_b {
            out.push(Unit::inserted(rb));
        }
        return;
    }
    if n == 0 {
        for &ra in suf_a {
            out.push(Unit::deleted(ra));
        }
        return;
    }

    // Small DP table for LCS on non-empty column-0 metadata tags (frozen headers are typically <= 10 rows).
    if m <= 32 && n <= 32 {
        let cols_w = n + 1;
        let mut dp = vec![0usize; (m + 1) * cols_w];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                let ra = suf_a.get(i).copied().unwrap_or(0);
                let rb = suf_b.get(j).copied().unwrap_or(0);
                let ca0 = left.cell(0, ra).unwrap_or("");
                let cb0 = right.cell(0, rb).unwrap_or("");
                let tag_match = !ca0.trim().is_empty() && cells_equal(ca0, cb0, options);
                let best = if tag_match {
                    dp.get((i + 1) * cols_w + (j + 1))
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1)
                } else {
                    let down = dp.get((i + 1) * cols_w + j).copied().unwrap_or(0);
                    let right_val = dp.get(i * cols_w + (j + 1)).copied().unwrap_or(0);
                    down.max(right_val)
                };
                if let Some(cell) = dp.get_mut(i * cols_w + j) {
                    *cell = best;
                }
            }
        }

        let mut anchors: Vec<(usize, usize)> = Vec::new();
        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            let ra = suf_a.get(i).copied().unwrap_or(0);
            let rb = suf_b.get(j).copied().unwrap_or(0);
            let ca0 = left.cell(0, ra).unwrap_or("");
            let cb0 = right.cell(0, rb).unwrap_or("");
            if !ca0.trim().is_empty() && cells_equal(ca0, cb0, options) {
                anchors.push((i, j));
                i += 1;
                j += 1;
            } else {
                let down = dp.get((i + 1) * cols_w + j).copied().unwrap_or(0);
                let right_val = dp.get(i * cols_w + (j + 1)).copied().unwrap_or(0);
                if down >= right_val {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        }

        let mut prev_i = 0usize;
        let mut prev_j = 0usize;
        for (anc_i, anc_j) in anchors.into_iter().chain(std::iter::once((m, n))) {
            let span_a = anc_i.saturating_sub(prev_i);
            let span_b = anc_j.saturating_sub(prev_j);
            let common = span_a.min(span_b);
            for k in 0..common {
                if let (Some(&ra), Some(&rb)) = (suf_a.get(prev_i + k), suf_b.get(prev_j + k)) {
                    out.push(Unit::matched(ra, rb));
                }
            }
            for k in common..span_a {
                if let Some(&ra) = suf_a.get(prev_i + k) {
                    out.push(Unit::deleted(ra));
                }
            }
            for k in common..span_b {
                if let Some(&rb) = suf_b.get(prev_j + k) {
                    out.push(Unit::inserted(rb));
                }
            }
            if anc_i < m && anc_j < n {
                if let (Some(&ra), Some(&rb)) = (suf_a.get(anc_i), suf_b.get(anc_j)) {
                    out.push(Unit::matched(ra, rb));
                }
            }
            prev_i = anc_i.saturating_add(1);
            prev_j = anc_j.saturating_add(1);
        }
    } else {
        let common = m.min(n);
        for k in 0..common {
            if let (Some(&ra), Some(&rb)) = (suf_a.get(k), suf_b.get(k)) {
                out.push(Unit::matched(ra, rb));
            }
        }
        for &ra in suf_a.get(common..).unwrap_or(&[]) {
            out.push(Unit::deleted(ra));
        }
        for &rb in suf_b.get(common..).unwrap_or(&[]) {
            out.push(Unit::inserted(rb));
        }
    }
}

fn align_data_rows(
    left: &dyn TableView,
    right: &dyn TableView,
    hdr: &HeaderDetection,
    col_align: &ColumnAlignment,
    options: &CompareOptions,
) -> (Vec<Unit>, Vec<bool>, Vec<(usize, usize)>) {
    let ha = left.height();
    let hb = right.height();
    let ha_hdr = hdr.frozen_rows_left.min(ha);
    let hb_hdr = hdr.frozen_rows_right.min(hb);

    let data_a = ha.saturating_sub(ha_hdr);
    let data_b = hb.saturating_sub(hb_hdr);

    if data_a == 0 && data_b == 0 {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    if data_a == 0 {
        let units: Vec<Unit> = (hb_hdr..hb).map(Unit::inserted).collect();
        let flags = vec![false; units.len()];
        return (units, flags, Vec::new());
    }
    if data_b == 0 {
        let units: Vec<Unit> = (ha_hdr..ha).map(Unit::deleted).collect();
        let flags = vec![false; units.len()];
        return (units, flags, Vec::new());
    }

    // Collect non-ignored paired columns `(ca, cb)`.
    let mut common_cols: Vec<(usize, usize)> = Vec::new();
    let mut has_paired_ignored = false;
    for (idx, &unit) in col_align.units_follow.iter().enumerate() {
        let is_ignored = col_align.ignored_flags.get(idx).copied().unwrap_or(false);
        if let (Some(ca), Some(cb)) = (unit.left, unit.right) {
            if is_ignored {
                has_paired_ignored = true;
            } else {
                common_cols.push((ca, cb));
            }
        }
    }

    let mut row_a_to_b: Vec<Option<usize>> = vec![None; ha];
    let mut row_b_to_a: Vec<Option<usize>> = vec![None; hb];
    let mut pending_a = data_a;
    let mut pending_b = data_b;
    let mut used_key_cols: Vec<(usize, usize)> = Vec::new();

    if common_cols.is_empty() && has_paired_ignored {
        // P1-03: All paired columns were explicitly ignored by the caller.
        // Pair data rows 1-to-1 by relative position so identical-height tables report 0 changes.
        let common_data = data_a.min(data_b);
        for offset in 0..common_data {
            let ra = ha_hdr + offset;
            let rb = hb_hdr + offset;
            if let (Some(sa), Some(sb)) = (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb)) {
                *sa = Some(rb);
                *sb = Some(ra);
                pending_a = pending_a.saturating_sub(1);
                pending_b = pending_b.saturating_sub(1);
            }
        }
    } else if !common_cols.is_empty() {
        let left_dense = left.as_dense_cow();
        let right_dense = right.as_dense_cow();

        let exact_identity_cols = !options.ignore_whitespace
            && !options.ignore_case
            && options.ignore_epsilon.is_none()
            && left.width() == right.width()
            && common_cols.len() == left.width()
            && common_cols
                .iter()
                .enumerate()
                .all(|(i, &(ca, cb))| ca == i && cb == i);

        // Stage 2: Explicit `primary_keys` OR multi-subset high-cardinality unique key indexing.
        // Contract #1 (N-06): Whenever `!options.primary_keys.is_empty()`, NEVER enter heuristic
        // primary-key discovery even if `align_tables` was called without `validate_options_for_tables`.
        if !options.primary_keys.is_empty() {
            if let Some(pk_cols) =
                resolve_explicit_primary_key_cols(left, right, hdr, col_align, options)
            {
                used_key_cols = pk_cols.clone();
                let pk_interned = InternedPair::new_without_row_hashes(
                    left, right, &pk_cols, ha_hdr, hb_hdr, options,
                );
                let pk_subset: Vec<usize> = (0..pk_cols.len()).collect();
                let mut index = IndexPair::with_capacity(data_a.max(data_b));
                index.populate(&pk_interned, &pk_subset, ha_hdr, ha, hb_hdr, hb);
                link_unique_matches_from_index(
                    &pk_interned,
                    &index,
                    &pk_subset,
                    ha_hdr,
                    ha,
                    hb_hdr,
                    hb,
                    &mut row_a_to_b,
                    &mut row_b_to_a,
                    &mut pending_a,
                    &mut pending_b,
                );
            }
        } else {
            let cardinalities = compute_column_cardinalities(
                left,
                right,
                left_dense.as_ref(),
                right_dense.as_ref(),
                &common_cols,
                ha_hdr,
                hb_hdr,
                options,
            );
            let mut ranked_cols: Vec<usize> = (0..common_cols.len()).collect();
            ranked_cols.sort_by(|&a, &b| {
                let cb_card = cardinalities.get(b).copied().unwrap_or(0);
                let ca_card = cardinalities.get(a).copied().unwrap_or(0);
                cb_card.cmp(&ca_card).then_with(|| a.cmp(&b))
            });
            let n = 5usize.min(ranked_cols.len());
            let top_common_cols: Vec<(usize, usize)> = ranked_cols[..n]
                .iter()
                .filter_map(|&idx| common_cols.get(idx).copied())
                .collect();

            let top_len = top_common_cols.len();
            let top = 1usize << top_len;

            // Lazily intern each of the Top-5 columns only when a mask actually needs it.
            let mut col_interned: Vec<Option<InternedPair>> = vec![None; top_len];
            let mut full_top_interned: Option<InternedPair> = None;

            let mut index = IndexPair::with_capacity(data_a.max(data_b));
            let mut subset: Vec<usize> = Vec::with_capacity(top_len);
            let mut accepted_index_count = 0usize;
            let mut pending_b_hashes: FxHashSet<u64> = FxHashSet::default();
            let mut candidates_a: Vec<(u64, usize)> = Vec::new();

            for mask in 1..top {
                if pending_a == 0 || pending_b == 0 {
                    break;
                }
                subset.clear();
                for bit in 0..top_len {
                    if (mask & (1usize << bit)) != 0 {
                        subset.push(bit);
                    }
                }

                // Fast O(pending_a + pending_b) pre-filter before interning extra columns or populating 40k-row index.
                if accepted_index_count > 0
                    && pending_a.saturating_mul(16) < data_a
                    && pending_b.saturating_mul(16) < data_b
                    && !has_pending_raw_hash_overlap(
                        left,
                        right,
                        left_dense.as_ref(),
                        right_dense.as_ref(),
                        &top_common_cols,
                        &subset,
                        ha_hdr,
                        ha,
                        hb_hdr,
                        hb,
                        &row_a_to_b,
                        &row_b_to_a,
                        options,
                        &mut pending_b_hashes,
                        &mut candidates_a,
                    )
                {
                    continue;
                }

                if let &[single_bit] = subset.as_slice() {
                    if col_interned
                        .get(single_bit)
                        .and_then(Option::as_ref)
                        .is_none()
                    {
                        if let Some(&col_pair) = top_common_cols.get(single_bit) {
                            let single_pair = InternedPair::new_without_row_hashes(
                                left,
                                right,
                                &[col_pair],
                                ha_hdr,
                                hb_hdr,
                                options,
                            );
                            if let Some(slot) = col_interned.get_mut(single_bit) {
                                *slot = Some(single_pair);
                            }
                        }
                    }
                    if let Some(Some(single_interned)) = col_interned.get(single_bit) {
                        let zero_sub = [0usize];
                        index.populate(single_interned, &zero_sub, ha_hdr, ha, hb_hdr, hb);
                        let ratio = index.quality_ratio(ha, hb);
                        if ratio >= 0.1_f64 && (accepted_index_count > 0 || mask < top - 1) {
                            if mask == top - 1 {
                                link_verified_widest_unique_matches(
                                    left,
                                    right,
                                    left_dense.as_ref(),
                                    right_dense.as_ref(),
                                    single_interned,
                                    &index,
                                    &zero_sub,
                                    &common_cols,
                                    common_cols.len() <= top_len,
                                    exact_identity_cols,
                                    ha_hdr,
                                    ha,
                                    hb_hdr,
                                    hb,
                                    options,
                                    &mut row_a_to_b,
                                    &mut row_b_to_a,
                                    &mut pending_a,
                                    &mut pending_b,
                                );
                            }
                            continue;
                        }
                        if used_key_cols.is_empty() {
                            if let Some(&col_pair) = top_common_cols.get(single_bit) {
                                used_key_cols.push(col_pair);
                            }
                        }
                        accepted_index_count += 1;
                        link_unique_matches_from_index(
                            single_interned,
                            &index,
                            &zero_sub,
                            ha_hdr,
                            ha,
                            hb_hdr,
                            hb,
                            &mut row_a_to_b,
                            &mut row_b_to_a,
                            &mut pending_a,
                            &mut pending_b,
                        );
                    }
                } else {
                    let top_interned = full_top_interned.get_or_insert_with(|| {
                        InternedPair::new_without_row_hashes(
                            left,
                            right,
                            &top_common_cols,
                            ha_hdr,
                            hb_hdr,
                            options,
                        )
                    });
                    index.populate(top_interned, &subset, ha_hdr, ha, hb_hdr, hb);
                    let ratio = index.quality_ratio(ha, hb);
                    if ratio >= 0.1_f64 && (accepted_index_count > 0 || mask < top - 1) {
                        if mask == top - 1 {
                            link_verified_widest_unique_matches(
                                left,
                                right,
                                left_dense.as_ref(),
                                right_dense.as_ref(),
                                top_interned,
                                &index,
                                &subset,
                                &common_cols,
                                common_cols.len() <= top_len,
                                exact_identity_cols,
                                ha_hdr,
                                ha,
                                hb_hdr,
                                hb,
                                options,
                                &mut row_a_to_b,
                                &mut row_b_to_a,
                                &mut pending_a,
                                &mut pending_b,
                            );
                        }
                        continue;
                    }
                    if used_key_cols.is_empty() {
                        for &bit in &subset {
                            if let Some(&col_pair) = top_common_cols.get(bit) {
                                used_key_cols.push(col_pair);
                            }
                        }
                    }
                    accepted_index_count += 1;

                    link_unique_matches_from_index(
                        top_interned,
                        &index,
                        &subset,
                        ha_hdr,
                        ha,
                        hb_hdr,
                        hb,
                        &mut row_a_to_b,
                        &mut row_b_to_a,
                        &mut pending_a,
                        &mut pending_b,
                    );
                }
            }

            if used_key_cols.is_empty() {
                if let Some(&first_top) = top_common_cols.first() {
                    used_key_cols.push(first_top);
                }
            }
        }

        // Stage 2.5 & Stage 3: Epsilon unique row pairing + 4-pass forward/backward neighbor propagation.
        if pending_a > 0 && pending_b > 0 {
            let check_rows_eq = |ra: usize, rb: usize| -> bool {
                rows_equal_direct(
                    left,
                    right,
                    left_dense.as_ref(),
                    right_dense.as_ref(),
                    &common_cols,
                    exact_identity_cols,
                    ra,
                    rb,
                    options,
                )
            };

            // Stage 2.5 (P1-04 / N-14): When numeric `ignore_epsilon` is active, pair remaining
            // non-blank rows across `left` and `right` even when reordered, scaling smoothly
            // beyond `N = 500` via an `O(N log N)` sorted numeric window candidate generator.
            if let Some(eps) = options.ignore_epsilon.filter(|e| !e.is_nan() && *e >= 0.0) {
                let rem_a: Vec<usize> = (ha_hdr..ha)
                    .filter(|&ra| {
                        row_a_to_b.get(ra).copied().flatten().is_none()
                            && row_has_non_empty_common_cell(
                                left,
                                left_dense.as_ref(),
                                &common_cols,
                                ra,
                                false,
                                options,
                            )
                    })
                    .collect();
                let rem_b: Vec<usize> = (hb_hdr..hb)
                    .filter(|&rb| {
                        row_b_to_a.get(rb).copied().flatten().is_none()
                            && row_has_non_empty_common_cell(
                                right,
                                right_dense.as_ref(),
                                &common_cols,
                                rb,
                                true,
                                options,
                            )
                    })
                    .collect();

                match_pending_rows_with_epsilon(
                    left,
                    right,
                    left_dense.as_ref(),
                    right_dense.as_ref(),
                    &common_cols,
                    &rem_a,
                    &rem_b,
                    eps,
                    options.ordered,
                    &check_rows_eq,
                    &mut row_a_to_b,
                    &mut row_b_to_a,
                    &mut pending_a,
                    &mut pending_b,
                );
            }

            // Pass 1: A forward
            if pending_a > 0 && pending_b > 0 {
                let mut expected_rb: Option<usize> = Some(hb_hdr);
                for ra in ha_hdr..ha {
                    if let Some(rb2) = row_a_to_b.get(ra).copied().flatten() {
                        expected_rb = rb2.checked_add(1);
                    } else if let Some(rb) = expected_rb {
                        if rb >= hb_hdr
                            && rb < hb
                            && row_b_to_a.get(rb).copied().flatten().is_none()
                            && check_rows_eq(ra, rb)
                        {
                            if let (Some(sa), Some(sb)) =
                                (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                            {
                                *sa = Some(rb);
                                *sb = Some(ra);
                                pending_a = pending_a.saturating_sub(1);
                                pending_b = pending_b.saturating_sub(1);
                            }
                            expected_rb = rb.checked_add(1);
                        } else {
                            expected_rb = None;
                        }
                    }
                }
            }

            // Pass 2: A backward
            if pending_a > 0 && pending_b > 0 {
                let mut expected_rb: Option<usize> =
                    if hb > hb_hdr { hb.checked_sub(1) } else { None };
                for ra in (ha_hdr..ha).rev() {
                    if let Some(rb2) = row_a_to_b.get(ra).copied().flatten() {
                        expected_rb = if rb2 > hb_hdr {
                            rb2.checked_sub(1)
                        } else {
                            None
                        };
                    } else if let Some(rb) = expected_rb {
                        if rb >= hb_hdr
                            && rb < hb
                            && row_b_to_a.get(rb).copied().flatten().is_none()
                            && check_rows_eq(ra, rb)
                        {
                            if let (Some(sa), Some(sb)) =
                                (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                            {
                                *sa = Some(rb);
                                *sb = Some(ra);
                                pending_a = pending_a.saturating_sub(1);
                                pending_b = pending_b.saturating_sub(1);
                            }
                            expected_rb = if rb > hb_hdr { rb.checked_sub(1) } else { None };
                        } else {
                            expected_rb = None;
                        }
                    }
                }
            }

            // Pass 3: B forward
            if pending_a > 0 && pending_b > 0 {
                let mut expected_ra: Option<usize> = Some(ha_hdr);
                for rb in hb_hdr..hb {
                    if let Some(ra2) = row_b_to_a.get(rb).copied().flatten() {
                        expected_ra = ra2.checked_add(1);
                    } else if let Some(ra) = expected_ra {
                        if ra >= ha_hdr
                            && ra < ha
                            && row_a_to_b.get(ra).copied().flatten().is_none()
                            && check_rows_eq(ra, rb)
                        {
                            if let (Some(sa), Some(sb)) =
                                (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                            {
                                *sa = Some(rb);
                                *sb = Some(ra);
                                pending_a = pending_a.saturating_sub(1);
                                pending_b = pending_b.saturating_sub(1);
                            }
                            expected_ra = ra.checked_add(1);
                        } else {
                            expected_ra = None;
                        }
                    }
                }
            }

            // Pass 4: B backward
            if pending_a > 0 && pending_b > 0 {
                let mut expected_ra: Option<usize> =
                    if ha > ha_hdr { ha.checked_sub(1) } else { None };
                for rb in (hb_hdr..hb).rev() {
                    if let Some(ra2) = row_b_to_a.get(rb).copied().flatten() {
                        expected_ra = if ra2 > ha_hdr {
                            ra2.checked_sub(1)
                        } else {
                            None
                        };
                    } else if let Some(ra) = expected_ra {
                        if ra >= ha_hdr
                            && ra < ha
                            && row_a_to_b.get(ra).copied().flatten().is_none()
                            && check_rows_eq(ra, rb)
                        {
                            if let (Some(sa), Some(sb)) =
                                (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                            {
                                *sa = Some(rb);
                                *sb = Some(ra);
                                pending_a = pending_a.saturating_sub(1);
                                pending_b = pending_b.saturating_sub(1);
                            }
                            expected_ra = if ra > ha_hdr { ra.checked_sub(1) } else { None };
                        } else {
                            expected_ra = None;
                        }
                    }
                }
            }

            // Unordered mode fallback (`!options.ordered`): pair remaining identical rows in ascending order.
            if !options.ordered && pending_a > 0 && pending_b > 0 {
                let mut buckets_b: FxHashMap<u64, VecDeque<usize>> = FxHashMap::default();
                for rb in hb_hdr..hb {
                    if row_b_to_a.get(rb).copied().flatten().is_none() {
                        let h = hash_row_direct(
                            right,
                            right_dense.as_ref(),
                            &common_cols,
                            rb,
                            true,
                            options,
                        );
                        buckets_b.entry(h).or_default().push_back(rb);
                    }
                }

                for ra in ha_hdr..ha {
                    if pending_a == 0 || pending_b == 0 {
                        break;
                    }
                    if row_a_to_b.get(ra).copied().flatten().is_some() {
                        continue;
                    }
                    let h = hash_row_direct(
                        left,
                        left_dense.as_ref(),
                        &common_cols,
                        ra,
                        false,
                        options,
                    );
                    if let Some(bucket) = buckets_b.get_mut(&h) {
                        let found_pos = bucket.iter().position(|&rb| {
                            row_b_to_a.get(rb).copied().flatten().is_none() && check_rows_eq(ra, rb)
                        });
                        if let Some(pos) = found_pos {
                            if let Some(rb) = bucket.remove(pos) {
                                if let (Some(sa), Some(sb)) =
                                    (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                                {
                                    *sa = Some(rb);
                                    *sb = Some(ra);
                                    pending_a = pending_a.saturating_sub(1);
                                    pending_b = pending_b.saturating_sub(1);
                                }
                            }
                        }
                    }
                }

                // P1-04 / N-14: Deterministic maximum bipartite matching when numeric epsilon
                // tolerance creates overlapping candidate intervals (using sorted numeric window
                // candidate generation when `pending_a * pending_b > 250_000`).
                if let Some(eps) = options.ignore_epsilon.filter(|e| !e.is_nan() && *e >= 0.0) {
                    if pending_a > 0 && pending_b > 0 {
                        let rem_a: Vec<usize> = (ha_hdr..ha)
                            .filter(|&ra| row_a_to_b.get(ra).copied().flatten().is_none())
                            .collect();
                        let rem_b: Vec<usize> = (hb_hdr..hb)
                            .filter(|&rb| row_b_to_a.get(rb).copied().flatten().is_none())
                            .collect();

                        match_pending_rows_with_epsilon(
                            left,
                            right,
                            left_dense.as_ref(),
                            right_dense.as_ref(),
                            &common_cols,
                            &rem_a,
                            &rem_b,
                            eps,
                            false,
                            &check_rows_eq,
                            &mut row_a_to_b,
                            &mut row_b_to_a,
                            &mut pending_a,
                            &mut pending_b,
                        );
                    }
                }
            }
        }
    }

    // Stage 4: Mover + Stationary-Barrier on data rows.
    let mut matched_data_pairs: Vec<(usize, usize)> = Vec::with_capacity(data_b);
    for rb in hb_hdr..hb {
        if let Some(ra) = row_b_to_a.get(rb).copied().flatten() {
            matched_data_pairs.push((ra, rb));
        }
    }

    let matched_moved = if options.ordered {
        detect_moved_pairs(&matched_data_pairs)
    } else {
        vec![false; matched_data_pairs.len()]
    };

    let mut remotes: Vec<(Unit, bool)> = Vec::with_capacity(data_b);
    let mut matched_idx = 0usize;
    for rb in hb_hdr..hb {
        if let Some(ra) = row_b_to_a.get(rb).copied().flatten() {
            let is_moved = matched_moved.get(matched_idx).copied().unwrap_or(false);
            matched_idx += 1;
            remotes.push((Unit::matched(ra, rb), is_moved));
        } else {
            remotes.push((Unit::inserted(rb), false));
        }
    }

    let mut locals: Vec<Unit> = Vec::with_capacity(pending_a);
    for ra in ha_hdr..ha {
        if row_a_to_b.get(ra).copied().flatten().is_none() {
            locals.push(Unit::deleted(ra));
        }
    }

    let (units, flags) = stationary_barrier_merge(&remotes, &locals);
    (units, flags, used_key_cols)
}

fn resolve_explicit_primary_key_cols(
    left: &dyn TableView,
    right: &dyn TableView,
    hdr: &HeaderDetection,
    col_align: &ColumnAlignment,
    options: &CompareOptions,
) -> Option<Vec<(usize, usize)>> {
    if options.primary_keys.is_empty() || matches!(options.header_mode, HeaderMode::None) {
        return None;
    }
    let (Some(kr_a), Some(kr_b)) = (hdr.key_row_left, hdr.key_row_right) else {
        return None;
    };

    let ignored_set: FxHashSet<String> = options
        .ignored_columns
        .iter()
        .map(|s| normalize_cell(s, options.ignore_whitespace, options.ignore_case).into_owned())
        .collect();

    let wa = left.width();
    let wb = right.width();
    let mut pk_cols: Vec<(usize, usize)> = Vec::with_capacity(options.primary_keys.len());
    let mut seen_pairs: FxHashSet<(usize, usize)> = FxHashSet::default();

    for pk in &options.primary_keys {
        if pk.trim().is_empty() {
            return None;
        }
        let pk_norm = normalize_cell(pk, options.ignore_whitespace, options.ignore_case);
        if ignored_set.contains(pk_norm.as_ref()) {
            return None;
        }
        let cnt_a = (0..wa)
            .filter(|&ca| {
                let raw = left.cell(ca, kr_a).unwrap_or("");
                normalize_cell(raw, options.ignore_whitespace, options.ignore_case) == pk_norm
            })
            .count();
        let cnt_b = (0..wb)
            .filter(|&cb| {
                let raw = right.cell(cb, kr_b).unwrap_or("");
                normalize_cell(raw, options.ignore_whitespace, options.ignore_case) == pk_norm
            })
            .count();
        if (cnt_a == 0 && cnt_b == 0) || cnt_a > 1 || cnt_b > 1 {
            return None;
        }

        let mut matched_pair: Option<(usize, usize)> = None;
        let mut hit_count = 0usize;
        for (idx, &unit) in col_align.units_follow.iter().enumerate() {
            if col_align.ignored_flags.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let Some((ca, cb)) = unit.left.zip(unit.right) else {
                continue;
            };
            let na = normalize_cell(
                left.cell(ca, kr_a).unwrap_or(""),
                options.ignore_whitespace,
                options.ignore_case,
            );
            let nb = normalize_cell(
                right.cell(cb, kr_b).unwrap_or(""),
                options.ignore_whitespace,
                options.ignore_case,
            );
            let is_renamed = col_align.renamed_flags.get(idx).copied().unwrap_or(false);
            if (na == pk_norm && nb == pk_norm) || (is_renamed && (na == pk_norm || nb == pk_norm))
            {
                hit_count += 1;
                matched_pair = Some((ca, cb));
            }
        }

        if hit_count != 1 {
            return None;
        }
        if let Some(pair) = matched_pair {
            if seen_pairs.insert(pair) {
                pk_cols.push(pair);
            }
        }
    }

    (!pk_cols.is_empty()).then_some(pk_cols)
}

#[inline]
fn parse_finite_f64_sort_key(raw: &str) -> Option<f64> {
    let v = raw.trim().parse::<f64>().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some(if v == 0.0 { 0.0 } else { v })
}

#[inline]
fn epsilon_window_bounds(v: f64, eps: f64) -> (f64, f64) {
    if !eps.is_finite() {
        return (f64::NEG_INFINITY, f64::INFINITY);
    }
    let margin = eps * 1e-9 + v.abs().max(1.0) * 1e-12;
    let lo = v - eps - margin;
    let hi = v + eps + margin;
    (
        if lo.is_finite() {
            lo
        } else {
            f64::NEG_INFINITY
        },
        if hi.is_finite() { hi } else { f64::INFINITY },
    )
}

#[allow(clippy::too_many_arguments)]
fn select_numeric_pivot_col(
    left: &dyn TableView,
    right: &dyn TableView,
    left_dense: Option<&DenseTable>,
    right_dense: Option<&DenseTable>,
    common_cols: &[(usize, usize)],
    rem_a: &[usize],
    rem_b: &[usize],
) -> Option<(usize, usize)> {
    const MAX_SAMPLES: usize = 256;
    let step_a = (rem_a.len() / MAX_SAMPLES).max(1);
    let step_b = (rem_b.len() / MAX_SAMPLES).max(1);
    let sample_cap = rem_a.len().min(MAX_SAMPLES).min(rem_b.len());

    let mut best_score: Option<(bool, usize, usize)> = None;
    let mut best_pair: Option<(usize, usize)> = None;
    let mut distinct: FxHashSet<u64> = FxHashSet::default();

    for &(ca, cb) in common_cols {
        distinct.clear();
        let mut num_a = 0usize;
        for &ra in rem_a.iter().step_by(step_a).take(MAX_SAMPLES) {
            let raw = match left_dense {
                Some(d) => d.cell(ca, ra).unwrap_or(""),
                None => left.cell(ca, ra).unwrap_or(""),
            };
            if let Some(v) = parse_finite_f64_sort_key(raw) {
                num_a += 1;
                distinct.insert(v.to_bits());
            }
        }
        if num_a == 0 {
            continue;
        }
        let dist_a = distinct.len();

        distinct.clear();
        let mut num_b = 0usize;
        for &rb in rem_b.iter().step_by(step_b).take(MAX_SAMPLES) {
            let raw = match right_dense {
                Some(d) => d.cell(cb, rb).unwrap_or(""),
                None => right.cell(cb, rb).unwrap_or(""),
            };
            if let Some(v) = parse_finite_f64_sort_key(raw) {
                num_b += 1;
                distinct.insert(v.to_bits());
            }
        }
        if num_b == 0 {
            continue;
        }
        let dist_b = distinct.len();

        let min_cov = num_a.min(num_b);
        let good_cov = min_cov.saturating_mul(2) >= sample_cap;
        let score = (good_cov, dist_a.saturating_add(dist_b), min_cov);
        if best_score.is_none_or(|prev| score > prev) {
            best_score = Some(score);
            best_pair = Some((ca, cb));
        }
    }

    best_pair
}

#[allow(clippy::too_many_arguments)]
fn match_pending_rows_with_epsilon<F>(
    left: &dyn TableView,
    right: &dyn TableView,
    left_dense: Option<&DenseTable>,
    right_dense: Option<&DenseTable>,
    common_cols: &[(usize, usize)],
    rem_a: &[usize],
    rem_b: &[usize],
    eps: f64,
    ordered: bool,
    check_rows_eq: &F,
    row_a_to_b: &mut [Option<usize>],
    row_b_to_a: &mut [Option<usize>],
    pending_a: &mut usize,
    pending_b: &mut usize,
) where
    F: Fn(usize, usize) -> bool,
{
    const DENSE_ALL_PAIRS_LIMIT: usize = 250_000;
    const KUHN_STEP_BUDGET: usize = 2_000_000;

    if rem_a.is_empty() || rem_b.is_empty() || eps.is_nan() || eps < 0.0 {
        return;
    }

    if rem_a.len().saturating_mul(rem_b.len()) <= DENSE_ALL_PAIRS_LIMIT {
        if !ordered {
            let mut adj: Vec<Vec<usize>> = Vec::with_capacity(rem_a.len());
            for &ra in rem_a {
                let mut neighbors = Vec::new();
                for (ib, &rb) in rem_b.iter().enumerate() {
                    if check_rows_eq(ra, rb) {
                        neighbors.push(ib);
                    }
                }
                adj.push(neighbors);
            }

            let mut match_b: Vec<Option<usize>> = vec![None; rem_b.len()];
            let mut visited_b: Vec<usize> = vec![0; rem_b.len()];
            let mut stamp = 0usize;
            let mut step_budget = KUHN_STEP_BUDGET;

            for ia in 0..rem_a.len() {
                if adj[ia].is_empty() || step_budget == 0 {
                    continue;
                }
                stamp = stamp.saturating_add(1);
                let _ = kuhn_augment_dfs(
                    ia,
                    &adj,
                    &mut match_b,
                    &mut visited_b,
                    stamp,
                    &mut step_budget,
                );
            }

            for (ib, maybe_ia) in match_b.into_iter().enumerate() {
                if let Some(ia) = maybe_ia {
                    let ra = rem_a[ia];
                    let rb = rem_b[ib];
                    if let (Some(sa), Some(sb)) = (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb)) {
                        *sa = Some(rb);
                        *sb = Some(ra);
                        *pending_a = pending_a.saturating_sub(1);
                        *pending_b = pending_b.saturating_sub(1);
                    }
                }
            }
        } else {
            let mut deg_a = vec![0u32; rem_a.len()];
            let mut first_b_for_a = vec![0usize; rem_a.len()];
            let mut deg_b = vec![0u32; rem_b.len()];

            for (ia, &ra) in rem_a.iter().enumerate() {
                for (ib, &rb) in rem_b.iter().enumerate() {
                    if check_rows_eq(ra, rb) {
                        deg_a[ia] = deg_a[ia].saturating_add(1);
                        first_b_for_a[ia] = ib;
                        deg_b[ib] = deg_b[ib].saturating_add(1);
                    }
                }
            }

            for (ia, &ra) in rem_a.iter().enumerate() {
                if deg_a[ia] == 1 {
                    let ib = first_b_for_a[ia];
                    if deg_b[ib] == 1 {
                        let rb = rem_b[ib];
                        if let (Some(sa), Some(sb)) =
                            (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                        {
                            *sa = Some(rb);
                            *sb = Some(ra);
                            *pending_a = pending_a.saturating_sub(1);
                            *pending_b = pending_b.saturating_sub(1);
                        }
                    }
                }
            }
        }
        return;
    }

    // Large path (`rem_a.len() * rem_b.len() > 250_000`): O(N log N) sorted numeric window
    // candidate generator feeding unique matching (ordered) or greedy + bounded Kuhn (unordered).
    let Some((pivot_ca, pivot_cb)) = select_numeric_pivot_col(
        left,
        right,
        left_dense,
        right_dense,
        common_cols,
        rem_a,
        rem_b,
    ) else {
        return;
    };

    let mut num_a: Vec<(f64, usize)> = Vec::with_capacity(rem_a.len());
    for (ia, &ra) in rem_a.iter().enumerate() {
        let raw = match left_dense {
            Some(d) => d.cell(pivot_ca, ra).unwrap_or(""),
            None => left.cell(pivot_ca, ra).unwrap_or(""),
        };
        if let Some(v) = parse_finite_f64_sort_key(raw) {
            num_a.push((v, ia));
        }
    }
    let mut num_b: Vec<(f64, usize)> = Vec::with_capacity(rem_b.len());
    for (ib, &rb) in rem_b.iter().enumerate() {
        let raw = match right_dense {
            Some(d) => d.cell(pivot_cb, rb).unwrap_or(""),
            None => right.cell(pivot_cb, rb).unwrap_or(""),
        };
        if let Some(v) = parse_finite_f64_sort_key(raw) {
            num_b.push((v, ib));
        }
    }
    if num_a.is_empty() || num_b.is_empty() {
        return;
    }

    num_a.sort_by(|x, y| x.0.total_cmp(&y.0).then_with(|| x.1.cmp(&y.1)));
    num_b.sort_by(|x, y| x.0.total_cmp(&y.0).then_with(|| x.1.cmp(&y.1)));

    if ordered {
        const MAX_UNIQUE_SCAN: usize = 256;

        let mut only_b: Vec<Option<usize>> = vec![None; rem_a.len()];
        let mut candidate_b_flags = vec![false; rem_b.len()];
        let mut win_lo = 0usize;
        let mut win_hi = 0usize;

        for &(va, ia) in &num_a {
            let (lo_bound, hi_bound) = epsilon_window_bounds(va, eps);
            while win_lo < num_b.len() && num_b[win_lo].0 < lo_bound {
                win_lo += 1;
            }
            if win_hi < win_lo {
                win_hi = win_lo;
            }
            while win_hi < num_b.len() && num_b[win_hi].0 <= hi_bound {
                win_hi += 1;
            }

            let ra = rem_a[ia];
            let mut found: Option<usize> = None;
            let mut ambiguous = false;
            for (scanned, &(_, ib)) in num_b[win_lo..win_hi].iter().enumerate() {
                if scanned >= MAX_UNIQUE_SCAN {
                    ambiguous = true;
                    break;
                }
                if check_rows_eq(ra, rem_b[ib]) {
                    if found.is_some() {
                        ambiguous = true;
                        break;
                    }
                    found = Some(ib);
                }
            }

            if !ambiguous {
                if let Some(ib) = found {
                    only_b[ia] = Some(ib);
                    candidate_b_flags[ib] = true;
                }
            }
        }

        let mut a_lo = 0usize;
        let mut a_hi = 0usize;
        for &(vb, ib) in &num_b {
            let (lo_bound, hi_bound) = epsilon_window_bounds(vb, eps);
            while a_lo < num_a.len() && num_a[a_lo].0 < lo_bound {
                a_lo += 1;
            }
            if a_hi < a_lo {
                a_hi = a_lo;
            }
            while a_hi < num_a.len() && num_a[a_hi].0 <= hi_bound {
                a_hi += 1;
            }
            if !candidate_b_flags[ib] {
                continue;
            }

            let rb = rem_b[ib];
            let mut found_a: Option<usize> = None;
            let mut ambiguous = false;
            for (scanned, &(_, ia)) in num_a[a_lo..a_hi].iter().enumerate() {
                if scanned >= MAX_UNIQUE_SCAN {
                    ambiguous = true;
                    break;
                }
                if check_rows_eq(rem_a[ia], rb) {
                    if found_a.is_some() {
                        ambiguous = true;
                        break;
                    }
                    found_a = Some(ia);
                }
            }

            if !ambiguous {
                if let Some(ia) = found_a {
                    if only_b[ia] == Some(ib) {
                        let ra = rem_a[ia];
                        if let (Some(sa), Some(sb)) =
                            (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                        {
                            if sa.is_none() && sb.is_none() {
                                *sa = Some(rb);
                                *sb = Some(ra);
                                *pending_a = pending_a.saturating_sub(1);
                                *pending_b = pending_b.saturating_sub(1);
                            }
                        }
                    }
                }
            }
        }
    } else {
        const MAX_DEGREE: usize = 64;
        const MAX_WINDOW_SCAN: usize = 128;

        let mut match_b: Vec<Option<usize>> = vec![None; rem_b.len()];
        let mut matched_a = vec![false; rem_a.len()];

        // Phase 1: Sorted monotonic greedy pre-match (provably maximum-cardinality on 1D interval graphs).
        let mut win_lo = 0usize;
        let mut win_hi = 0usize;
        let mut free_ptr = 0usize;
        for &(va, ia) in &num_a {
            let (lo_bound, hi_bound) = epsilon_window_bounds(va, eps);
            while win_lo < num_b.len() && num_b[win_lo].0 < lo_bound {
                win_lo += 1;
            }
            if win_hi < win_lo {
                win_hi = win_lo;
            }
            while win_hi < num_b.len() && num_b[win_hi].0 <= hi_bound {
                win_hi += 1;
            }
            if free_ptr < win_lo {
                free_ptr = win_lo;
            }
            while free_ptr < win_hi && match_b[num_b[free_ptr].1].is_some() {
                free_ptr += 1;
            }

            let ra = rem_a[ia];
            let mut scanned = 0usize;
            for &(_, ib) in &num_b[free_ptr..win_hi] {
                if match_b[ib].is_some() {
                    continue;
                }
                scanned += 1;
                if check_rows_eq(ra, rem_b[ib]) {
                    match_b[ib] = Some(ia);
                    matched_a[ia] = true;
                    break;
                }
                if scanned >= MAX_WINDOW_SCAN {
                    break;
                }
            }
        }

        // Phase 2: If both sides still have unmatched numeric rows (e.g. multi-column constraints),
        // build bounded per-row sparse adjacency lists and run step-budgeted Kuhn augmentation.
        let has_unmatched_a = num_a.iter().any(|&(_, ia)| !matched_a[ia]);
        let has_unmatched_b = num_b.iter().any(|&(_, ib)| match_b[ib].is_none());
        if has_unmatched_a && has_unmatched_b {
            let mut adj: Vec<Vec<usize>> = vec![Vec::new(); rem_a.len()];
            win_lo = 0;
            win_hi = 0;
            for &(va, ia) in &num_a {
                let (lo_bound, hi_bound) = epsilon_window_bounds(va, eps);
                while win_lo < num_b.len() && num_b[win_lo].0 < lo_bound {
                    win_lo += 1;
                }
                if win_hi < win_lo {
                    win_hi = win_lo;
                }
                while win_hi < num_b.len() && num_b[win_hi].0 <= hi_bound {
                    win_hi += 1;
                }
                if win_lo >= win_hi {
                    continue;
                }

                let (scan_lo, scan_hi) = if win_hi - win_lo <= MAX_WINDOW_SCAN {
                    (win_lo, win_hi)
                } else {
                    let mid = win_lo + num_b[win_lo..win_hi].partition_point(|x| x.0 < va);
                    let half = MAX_WINDOW_SCAN / 2;
                    let s_lo = mid.saturating_sub(half).max(win_lo);
                    let s_hi = s_lo.saturating_add(MAX_WINDOW_SCAN).min(win_hi);
                    let s_lo = s_hi.saturating_sub(MAX_WINDOW_SCAN).max(win_lo);
                    (s_lo, s_hi)
                };

                let ra = rem_a[ia];
                let neighbors = &mut adj[ia];
                for &(_, ib) in &num_b[scan_lo..scan_hi] {
                    if check_rows_eq(ra, rem_b[ib]) {
                        neighbors.push(ib);
                        if neighbors.len() >= MAX_DEGREE {
                            break;
                        }
                    }
                }
            }

            let mut visited_b: Vec<usize> = vec![0; rem_b.len()];
            let mut stamp = 0usize;
            let mut step_budget = KUHN_STEP_BUDGET;
            for &(_, ia) in &num_a {
                if matched_a[ia] || adj[ia].is_empty() || step_budget == 0 {
                    continue;
                }
                stamp = stamp.saturating_add(1);
                if kuhn_augment_dfs(
                    ia,
                    &adj,
                    &mut match_b,
                    &mut visited_b,
                    stamp,
                    &mut step_budget,
                ) {
                    matched_a[ia] = true;
                }
            }
        }

        for (ib, maybe_ia) in match_b.into_iter().enumerate() {
            if let Some(ia) = maybe_ia {
                let ra = rem_a[ia];
                let rb = rem_b[ib];
                if let (Some(sa), Some(sb)) = (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb)) {
                    if sa.is_none() && sb.is_none() {
                        *sa = Some(rb);
                        *sb = Some(ra);
                        *pending_a = pending_a.saturating_sub(1);
                        *pending_b = pending_b.saturating_sub(1);
                    }
                }
            }
        }
    }
}

fn kuhn_augment_dfs(
    ia: usize,
    adj: &[Vec<usize>],
    match_b: &mut [Option<usize>],
    visited_b: &mut [usize],
    stamp: usize,
    step_budget: &mut usize,
) -> bool {
    if *step_budget == 0 {
        return false;
    }
    *step_budget -= 1;
    let Some(neighbors) = adj.get(ia) else {
        return false;
    };
    for &ib in neighbors {
        if visited_b.get(ib).copied() == Some(stamp) {
            continue;
        }
        if let Some(v) = visited_b.get_mut(ib) {
            *v = stamp;
        }
        let can_take = match match_b.get(ib).copied().flatten() {
            None => true,
            Some(prev_ia) => kuhn_augment_dfs(prev_ia, adj, match_b, visited_b, stamp, step_budget),
        };
        if can_take {
            if let Some(slot) = match_b.get_mut(ib) {
                *slot = Some(ia);
            }
            return true;
        }
    }
    false
}

fn row_has_non_empty_common_cell(
    table: &dyn TableView,
    dense: Option<&DenseTable>,
    common_cols: &[(usize, usize)],
    row: usize,
    is_right: bool,
    options: &CompareOptions,
) -> bool {
    for &(ca, cb) in common_cols {
        let col = if is_right { cb } else { ca };
        let raw = match dense {
            Some(d) => d.cell(col, row).unwrap_or(""),
            None => table.cell(col, row).unwrap_or(""),
        };
        if !normalize_cell(raw, options.ignore_whitespace, options.ignore_case)
            .trim()
            .is_empty()
        {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn link_verified_widest_unique_matches(
    left: &dyn TableView,
    right: &dyn TableView,
    left_dense: Option<&DenseTable>,
    right_dense: Option<&DenseTable>,
    interned: &InternedPair,
    index: &IndexPair,
    subset: &[usize],
    common_cols: &[(usize, usize)],
    covers_all_common_cols: bool,
    exact_identity_cols: bool,
    ha_hdr: usize,
    ha: usize,
    hb_hdr: usize,
    hb: usize,
    options: &CompareOptions,
    row_a_to_b: &mut [Option<usize>],
    row_b_to_a: &mut [Option<usize>],
    pending_a: &mut usize,
    pending_b: &mut usize,
) {
    for ra in ha_hdr..ha {
        if row_a_to_b.get(ra).copied().flatten().is_some() {
            continue;
        }
        let key = IndexPair::extract_key_left(interned, subset, ra);
        if !IndexPair::is_key_non_empty(&key) {
            continue;
        }
        if let Some(spot) = index.query(&key) {
            if spot.count_a == 1 && spot.count_b == 1 {
                let rb = spot.first_b as usize;
                if rb >= hb_hdr
                    && rb < hb
                    && row_b_to_a.get(rb).copied().flatten().is_none()
                    && (covers_all_common_cols
                        || rows_equal_direct(
                            left,
                            right,
                            left_dense,
                            right_dense,
                            common_cols,
                            exact_identity_cols,
                            ra,
                            rb,
                            options,
                        ))
                {
                    if let (Some(slot_a), Some(slot_b)) =
                        (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                    {
                        *slot_a = Some(rb);
                        *slot_b = Some(ra);
                        *pending_a = pending_a.saturating_sub(1);
                        *pending_b = pending_b.saturating_sub(1);
                        if *pending_a == 0 || *pending_b == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn link_unique_matches_from_index(
    interned: &InternedPair,
    index: &IndexPair,
    subset: &[usize],
    ha_hdr: usize,
    ha: usize,
    hb_hdr: usize,
    hb: usize,
    row_a_to_b: &mut [Option<usize>],
    row_b_to_a: &mut [Option<usize>],
    pending_a: &mut usize,
    pending_b: &mut usize,
) {
    for ra in ha_hdr..ha {
        if row_a_to_b.get(ra).copied().flatten().is_some() {
            continue;
        }
        let key = IndexPair::extract_key_left(interned, subset, ra);
        if !IndexPair::is_key_non_empty(&key) {
            continue;
        }
        if let Some(spot) = index.query(&key) {
            if spot.count_a == 1 && spot.count_b == 1 {
                let rb = spot.first_b as usize;
                if rb >= hb_hdr && rb < hb && row_b_to_a.get(rb).copied().flatten().is_none() {
                    if let (Some(slot_a), Some(slot_b)) =
                        (row_a_to_b.get_mut(ra), row_b_to_a.get_mut(rb))
                    {
                        *slot_a = Some(rb);
                        *slot_b = Some(ra);
                        *pending_a = pending_a.saturating_sub(1);
                        *pending_b = pending_b.saturating_sub(1);
                        if *pending_a == 0 || *pending_b == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = FxHasher::default();
        h.write(bytes);
        self.0 = h.finish();
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        // Mix high bits into low bits for SwissTable H1/H2 split
        self.0 = i.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29) ^ i;
    }
}

type PrehashedU64Set =
    std::collections::HashSet<u64, std::hash::BuildHasherDefault<IdentityU64Hasher>>;

#[inline]
fn fast_hash_str(s: &str) -> u64 {
    let mut h = FxHasher::default();
    s.hash(&mut h);
    h.finish()
}

#[allow(clippy::too_many_arguments)]
fn compute_column_cardinalities(
    left: &dyn TableView,
    right: &dyn TableView,
    left_dense: Option<&DenseTable>,
    right_dense: Option<&DenseTable>,
    common_cols: &[(usize, usize)],
    ha_hdr: usize,
    hb_hdr: usize,
    options: &CompareOptions,
) -> Vec<usize> {
    const CHUNK: usize = 16;
    const MAX_CARD_SAMPLES: usize = 256;
    let ha = left.height();
    let hb = right.height();
    let left_start = ha_hdr.min(ha);
    let right_start = hb_hdr.min(hb);
    let step_left = (ha.saturating_sub(left_start) / MAX_CARD_SAMPLES).max(1);
    let step_right = (hb.saturating_sub(right_start) / MAX_CARD_SAMPLES).max(1);
    let mut out = vec![0usize; common_cols.len()];

    let trim_ws = options.ignore_whitespace;
    let ignore_case = options.ignore_case;
    let mut sets: Vec<PrehashedU64Set> = (0..CHUNK).map(|_| PrehashedU64Set::default()).collect();
    let mut last_hash: [u64; CHUNK] = [0; CHUNK];
    let mut has_last: [bool; CHUNK] = [false; CHUNK];

    for (chunk_idx, col_chunk) in common_cols.chunks(CHUNK).enumerate() {
        let base = chunk_idx * CHUNK;

        for set in sets.iter_mut().take(col_chunk.len()) {
            if set.capacity() > 4096 {
                *set = PrehashedU64Set::default();
            } else {
                set.clear();
            }
        }
        has_last.fill(false);

        for ra in (left_start..ha).step_by(step_left) {
            for (k, &(ca, _)) in col_chunk.iter().enumerate() {
                let raw = match left_dense {
                    Some(d) => d.cell(ca, ra).unwrap_or(""),
                    None => left.cell(ca, ra).unwrap_or(""),
                };
                if raw.is_empty() {
                    continue;
                }
                let h = if !ignore_case {
                    let s = if trim_ws { raw.trim() } else { raw };
                    if s.is_empty() {
                        continue;
                    }
                    fast_hash_str(s)
                } else {
                    let norm = normalize_cell(raw, trim_ws, true);
                    if norm.is_empty() {
                        continue;
                    }
                    fast_hash_str(&norm)
                };
                if has_last[k] && last_hash[k] == h {
                    continue;
                }
                last_hash[k] = h;
                has_last[k] = true;
                if let Some(set) = sets.get_mut(k) {
                    set.insert(h);
                }
            }
        }

        for (k, set) in sets.iter_mut().enumerate().take(col_chunk.len()) {
            if let Some(slot) = out.get_mut(base + k) {
                *slot += set.len();
            }
            if set.capacity() > 4096 {
                *set = PrehashedU64Set::default();
            } else {
                set.clear();
            }
        }
        has_last.fill(false);

        for rb in (right_start..hb).step_by(step_right) {
            for (k, &(_, cb)) in col_chunk.iter().enumerate() {
                let raw = match right_dense {
                    Some(d) => d.cell(cb, rb).unwrap_or(""),
                    None => right.cell(cb, rb).unwrap_or(""),
                };
                if raw.is_empty() {
                    continue;
                }
                let h = if !ignore_case {
                    let s = if trim_ws { raw.trim() } else { raw };
                    if s.is_empty() {
                        continue;
                    }
                    fast_hash_str(s)
                } else {
                    let norm = normalize_cell(raw, trim_ws, true);
                    if norm.is_empty() {
                        continue;
                    }
                    fast_hash_str(&norm)
                };
                if has_last[k] && last_hash[k] == h {
                    continue;
                }
                last_hash[k] = h;
                has_last[k] = true;
                if let Some(set) = sets.get_mut(k) {
                    set.insert(h);
                }
            }
        }

        for (k, set) in sets.iter().enumerate().take(col_chunk.len()) {
            if let Some(slot) = out.get_mut(base + k) {
                *slot += set.len();
            }
        }
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn has_pending_raw_hash_overlap(
    left: &dyn TableView,
    right: &dyn TableView,
    left_dense: Option<&DenseTable>,
    right_dense: Option<&DenseTable>,
    top_common_cols: &[(usize, usize)],
    subset: &[usize],
    ha_hdr: usize,
    ha: usize,
    hb_hdr: usize,
    hb: usize,
    row_a_to_b: &[Option<usize>],
    row_b_to_a: &[Option<usize>],
    options: &CompareOptions,
    pending_b_hashes: &mut FxHashSet<u64>,
    candidates_a: &mut Vec<(u64, usize)>,
) -> bool {
    pending_b_hashes.clear();
    for (rb, paired) in row_b_to_a.iter().enumerate().take(hb).skip(hb_hdr) {
        if paired.is_some() {
            continue;
        }
        if let Some(h) = hash_subset_if_non_empty(
            right,
            right_dense,
            top_common_cols,
            subset,
            rb,
            true,
            options,
        ) {
            pending_b_hashes.insert(h);
        }
    }
    if pending_b_hashes.is_empty() {
        return false;
    }

    candidates_a.clear();
    for (ra, paired) in row_a_to_b.iter().enumerate().take(ha).skip(ha_hdr) {
        if paired.is_some() {
            continue;
        }
        if let Some(h) = hash_subset_if_non_empty(
            left,
            left_dense,
            top_common_cols,
            subset,
            ra,
            false,
            options,
        ) {
            if pending_b_hashes.contains(&h) {
                candidates_a.push((h, ra));
            }
        }
    }
    if candidates_a.is_empty() {
        return false;
    }

    // Verify that at least one overlapping pending row in `left` is not already duplicated within
    // a short prefix of `left` (any key with `spot_a >= 2` cannot form a unique `1:1` match).
    if candidates_a.len() <= 64 {
        let probe_end = ha_hdr.saturating_add(1024).min(ha);
        for r in ha_hdr..probe_end {
            let Some(h_r) = hash_subset_if_non_empty(
                left,
                left_dense,
                top_common_cols,
                subset,
                r,
                false,
                options,
            ) else {
                continue;
            };
            candidates_a.retain(|&(cand_h, cand_ra)| {
                if cand_ra == r || cand_h != h_r {
                    return true;
                }
                !subset_cells_equal_left(
                    left,
                    left_dense,
                    top_common_cols,
                    subset,
                    cand_ra,
                    r,
                    options,
                )
            });
            if candidates_a.is_empty() {
                return false;
            }
        }
    }

    true
}

fn subset_cells_equal_left(
    left: &dyn TableView,
    left_dense: Option<&DenseTable>,
    top_common_cols: &[(usize, usize)],
    subset: &[usize],
    ra_a: usize,
    ra_b: usize,
    options: &CompareOptions,
) -> bool {
    for &bit in subset {
        let Some(&(ca, _)) = top_common_cols.get(bit) else {
            return false;
        };
        let raw_a = match left_dense {
            Some(d) => d.cell(ca, ra_a).unwrap_or(""),
            None => left.cell(ca, ra_a).unwrap_or(""),
        };
        let raw_b = match left_dense {
            Some(d) => d.cell(ca, ra_b).unwrap_or(""),
            None => left.cell(ca, ra_b).unwrap_or(""),
        };
        let norm_a = normalize_cell(raw_a, options.ignore_whitespace, options.ignore_case);
        let norm_b = normalize_cell(raw_b, options.ignore_whitespace, options.ignore_case);
        if norm_a != norm_b {
            return false;
        }
    }
    true
}

fn hash_subset_if_non_empty(
    table: &dyn TableView,
    dense: Option<&DenseTable>,
    top_common_cols: &[(usize, usize)],
    subset: &[usize],
    row: usize,
    is_right: bool,
    options: &CompareOptions,
) -> Option<u64> {
    let mut hasher = FxHasher::default();
    let mut any_non_empty = false;
    for &bit in subset {
        let &(ca, cb) = top_common_cols.get(bit)?;
        let col = if is_right { cb } else { ca };
        let raw = match dense {
            Some(d) => d.cell(col, row).unwrap_or(""),
            None => table.cell(col, row).unwrap_or(""),
        };
        let norm = normalize_cell(raw, options.ignore_whitespace, options.ignore_case);
        if !norm.is_empty() {
            any_non_empty = true;
        }
        norm.as_ref().hash(&mut hasher);
    }
    any_non_empty.then(|| hasher.finish())
}

#[allow(clippy::too_many_arguments)]
fn rows_equal_direct(
    left: &dyn TableView,
    right: &dyn TableView,
    left_dense: Option<&DenseTable>,
    right_dense: Option<&DenseTable>,
    common_cols: &[(usize, usize)],
    exact_identity_cols: bool,
    ra: usize,
    rb: usize,
    options: &CompareOptions,
) -> bool {
    let exact_mode =
        !options.ignore_whitespace && !options.ignore_case && options.ignore_epsilon.is_none();

    match (left_dense, right_dense) {
        (Some(da), Some(db)) => {
            if exact_identity_cols {
                return da.row_equals_exact(ra, db, rb);
            }
            if exact_mode {
                for &(ca, cb) in common_cols {
                    if da.cell(ca, ra) != db.cell(cb, rb) {
                        return false;
                    }
                }
                true
            } else {
                for &(ca, cb) in common_cols {
                    let va = da.cell(ca, ra).unwrap_or("");
                    let vb = db.cell(cb, rb).unwrap_or("");
                    if !cells_equal(va, vb, options) {
                        return false;
                    }
                }
                true
            }
        }
        _ => {
            for &(ca, cb) in common_cols {
                let va = left.cell(ca, ra).unwrap_or("");
                let vb = right.cell(cb, rb).unwrap_or("");
                if exact_mode {
                    if va != vb {
                        return false;
                    }
                } else if !cells_equal(va, vb, options) {
                    return false;
                }
            }
            true
        }
    }
}

fn hash_row_direct(
    table: &dyn TableView,
    dense: Option<&DenseTable>,
    common_cols: &[(usize, usize)],
    row: usize,
    is_right: bool,
    options: &CompareOptions,
) -> u64 {
    let mut hasher = FxHasher::default();
    for &(ca, cb) in common_cols {
        let col = if is_right { cb } else { ca };
        let raw = match dense {
            Some(d) => d.cell(col, row).unwrap_or(""),
            None => table.cell(col, row).unwrap_or(""),
        };
        let norm = normalize_cell(raw, options.ignore_whitespace, options.ignore_case);
        norm.as_ref().hash(&mut hasher);
    }
    hasher.finish()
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

        fn from_owned(rows: Vec<Vec<String>>) -> Self {
            let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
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
    fn test_stage0_empty_and_single_blank_tables() {
        let empty = TestTable::new(&[]);
        let blank_1x1 = TestTable::new(&[&["   "]]);
        let non_empty = TestTable::new(&[&["id", "name"], &["1", "Alice"]]);
        let opts = CompareOptions::default();

        // Both empty / blank -> 0 rows, 0 cols, no panic
        let res_both = align_tables(&empty, &blank_1x1, &opts);
        assert!(res_both.col_units_follow.is_empty());
        assert!(res_both.row_units_follow.is_empty());

        // Left empty -> all inserted
        let res_ins = align_tables(&blank_1x1, &non_empty, &opts);
        assert_eq!(
            res_ins.col_units_follow,
            vec![Unit::inserted(0), Unit::inserted(1)]
        );
        assert_eq!(
            res_ins.row_units_follow,
            vec![Unit::inserted(0), Unit::inserted(1)]
        );

        // Right empty -> all deleted
        let res_del = align_tables(&non_empty, &empty, &opts);
        assert_eq!(
            res_del.col_units_follow,
            vec![Unit::deleted(0), Unit::deleted(1)]
        );
        assert_eq!(
            res_del.row_units_follow,
            vec![Unit::deleted(0), Unit::deleted(1)]
        );
    }

    #[test]
    fn test_stationary_barrier_and_split_strategy_row100_to_row2_with_del50() {
        let mut left_rows = vec![vec!["id".to_string(), "val".to_string()]];
        for i in 1..=100 {
            left_rows.push(vec![format!("R{i}"), format!("v{i}")]);
        }

        // Right table: row 100 moved up to index 2, and row 50 deleted!
        let mut right_rows = vec![
            vec!["id".to_string(), "val".to_string()],
            vec!["R1".to_string(), "v1".to_string()],
            vec!["R100".to_string(), "v100_edited".to_string()],
        ];
        for i in 2..=99 {
            if i != 50 {
                right_rows.push(vec![format!("R{i}"), format!("v{i}")]);
            }
        }

        let left = TestTable::from_owned(left_rows);
        let right = TestTable::from_owned(right_rows);
        let opts = CompareOptions::default();

        let res = align_tables(&left, &right, &opts);

        // FollowTarget: unified row 2 is moved (100, 2), and deleted row 50 stays at unified row 51
        assert_eq!(res.row_units_follow[2], Unit::matched(100, 2));
        assert!(res.row_moved_flags[2]);
        assert_eq!(res.row_units_follow[51], Unit::deleted(50));
        assert!(!res.row_moved_flags[51]);

        // SplitDeleteInsert: both left and right indices are strictly monotonic!
        let (split_units, split_moved) = units_for_strategy(
            &res.row_units_follow,
            &res.row_moved_flags,
            MoveDisplayStrategy::SplitDeleteInsert,
        );
        assert!(split_moved.iter().all(|&m| !m));
        assert_eq!(split_units[2], Unit::inserted(2));
        assert_eq!(split_units[51], Unit::deleted(50));
        assert_eq!(split_units[101], Unit::deleted(100));

        let left_seq: Vec<usize> = split_units.iter().filter_map(|u| u.left).collect();
        let right_seq: Vec<usize> = split_units.iter().filter_map(|u| u.right).collect();
        assert!(left_seq.windows(2).all(|w| w[0] < w[1]));
        assert!(right_seq.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn test_duplicate_headers_and_empty_headers_and_rename() {
        let left = TestTable::new(&[
            &["id", "tag", "tag", "", "", "old_score"],
            &["1", "a", "b", "x1", "y1", "100"],
            &["2", "c", "d", "x2", "y2", "200"],
            &["3", "e", "f", "x3", "y3", "300"],
        ]);
        let right = TestTable::new(&[
            &["id", "tag", "tag", "", "", "new_score"],
            &["1", "a", "b", "x1", "y1", "100"],
            &["2", "c", "d", "x2", "y2", "200"],
            &["3", "e", "f", "x3", "y3", "999"],
        ]);

        let res = align_tables(&left, &right, &CompareOptions::default());
        assert_eq!(res.key_row_left, Some(0));
        assert_eq!(res.key_row_right, Some(0));
        for (c, &col_unit) in res.col_units_follow.iter().enumerate().take(6) {
            assert_eq!(col_unit, Unit::matched(c, c));
        }
        assert_eq!(
            res.col_renamed_flags,
            vec![false, false, false, false, false, true]
        );
    }

    #[test]
    fn test_luban_multirow_meta_headers() {
        let left = TestTable::new(&[
            &["##var", "id", "name", "atk"],
            &["##type", "int", "string", "int"],
            &["##desc", "ID", "Name", "Attack"],
            &["", "1001", "Sword", "50"],
            &["", "1002", "Bow", "40"],
        ]);
        let right = TestTable::new(&[
            &["##var", "id", "title", "atk"],
            &["##type", "int", "string", "int"],
            &["##group", "c,s", "c", "c,s"],
            &["##desc", "ID", "Title", "Attack"],
            &["", "1002", "Bow", "40"],
            &["", "1001", "Sword", "55"],
        ]);

        let res = align_tables(&left, &right, &CompareOptions::default());
        assert_eq!(res.key_row_left, Some(0));
        assert_eq!(res.key_row_right, Some(0));
        assert_eq!(res.frozen_rows_left, 3);
        assert_eq!(res.frozen_rows_right, 4);

        // Frozen header rows stay frozen at the top (`##group` inserted at right row 2)
        assert_eq!(
            &res.row_units_follow[..4],
            &[
                Unit::matched(0, 0),
                Unit::matched(1, 1),
                Unit::inserted(2),
                Unit::matched(2, 3),
            ]
        );
        assert!(res.row_is_header[..4].iter().all(|&h| h));
        assert!(!res.row_is_header[4]);
    }

    #[test]
    fn test_modified_primary_id_matched_by_remaining_subset_columns() {
        let left = TestTable::new(&[
            &["id", "email", "department", "role"],
            &["101", "alice@corp.io", "platform", "staff"],
            &["102", "bob@corp.io", "storage", "senior"],
            &["103", "carol@corp.io", "security", "principal"],
        ]);
        // Row 2 had its `id` edited from 102 -> 999, while email+department+role uniquely identify Bob!
        let right = TestTable::new(&[
            &["id", "email", "department", "role"],
            &["101", "alice@corp.io", "platform", "staff"],
            &["999", "bob@corp.io", "storage", "senior"],
            &["103", "carol@corp.io", "security", "principal"],
        ]);

        let res = align_tables(&left, &right, &CompareOptions::default());
        assert_eq!(
            res.row_units_follow,
            vec![
                Unit::matched(0, 0),
                Unit::matched(1, 1),
                Unit::matched(2, 2),
                Unit::matched(3, 3),
            ]
        );
    }

    #[test]
    fn test_neighbor_propagation_with_duplicate_and_blank_rows() {
        let left = TestTable::new(&[
            &["k", "v"],
            &["anchor_top", "1"],
            &["dup", "x"],
            &["dup", "x"],
            &["", ""],
            &["anchor_bot", "2"],
        ]);
        let right = TestTable::new(&[
            &["k", "v"],
            &["anchor_top", "1"],
            &["dup", "x"],
            &["dup", "x"],
            &["", ""],
            &["inserted", "9"],
            &["anchor_bot", "2"],
        ]);

        let res = align_tables(&left, &right, &CompareOptions::default());
        assert_eq!(
            res.row_units_follow,
            vec![
                Unit::matched(0, 0),
                Unit::matched(1, 1),
                Unit::matched(2, 2),
                Unit::matched(3, 3),
                Unit::matched(4, 4),
                Unit::inserted(5),
                Unit::matched(5, 6),
            ]
        );
    }
}
