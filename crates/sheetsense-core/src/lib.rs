#![cfg_attr(test, allow(clippy::unwrap_used))]
//! `sheetsense-core`: Zero-IO pure-Rust tabular alignment and structural diff kernel.
//!
//! Designed to compile cleanly on `wasm32-unknown-unknown` with zero external binary dependencies,
//! panic-free `Option`-based bounds handling, and `f64` floating-point quality thresholds.

pub mod align;
pub mod diff;
pub mod index;
pub mod mover;
pub mod options;
pub mod table;

pub use align::{
    align_tables, stationary_barrier_merge, units_for_strategy, validate_options_for_tables,
    AlignmentResult, ConfigError,
};
pub use diff::{
    build_side_by_side_grid, build_structured_diff, compare_tables, compute_diff_summary, CellDiff,
    ColumnDiff, ColumnStatus, CompareOutput, DiffOp, DiffSummary, MoveRecord, RowDiff, RowKind,
    SideBySideGrid, StructuredDiff,
};
pub use index::{IndexPair, KeyVec, RowSpot};
pub use mover::{build_contiguous_blocks, detect_moved_pairs, Block};
pub use options::{CompareOptions, HeaderMode, MoveDisplayStrategy, Unit};
pub use table::{
    cells_equal, normalize_cell, numbers_within_epsilon, DenseTable, InternedPair, InternedTable,
    SymbolId, TableAllocationError, TableView, DEFAULT_MAX_TABLE_BYTES, DEFAULT_MAX_TABLE_CELLS,
};
