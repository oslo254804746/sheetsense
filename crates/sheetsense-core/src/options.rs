/// Alignment unit mapping indices across left (old), right (new), and optional parent (ancestor) tables.
///
/// The `parent` field is reserved as `None` in Phase 1 for seamless Phase 2 3-way merge evolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Unit {
    /// Row or column index in the old (left / A) table.
    pub left: Option<usize>,
    /// Row or column index in the new (right / B) table.
    pub right: Option<usize>,
    /// Row or column index in the common ancestor (parent / P) table; always `None` in Phase 1.
    pub parent: Option<usize>,
}

impl Unit {
    /// Creates a Phase 1 two-way alignment unit (`parent: None`).
    #[inline]
    pub const fn new(left: Option<usize>, right: Option<usize>) -> Self {
        Self {
            left,
            right,
            parent: None,
        }
    }

    /// Creates a matched bilateral alignment unit `(Some(left), Some(right))`.
    #[inline]
    pub const fn matched(left: usize, right: usize) -> Self {
        Self::new(Some(left), Some(right))
    }

    /// Creates a pure deletion alignment unit `(Some(left), None)`.
    #[inline]
    pub const fn deleted(left: usize) -> Self {
        Self::new(Some(left), None)
    }

    /// Creates a pure insertion alignment unit `(None, Some(right))`.
    #[inline]
    pub const fn inserted(right: usize) -> Self {
        Self::new(None, Some(right))
    }

    /// Returns `true` when both `left` and `right` are `Some`.
    #[inline]
    pub const fn is_matched(&self) -> bool {
        self.left.is_some() && self.right.is_some()
    }
}

/// Header detection and multi-row frozen header configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum HeaderMode {
    /// Automatically detects the best header row pair within the first 12 rows.
    /// When `meta_prefix` is `Some(prefix)` (e.g. `"##"` for Luban config sheets),
    /// consecutive rows whose column 0 starts with `prefix` are frozen into the header block.
    Auto { meta_prefix: Option<String> },
    /// Explicit single-row header at the given 0-based row index (typically `0`).
    SingleRow(usize),
    /// Explicit multi-row frozen header (e.g., game config sheets where `key_row = 0` holds field names
    /// for column alignment and `frozen_rows = 3` freezes rows `0..3` in-place).
    MultiRow { key_row: usize, frozen_rows: usize },
    /// Headerless pure data matrix.
    None,
}

impl Default for HeaderMode {
    fn default() -> Self {
        Self::Auto {
            meta_prefix: Some("##".to_string()),
        }
    }
}

/// Row/column move presentation strategy in the `SideBySideGrid` view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum MoveDisplayStrategy {
    /// Default: follows the target (new) table's position so moved rows/columns align side-by-side
    /// and only genuinely modified cells inside them are highlighted.
    #[default]
    FollowTarget,
    /// Preserves strict monotonicity of physical indices on both left and right sides by splitting
    /// moved items into a deletion at the old position and an insertion at the new position.
    SplitDeleteInsert,
}

/// Comprehensive tabular comparison options.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CompareOptions {
    /// Header detection and multi-row freezing strategy.
    pub header_mode: HeaderMode,
    /// Explicit primary key column names; when empty, adaptive high-cardinality subset indexing is used.
    pub primary_keys: Vec<String>,
    /// Column names excluded from key indexing and cell modification checks.
    pub ignored_columns: Vec<String>,
    /// Whether row ordering is semantically meaningful (default: `true`).
    pub ordered: bool,
    /// Strategy for displaying moved rows/columns in `SideBySideGrid`.
    pub move_strategy: MoveDisplayStrategy,
    /// Number of unchanged context rows retained around diffs in folded views (default: `1`).
    pub context_rows: usize,
    /// Number of unchanged context columns retained around diffs in folded views (default: `1`).
    pub context_cols: usize,
    /// Whether to retain all unchanged rows in rendered output (default: `false`).
    pub show_unchanged_rows: bool,
    /// Whether to retain all unchanged columns in rendered output (default: `true`).
    pub show_unchanged_cols: bool,
    /// Trim leading and trailing whitespace when comparing cells (default: `false`).
    pub ignore_whitespace: bool,
    /// Case-insensitive cell and header comparison (default: `false`).
    pub ignore_case: bool,
    /// Optional floating-point numeric tolerance `epsilon` (e.g., `Some(1e-6)`).
    pub ignore_epsilon: Option<f64>,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            header_mode: HeaderMode::default(),
            primary_keys: Vec::new(),
            ignored_columns: Vec::new(),
            ordered: true,
            move_strategy: MoveDisplayStrategy::FollowTarget,
            context_rows: 1,
            context_cols: 1,
            show_unchanged_rows: false,
            show_unchanged_cols: true,
            ignore_whitespace: false,
            ignore_case: false,
            ignore_epsilon: None,
        }
    }
}
