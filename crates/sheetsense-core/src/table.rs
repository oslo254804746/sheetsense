use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHasher};

use crate::options::CompareOptions;

/// Read-only two-dimensional tabular view abstraction.
///
/// Implementations must guarantee that out-of-bounds `(col, row)` queries return `None`
/// and never panic.
pub trait TableView {
    /// Number of columns in the table.
    fn width(&self) -> usize;

    /// Number of rows in the table.
    fn height(&self) -> usize;

    /// Returns the string slice at `(col, row)` (both 0-indexed), or `None` if out of bounds.
    fn cell(&self, col: usize, row: usize) -> Option<&str>;

    /// Optional $O(1)$ reference-counted [`DenseTable`] clone when backed by [`DenseTable`].
    #[inline]
    fn as_dense_cow(&self) -> Option<DenseTable> {
        None
    }

    /// Returns `true` if `width == 0 || height == 0` or every cell is empty / whitespace-only.
    fn is_effectively_empty(&self) -> bool {
        let w = self.width();
        let h = self.height();
        if w == 0 || h == 0 {
            return true;
        }
        (0..h).all(|r| {
            (0..w).all(|c| match self.cell(c, r) {
                Some(s) => s.trim().is_empty(),
                None => true,
            })
        })
    }
}

impl<T: TableView + ?Sized> TableView for &T {
    #[inline]
    fn width(&self) -> usize {
        (**self).width()
    }

    #[inline]
    fn height(&self) -> usize {
        (**self).height()
    }

    #[inline]
    fn cell(&self, col: usize, row: usize) -> Option<&str> {
        (**self).cell(col, row)
    }

    #[inline]
    fn as_dense_cow(&self) -> Option<DenseTable> {
        (**self).as_dense_cow()
    }

    #[inline]
    fn is_effectively_empty(&self) -> bool {
        (**self).is_effectively_empty()
    }
}

impl<T: TableView + ?Sized> TableView for Box<T> {
    #[inline]
    fn width(&self) -> usize {
        (**self).width()
    }

    #[inline]
    fn height(&self) -> usize {
        (**self).height()
    }

    #[inline]
    fn cell(&self, col: usize, row: usize) -> Option<&str> {
        (**self).cell(col, row)
    }

    #[inline]
    fn as_dense_cow(&self) -> Option<DenseTable> {
        (**self).as_dense_cow()
    }

    #[inline]
    fn is_effectively_empty(&self) -> bool {
        (**self).is_effectively_empty()
    }
}

/// Default upper bound on materialized cells in a single [`DenseTable`] (`64,000,000` cells).
pub const DEFAULT_MAX_TABLE_CELLS: usize = 64_000_000;

/// Default upper bound on total arena bytes (`buf + offsets + lens`) in a single [`DenseTable`] (`512 MiB`).
pub const DEFAULT_MAX_TABLE_BYTES: usize = 512 * 1024 * 1024;

/// Error returned when constructing a [`DenseTable`] whose dimensions or memory footprint
/// overflow or exceed configured safety limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableAllocationError {
    /// `width * height` or internal arena byte accounting overflowed `usize`.
    DimensionsOverflow {
        /// Requested column count.
        width: usize,
        /// Requested row count.
        height: usize,
    },
    /// Total cells (`width * height`) exceeded `max_cells`.
    CellLimitExceeded {
        /// Requested cell count.
        cells: usize,
        /// Configured cell cap.
        max_cells: usize,
    },
    /// Estimated arena memory (`utf8_bytes + offsets + lens`) exceeded `max_bytes`.
    ByteLimitExceeded {
        /// Estimated arena footprint in bytes.
        bytes: usize,
        /// Configured byte cap.
        max_bytes: usize,
    },
    /// Underlying allocator refused the requested reservation.
    OutOfMemory,
}

impl std::fmt::Display for TableAllocationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DimensionsOverflow { width, height } => {
                write!(f, "table dimensions {height}x{width} overflowed usize")
            }
            Self::CellLimitExceeded { cells, max_cells } => write!(
                f,
                "table cell count ({cells}) exceeds maximum limit ({max_cells})"
            ),
            Self::ByteLimitExceeded { bytes, max_bytes } => write!(
                f,
                "table arena footprint ({bytes} bytes) exceeds maximum limit ({max_bytes} bytes)"
            ),
            Self::OutOfMemory => write!(f, "failed to reserve memory for DenseTable"),
        }
    }
}

impl std::error::Error for TableAllocationError {}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct DenseArena {
    buf: String,
    offsets: Vec<usize>,
    lens: Vec<u32>,
    has_oversized: bool,
}

impl DenseArena {
    fn validate_and_reserve(
        width: usize,
        height: usize,
        byte_cap: usize,
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<(usize, String, Vec<usize>, Vec<u32>), TableAllocationError> {
        let total = width
            .checked_mul(height)
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        if total == 0 {
            return Ok((0, String::new(), Vec::new(), Vec::new()));
        }
        if total > max_cells {
            return Err(TableAllocationError::CellLimitExceeded {
                cells: total,
                max_cells,
            });
        }
        let offsets_len = total
            .checked_add(1)
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        let offsets_bytes = offsets_len
            .checked_mul(std::mem::size_of::<usize>())
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        let lens_bytes = total
            .checked_mul(std::mem::size_of::<u32>())
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        let est_bytes = byte_cap
            .checked_add(offsets_bytes)
            .and_then(|acc| acc.checked_add(lens_bytes))
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        if est_bytes > max_bytes {
            return Err(TableAllocationError::ByteLimitExceeded {
                bytes: est_bytes,
                max_bytes,
            });
        }

        let mut buf = String::new();
        buf.try_reserve_exact(byte_cap)
            .map_err(|_| TableAllocationError::OutOfMemory)?;
        let mut offsets = Vec::new();
        offsets
            .try_reserve_exact(offsets_len)
            .map_err(|_| TableAllocationError::OutOfMemory)?;
        let mut lens = Vec::new();
        lens.try_reserve_exact(total)
            .map_err(|_| TableAllocationError::OutOfMemory)?;

        Ok((total, buf, offsets, lens))
    }

    fn try_from_rows(
        rows: &[Vec<String>],
        width: usize,
        height: usize,
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<Self, TableAllocationError> {
        let mut byte_cap = 0usize;
        for row in rows.iter().take(height) {
            for cell in row.iter().take(width) {
                byte_cap = byte_cap
                    .checked_add(cell.len())
                    .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
            }
        }

        let (total, mut buf, mut offsets, mut lens) =
            Self::validate_and_reserve(width, height, byte_cap, max_cells, max_bytes)?;
        if total == 0 {
            return Ok(Self::default());
        }

        let mut has_oversized = false;
        offsets.push(0);

        for r in 0..height {
            if let Some(row) = rows.get(r) {
                for c in 0..width {
                    let s = row.get(c).map_or("", String::as_str);
                    buf.push_str(s);
                    offsets.push(buf.len());
                    match u32::try_from(s.len()) {
                        Ok(len_u32) => lens.push(len_u32),
                        Err(_) => {
                            has_oversized = true;
                            lens.push(u32::MAX);
                        }
                    }
                }
            } else {
                for _ in 0..width {
                    offsets.push(buf.len());
                    lens.push(0);
                }
            }
        }

        Ok(Self {
            buf,
            offsets,
            lens,
            has_oversized,
        })
    }

    fn try_from_flat_slice(
        cells: &[String],
        width: usize,
        height: usize,
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<Self, TableAllocationError> {
        let total_check = width
            .checked_mul(height)
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        let mut byte_cap = 0usize;
        for cell in cells.iter().take(total_check) {
            byte_cap = byte_cap
                .checked_add(cell.len())
                .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        }

        let (total, mut buf, mut offsets, mut lens) =
            Self::validate_and_reserve(width, height, byte_cap, max_cells, max_bytes)?;
        if total == 0 {
            return Ok(Self::default());
        }

        let mut has_oversized = false;
        offsets.push(0);

        for idx in 0..total {
            let s = cells.get(idx).map_or("", String::as_str);
            buf.push_str(s);
            offsets.push(buf.len());
            match u32::try_from(s.len()) {
                Ok(len_u32) => lens.push(len_u32),
                Err(_) => {
                    has_oversized = true;
                    lens.push(u32::MAX);
                }
            }
        }

        Ok(Self {
            buf,
            offsets,
            lens,
            has_oversized,
        })
    }
}

/// Contiguous arena-backed row-major in-memory table with $O(1)$ reference-counted cloning.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DenseTable {
    arena: Arc<DenseArena>,
    width: usize,
    height: usize,
}

#[cfg(feature = "serde")]
impl serde::Serialize for DenseTable {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct DenseTableSer<'a> {
            cells: Vec<&'a str>,
            width: usize,
            height: usize,
        }

        let total = self.width.saturating_mul(self.height);
        let mut cells = Vec::with_capacity(total);
        for r in 0..self.height {
            for c in 0..self.width {
                cells.push(self.cell(c, r).unwrap_or(""));
            }
        }
        DenseTableSer {
            cells,
            width: self.width,
            height: self.height,
        }
        .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for DenseTable {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct DenseTableDe {
            cells: Vec<String>,
            width: usize,
            height: usize,
        }

        let de = DenseTableDe::deserialize(deserializer)?;
        Self::try_from_flat(de.width, de.height, de.cells).map_err(serde::de::Error::custom)
    }
}

impl DenseTable {
    /// Fallibly constructs a rectangular `DenseTable` under explicit `max_cells` and `max_bytes`
    /// caps without panicking on overflow or excessive jagged dimensions.
    pub fn try_new_with_limits(
        rows: Vec<Vec<String>>,
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<Self, TableAllocationError> {
        if rows.is_empty() {
            return Ok(Self::empty());
        }
        let height = rows.len();
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        if width == 0 {
            return Ok(Self {
                arena: Arc::new(DenseArena::default()),
                width: 0,
                height,
            });
        }
        let arena = DenseArena::try_from_rows(&rows, width, height, max_cells, max_bytes)?;
        Ok(Self {
            arena: Arc::new(arena),
            width,
            height,
        })
    }

    /// Fallibly constructs a rectangular `DenseTable` using [`DEFAULT_MAX_TABLE_CELLS`] and
    /// [`DEFAULT_MAX_TABLE_BYTES`].
    pub fn try_new(rows: Vec<Vec<String>>) -> Result<Self, TableAllocationError> {
        Self::try_new_with_limits(rows, DEFAULT_MAX_TABLE_CELLS, DEFAULT_MAX_TABLE_BYTES)
    }

    /// Fallibly constructs a `DenseTable` from a flat row-major cell vector under explicit
    /// `max_cells` and `max_bytes` limits.
    pub fn try_from_flat_with_limits(
        width: usize,
        height: usize,
        cells: Vec<String>,
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<Self, TableAllocationError> {
        if width == 0 || height == 0 {
            return Ok(Self {
                arena: Arc::new(DenseArena::default()),
                width,
                height,
            });
        }
        let arena = DenseArena::try_from_flat_slice(&cells, width, height, max_cells, max_bytes)?;
        Ok(Self {
            arena: Arc::new(arena),
            width,
            height,
        })
    }

    /// Fallibly constructs a `DenseTable` from a flat row-major cell vector using
    /// [`DEFAULT_MAX_TABLE_CELLS`] and [`DEFAULT_MAX_TABLE_BYTES`].
    pub fn try_from_flat(
        width: usize,
        height: usize,
        cells: Vec<String>,
    ) -> Result<Self, TableAllocationError> {
        Self::try_from_flat_with_limits(
            width,
            height,
            cells,
            DEFAULT_MAX_TABLE_CELLS,
            DEFAULT_MAX_TABLE_BYTES,
        )
    }

    /// Constructs a rectangular `DenseTable` from potentially jagged rows.
    ///
    /// Shorter rows are padded with empty strings up to the maximum row width across the table.
    /// If dimensions overflow or exceed [`DEFAULT_MAX_TABLE_CELLS`] / [`DEFAULT_MAX_TABLE_BYTES`],
    /// returns [`Self::empty()`] instead of panicking; use [`Self::try_new`] when a structured
    /// [`TableAllocationError`] is desired.
    pub fn new(rows: Vec<Vec<String>>) -> Self {
        Self::try_new(rows).unwrap_or_else(|_| Self::empty())
    }

    /// Constructs a `DenseTable` from a flat row-major cell vector, safely padding missing trailing
    /// cells with empty strings if `cells.len() < width * height`.
    ///
    /// Never panics on invalid or overflowing `(width, height)` (such as `(usize::MAX, 1)`),
    /// returning [`Self::empty()`] when limits are exceeded; use [`Self::try_from_flat`] to
    /// inspect [`TableAllocationError`].
    pub fn from_flat(width: usize, height: usize, cells: Vec<String>) -> Self {
        Self::try_from_flat(width, height, cells).unwrap_or_else(|_| Self::empty())
    }

    /// Creates an empty `0x0` table.
    #[inline]
    pub fn empty() -> Self {
        Self {
            arena: Arc::new(DenseArena::default()),
            width: 0,
            height: 0,
        }
    }

    /// Number of columns in the table.
    #[inline]
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Number of rows in the table.
    #[inline]
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Returns the string slice at `(col, row)`, or `None` if out of bounds.
    #[inline]
    pub fn cell(&self, col: usize, row: usize) -> Option<&str> {
        if col >= self.width || row >= self.height {
            return None;
        }
        let idx = row.checked_mul(self.width)?.checked_add(col)?;
        let start = *self.arena.offsets.get(idx)?;
        let end = *self.arena.offsets.get(idx.checked_add(1)?)?;
        self.arena.buf.get(start..end)
    }

    /// Fast exact row equality check across all columns when two `DenseTable`s have equal width.
    ///
    /// Compares the contiguous per-cell `u32` length slice and contiguous UTF-8 byte range in two
    /// slice `memcmp` operations without chasing per-cell pointers.
    #[inline]
    pub fn row_equals_exact(&self, row_a: usize, other: &Self, row_b: usize) -> bool {
        if self.width != other.width || row_a >= self.height || row_b >= other.height {
            return false;
        }
        if self.width == 0 {
            return true;
        }
        let Some(a0) = row_a.checked_mul(self.width) else {
            return false;
        };
        let Some(a1) = a0.checked_add(self.width) else {
            return false;
        };
        let Some(b0) = row_b.checked_mul(other.width) else {
            return false;
        };
        let Some(b1) = b0.checked_add(other.width) else {
            return false;
        };
        if !self.arena.has_oversized && !other.arena.has_oversized {
            let (Some(la), Some(lb)) = (self.arena.lens.get(a0..a1), other.arena.lens.get(b0..b1))
            else {
                return false;
            };
            if la != lb {
                return false;
            }
            let (Some(&ba0), Some(&ba1), Some(&bb0), Some(&bb1)) = (
                self.arena.offsets.get(a0),
                self.arena.offsets.get(a1),
                other.arena.offsets.get(b0),
                other.arena.offsets.get(b1),
            ) else {
                return false;
            };
            return match (
                self.arena.buf.as_bytes().get(ba0..ba1),
                other.arena.buf.as_bytes().get(bb0..bb1),
            ) {
                (Some(sa), Some(sb)) => sa == sb,
                _ => false,
            };
        }
        (0..self.width).all(|c| self.cell(c, row_a) == other.cell(c, row_b))
    }

    /// Updates the cell at `(col, row)` in-place (performing copy-on-write if shared).
    ///
    /// Returns `true` if `(col, row)` was within bounds and updated, or `false` if out of bounds.
    pub fn set_cell(&mut self, col: usize, row: usize, value: impl Into<String>) -> bool {
        if col >= self.width || row >= self.height {
            return false;
        }
        let Some(target_idx) = row
            .checked_mul(self.width)
            .and_then(|base| base.checked_add(col))
        else {
            return false;
        };
        let total = self.width.saturating_mul(self.height);
        if target_idx >= total {
            return false;
        }
        let new_val: String = value.into();
        let start = self.arena.offsets.get(target_idx).copied().unwrap_or(0);
        let end = self
            .arena
            .offsets
            .get(target_idx.saturating_add(1))
            .copied()
            .unwrap_or(start);
        if self.arena.buf.get(start..end) == Some(new_val.as_str()) {
            return true;
        }
        if end.saturating_sub(start) == new_val.len() {
            let arena_mut = Arc::make_mut(&mut self.arena);
            if start <= end && end <= arena_mut.buf.len() {
                arena_mut.buf.replace_range(start..end, &new_val);
                return true;
            }
        }

        let new_byte_cap = self
            .arena
            .buf
            .len()
            .saturating_sub(end.saturating_sub(start))
            .saturating_add(new_val.len());
        let mut buf = String::with_capacity(new_byte_cap);
        let mut offsets = Vec::with_capacity(total.saturating_add(1));
        let mut lens = Vec::with_capacity(total);
        let mut has_oversized = false;
        offsets.push(0);

        for idx in 0..total {
            let s = if idx == target_idx {
                new_val.as_str()
            } else {
                let s0 = self.arena.offsets.get(idx).copied().unwrap_or(0);
                let s1 = self
                    .arena
                    .offsets
                    .get(idx.saturating_add(1))
                    .copied()
                    .unwrap_or(s0);
                self.arena.buf.get(s0..s1).unwrap_or("")
            };
            buf.push_str(s);
            offsets.push(buf.len());
            match u32::try_from(s.len()) {
                Ok(len_u32) => lens.push(len_u32),
                Err(_) => {
                    has_oversized = true;
                    lens.push(u32::MAX);
                }
            }
        }

        self.arena = Arc::new(DenseArena {
            buf,
            offsets,
            lens,
            has_oversized,
        });
        true
    }

    /// Trims trailing all-blank (empty or whitespace-only) rows and columns.
    ///
    /// Strictly guarded by `height > 0` and `width > 0` bounds so empty or all-blank tables
    /// cleanly collapse to `0x0` without underflow.
    pub fn trim_trailing_blank(&mut self) {
        let mut new_height = self.height;
        while new_height > 0 {
            let last_row = new_height - 1;
            let is_blank =
                (0..self.width).all(|c| self.cell(c, last_row).is_none_or(|s| s.trim().is_empty()));
            if is_blank {
                new_height -= 1;
            } else {
                break;
            }
        }

        if new_height == 0 || self.width == 0 {
            self.width = 0;
            self.height = 0;
            self.arena = Arc::new(DenseArena::default());
            return;
        }

        let old_width = self.width;
        let mut new_width = old_width;
        while new_width > 0 {
            let last_col = new_width - 1;
            let is_col_blank =
                (0..new_height).all(|r| self.cell(last_col, r).is_none_or(|s| s.trim().is_empty()));
            if is_col_blank {
                new_width -= 1;
            } else {
                break;
            }
        }

        if new_width == 0 {
            self.width = 0;
            self.height = 0;
            self.arena = Arc::new(DenseArena::default());
            return;
        }

        if new_width < old_width || new_height < self.height {
            let total = new_width.saturating_mul(new_height);
            let mut byte_cap = 0usize;
            for r in 0..new_height {
                for c in 0..new_width {
                    byte_cap += self.cell(c, r).map_or(0, str::len);
                }
            }
            let mut buf = String::with_capacity(byte_cap);
            let mut offsets = Vec::with_capacity(total.saturating_add(1));
            let mut lens = Vec::with_capacity(total);
            let mut has_oversized = false;
            offsets.push(0);

            for r in 0..new_height {
                for c in 0..new_width {
                    let s = self.cell(c, r).unwrap_or("");
                    buf.push_str(s);
                    offsets.push(buf.len());
                    match u32::try_from(s.len()) {
                        Ok(len_u32) => lens.push(len_u32),
                        Err(_) => {
                            has_oversized = true;
                            lens.push(u32::MAX);
                        }
                    }
                }
            }

            self.width = new_width;
            self.height = new_height;
            self.arena = Arc::new(DenseArena {
                buf,
                offsets,
                lens,
                has_oversized,
            });
        }
    }
}

impl TableView for DenseTable {
    #[inline]
    fn width(&self) -> usize {
        self.width
    }

    #[inline]
    fn height(&self) -> usize {
        self.height
    }

    #[inline]
    fn cell(&self, col: usize, row: usize) -> Option<&str> {
        DenseTable::cell(self, col, row)
    }

    #[inline]
    fn as_dense_cow(&self) -> Option<DenseTable> {
        Some(self.clone())
    }

    #[inline]
    fn is_effectively_empty(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return true;
        }
        self.arena.buf.trim().is_empty()
    }
}

/// Interned 32-bit cell token identifier.
///
/// `SymbolId::EMPTY` (`SymbolId(0)`) is reserved for empty/blank normalized cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SymbolId(pub u32);

impl SymbolId {
    /// Reserved symbol representing an empty normalized cell (`0`).
    pub const EMPTY: Self = Self(0);

    /// Returns `true` if this symbol is `SymbolId::EMPTY` (`0`).
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Normalizes a raw cell string according to whitespace and case sensitivity flags.
///
/// Returns `Cow::Borrowed` without heap allocation whenever `ignore_case` is `false`
/// or `raw` contains no uppercase/titlecase characters requiring lowercase conversion.
#[inline]
pub fn normalize_cell(raw: &str, ignore_whitespace: bool, ignore_case: bool) -> Cow<'_, str> {
    let trimmed = if ignore_whitespace { raw.trim() } else { raw };
    if !ignore_case || trimmed.is_empty() {
        return Cow::Borrowed(trimmed);
    }
    if trimmed.is_ascii() {
        if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(trimmed.to_ascii_lowercase())
        } else {
            Cow::Borrowed(trimmed)
        }
    } else {
        let needs_lower = trimmed.chars().any(|c| {
            if c.is_ascii() {
                c.is_ascii_uppercase()
            } else {
                c.is_uppercase() || c.to_lowercase().ne(std::iter::once(c))
            }
        });
        if needs_lower {
            Cow::Owned(trimmed.to_lowercase())
        } else {
            Cow::Borrowed(trimmed)
        }
    }
}

fn parse_canonical_decimal(raw: &str) -> Option<(bool, &str, &str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (neg, unsigned) = if let Some(rest) = trimmed.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        (false, rest)
    } else {
        (false, trimmed)
    };
    if unsigned.is_empty() {
        return None;
    }
    let (int_raw, frac_raw) = match unsigned.split_once('.') {
        Some((i, f)) => {
            if f.contains('.') {
                return None;
            }
            (i, f)
        }
        None => (unsigned, ""),
    };
    if int_raw.is_empty() && frac_raw.is_empty() {
        return None;
    }
    if !int_raw.bytes().all(|b| b.is_ascii_digit()) || !frac_raw.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int_digits = int_raw.trim_start_matches('0');
    let frac_digits = frac_raw.trim_end_matches('0');
    let normalized_neg = if int_digits.is_empty() && frac_digits.is_empty() {
        false
    } else {
        neg
    };
    Some((normalized_neg, int_digits, frac_digits))
}

fn parse_scaled_i128(
    neg: bool,
    int_digits: &str,
    frac_digits: &str,
    target_scale: usize,
) -> Option<i128> {
    let mut acc: i128 = 0;
    let mut push_digit = |d: i128| -> Option<()> {
        acc = acc.checked_mul(10)?;
        if neg {
            acc = acc.checked_sub(d)?;
        } else {
            acc = acc.checked_add(d)?;
        }
        Some(())
    };

    for b in int_digits.bytes() {
        push_digit(i128::from(b - b'0'))?;
    }
    for i in 0..target_scale {
        let digit = frac_digits
            .as_bytes()
            .get(i)
            .map_or(0, |&b| i128::from(b - b'0'));
        push_digit(digit)?;
    }
    Some(acc)
}

/// Exact-first numeric tolerance comparison supporting arbitrary-precision integer distinction
/// (e.g. `2^53` vs `2^53 + 1` under `eps = 0.0`) and 128-bit scaled fixed-point arithmetic before
/// falling back to IEEE-754 `f64` for scientific notation.
pub fn numbers_within_epsilon(a: &str, b: &str, eps: f64) -> bool {
    if eps.is_nan() || eps < 0.0 {
        return false;
    }
    if !eps.is_finite() {
        return a.trim().parse::<f64>().is_ok_and(f64::is_finite)
            && b.trim().parse::<f64>().is_ok_and(f64::is_finite);
    }

    if let (Some((na, ia, fa)), Some((nb, ib, fb))) =
        (parse_canonical_decimal(a), parse_canonical_decimal(b))
    {
        if (na, ia, fa) == (nb, ib, fb) {
            return true;
        }
        if eps == 0.0 {
            return false;
        }
        if fa.is_empty() && fb.is_empty() {
            if eps < 1.0 {
                return false;
            }
            if let (Some(va), Some(vb)) = (
                parse_scaled_i128(na, ia, "", 0),
                parse_scaled_i128(nb, ib, "", 0),
            ) {
                let diff = va.abs_diff(vb);
                if eps >= (u128::MAX as f64) {
                    return true;
                }
                let max_int_diff = eps.floor() as u128;
                return diff <= max_int_diff;
            }
        } else {
            let scale = fa.len().max(fb.len());
            if scale <= 18 {
                if let (Some(va), Some(vb)) = (
                    parse_scaled_i128(na, ia, fa, scale),
                    parse_scaled_i128(nb, ib, fb, scale),
                ) {
                    let diff_scaled = va.abs_diff(vb);
                    if diff_scaled < (1u128 << 53) {
                        let scale_i32 = i32::try_from(scale).unwrap_or(0);
                        let pow10 = 10_f64.powi(scale_i32);
                        return (diff_scaled as f64) / pow10 <= eps * (1.0 + 1e-12);
                    }
                }
            }
        }
    }

    match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
        (Ok(fa), Ok(fb)) => fa.is_finite() && fb.is_finite() && (fa - fb).abs() <= eps,
        _ => false,
    }
}

/// Compares two cell strings under `CompareOptions` (whitespace, case, and optional numeric epsilon).
pub fn cells_equal(a: &str, b: &str, options: &CompareOptions) -> bool {
    if a == b {
        return true;
    }
    let na = normalize_cell(a, options.ignore_whitespace, options.ignore_case);
    let nb = normalize_cell(b, options.ignore_whitespace, options.ignore_case);
    if na == nb {
        return true;
    }
    let Some(eps) = options.ignore_epsilon else {
        return false;
    };
    numbers_within_epsilon(a, b, eps)
}

/// Single-table interned view storing per-column `SymbolId`s, data-region column cardinalities,
/// and precomputed `u64` row hashes.
#[derive(Debug, Clone)]
pub struct InternedTable {
    width: usize,
    height: usize,
    syms: Vec<SymbolId>,
    cardinalities: Vec<usize>,
    row_hashes: Vec<u64>,
}

impl InternedTable {
    /// Interns all cells of `table`, computing per-column distinct non-empty symbol counts
    /// over data rows `hdr_rows..table.height()`.
    pub fn new(table: &dyn TableView, hdr_rows: usize, options: &CompareOptions) -> Self {
        let width = table.width();
        let height = table.height();
        let total = width.saturating_mul(height);
        let mut syms = vec![SymbolId::EMPTY; total];
        let mut cardinalities = vec![0usize; width];

        if width > 0 && height > 0 {
            let mut pool: FxHashMap<Cow<'_, str>, SymbolId> =
                FxHashMap::with_capacity_and_hasher(height, Default::default());
            let mut seen: Vec<bool> = Vec::new();
            let data_start = hdr_rows.min(height);

            for (col, card_slot) in cardinalities.iter_mut().enumerate() {
                pool.clear();
                let mut next_id: u32 = 1;

                for row in 0..height {
                    let raw = table.cell(col, row).unwrap_or("");
                    let norm = normalize_cell(raw, options.ignore_whitespace, options.ignore_case);
                    let sym = if norm.is_empty() {
                        SymbolId::EMPTY
                    } else if let Some(&existing) = pool.get(&norm) {
                        existing
                    } else {
                        let assigned = SymbolId(next_id);
                        next_id = next_id.saturating_add(1);
                        pool.insert(norm, assigned);
                        assigned
                    };
                    if let Some(slot) = syms.get_mut(row.saturating_mul(width).saturating_add(col))
                    {
                        *slot = sym;
                    }
                }

                seen.clear();
                seen.resize((next_id as usize).saturating_add(1), false);
                let mut card = 0usize;
                for row in data_start..height {
                    let sym = syms
                        .get(row.saturating_mul(width).saturating_add(col))
                        .copied()
                        .unwrap_or(SymbolId::EMPTY);
                    if sym.is_empty() {
                        continue;
                    }
                    if let Some(flag) = seen.get_mut(sym.0 as usize) {
                        if !*flag {
                            *flag = true;
                            card += 1;
                        }
                    }
                }
                *card_slot = card;
            }
        }

        let mut row_hashes = Vec::with_capacity(height);
        for row in 0..height {
            let mut hasher = FxHasher::default();
            if width > 0 {
                let start = row.saturating_mul(width);
                let end = start.saturating_add(width);
                if let Some(slice) = syms.get(start..end) {
                    slice.hash(&mut hasher);
                }
            }
            row_hashes.push(hasher.finish());
        }

        Self {
            width,
            height,
            syms,
            cardinalities,
            row_hashes,
        }
    }

    /// Number of columns in the interned table.
    #[inline]
    pub const fn width(&self) -> usize {
        self.width
    }

    /// Number of rows in the interned table.
    #[inline]
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Distinct non-empty symbol count in `col` across the data region.
    #[inline]
    pub fn col_cardinality(&self, col: usize) -> usize {
        self.cardinalities.get(col).copied().unwrap_or(0)
    }

    /// Returns the `SymbolId` at `(col, row)`, or `SymbolId::EMPTY` if out of bounds.
    #[inline]
    pub fn sym(&self, col: usize, row: usize) -> SymbolId {
        if col >= self.width || row >= self.height {
            return SymbolId::EMPTY;
        }
        let Some(idx) = row
            .checked_mul(self.width)
            .and_then(|base| base.checked_add(col))
        else {
            return SymbolId::EMPTY;
        };
        self.syms.get(idx).copied().unwrap_or(SymbolId::EMPTY)
    }

    /// Precomputed `u64` hash of all column `SymbolId`s in `row`.
    #[inline]
    pub fn row_hash(&self, row: usize) -> u64 {
        self.row_hashes.get(row).copied().unwrap_or(0)
    }
}

/// Joint column-pair symbol interner for `left` and `right` tables across paired common columns.
///
/// Reuses a single `FxHashMap` cleared between column pairs so the symbol pool stays hot in CPU
/// cache even on 20,000 x 80 sheets, and stores compact row-major `SymbolId` matrices for fast
/// multi-subset key extraction and SIMD slice row equality checks.
#[derive(Debug, Clone)]
pub struct InternedPair {
    common_cols: Vec<(usize, usize)>,
    num_common: usize,
    left_height: usize,
    right_height: usize,
    syms_left: Vec<SymbolId>,
    syms_right: Vec<SymbolId>,
    cardinalities: Vec<usize>,
    max_sym_ids: Vec<u32>,
    row_hashes_left: Vec<u64>,
    row_hashes_right: Vec<u64>,
}

impl InternedPair {
    /// Interns each `(ca, cb)` column pair in `common_cols` across `left` and `right`.
    ///
    /// - Empty normalized cells map to `SymbolId::EMPTY` (`SymbolId(0)`).
    /// - `col_cardinality(common_idx)` equals `(distinct non-empty symbols in left[ha_hdr..ha])
    ///   + (distinct non-empty symbols in right[hb_hdr..hb])`.
    /// - Precomputes `u64` `FxHasher` row hashes over all `common_cols` for every row.
    pub fn new(
        left: &dyn TableView,
        right: &dyn TableView,
        common_cols: &[(usize, usize)],
        ha_hdr: usize,
        hb_hdr: usize,
        options: &CompareOptions,
    ) -> Self {
        Self::build_inner(left, right, common_cols, ha_hdr, hb_hdr, options, true)
    }

    /// Interns `common_cols` for Stage 2 subset indexing without eagerly computing full-row hashes.
    pub fn new_without_row_hashes(
        left: &dyn TableView,
        right: &dyn TableView,
        common_cols: &[(usize, usize)],
        ha_hdr: usize,
        hb_hdr: usize,
        options: &CompareOptions,
    ) -> Self {
        Self::build_inner(left, right, common_cols, ha_hdr, hb_hdr, options, false)
    }

    fn build_inner(
        left: &dyn TableView,
        right: &dyn TableView,
        common_cols: &[(usize, usize)],
        ha_hdr: usize,
        hb_hdr: usize,
        options: &CompareOptions,
        compute_hashes: bool,
    ) -> Self {
        let ha = left.height();
        let hb = right.height();
        let num_common = common_cols.len();

        let mut syms_left = vec![SymbolId::EMPTY; ha.saturating_mul(num_common)];
        let mut syms_right = vec![SymbolId::EMPTY; hb.saturating_mul(num_common)];
        let mut cardinalities = vec![0usize; num_common];
        let mut max_sym_ids = vec![0u32; num_common];

        if num_common > 0 && (ha > 0 || hb > 0) {
            let left_dense = left.as_dense_cow();
            let right_dense = right.as_dense_cow();

            // Bitmask per symbol ID: bit 0 = seen in left data rows, bit 1 = seen in right data rows.
            let mut seen: Vec<u8> = Vec::new();
            let left_start = ha_hdr.min(ha);
            let right_start = hb_hdr.min(hb);

            if !options.ignore_case {
                let init_cap = if num_common == 1 { ha.max(hb) } else { 0 };
                let mut pool: FxHashMap<&str, SymbolId> = if init_cap > 0 {
                    FxHashMap::with_capacity_and_hasher(init_cap, Default::default())
                } else {
                    FxHashMap::default()
                };
                let trim_ws = options.ignore_whitespace;

                for (c_idx, &(ca, cb)) in common_cols.iter().enumerate() {
                    if c_idx > 0 {
                        if pool.capacity() > 4096 {
                            pool = FxHashMap::default();
                        } else {
                            pool.clear();
                        }
                    }
                    let mut next_id: u32 = 1;

                    for ra in 0..ha {
                        let raw = match &left_dense {
                            Some(d) => d.cell(ca, ra).unwrap_or(""),
                            None => left.cell(ca, ra).unwrap_or(""),
                        };
                        let norm = if trim_ws { raw.trim() } else { raw };
                        let sym = if norm.is_empty() {
                            SymbolId::EMPTY
                        } else {
                            match pool.entry(norm) {
                                Entry::Occupied(e) => *e.get(),
                                Entry::Vacant(v) => {
                                    let assigned = SymbolId(next_id);
                                    next_id = next_id.saturating_add(1);
                                    v.insert(assigned);
                                    assigned
                                }
                            }
                        };
                        let idx = ra.saturating_mul(num_common).saturating_add(c_idx);
                        if let Some(slot) = syms_left.get_mut(idx) {
                            *slot = sym;
                        }
                    }

                    for rb in 0..hb {
                        let raw = match &right_dense {
                            Some(d) => d.cell(cb, rb).unwrap_or(""),
                            None => right.cell(cb, rb).unwrap_or(""),
                        };
                        let norm = if trim_ws { raw.trim() } else { raw };
                        let sym = if norm.is_empty() {
                            SymbolId::EMPTY
                        } else {
                            match pool.entry(norm) {
                                Entry::Occupied(e) => *e.get(),
                                Entry::Vacant(v) => {
                                    let assigned = SymbolId(next_id);
                                    next_id = next_id.saturating_add(1);
                                    v.insert(assigned);
                                    assigned
                                }
                            }
                        };
                        let idx = rb.saturating_mul(num_common).saturating_add(c_idx);
                        if let Some(slot) = syms_right.get_mut(idx) {
                            *slot = sym;
                        }
                    }

                    if compute_hashes {
                        seen.clear();
                        seen.resize((next_id as usize).saturating_add(1), 0);
                        let mut card = 0usize;
                        for ra in left_start..ha {
                            let idx = ra.saturating_mul(num_common).saturating_add(c_idx);
                            let sym = syms_left.get(idx).copied().unwrap_or(SymbolId::EMPTY);
                            if !sym.is_empty() {
                                if let Some(bits) = seen.get_mut(sym.0 as usize) {
                                    if (*bits & 1) == 0 {
                                        *bits |= 1;
                                        card += 1;
                                    }
                                }
                            }
                        }
                        for rb in right_start..hb {
                            let idx = rb.saturating_mul(num_common).saturating_add(c_idx);
                            let sym = syms_right.get(idx).copied().unwrap_or(SymbolId::EMPTY);
                            if !sym.is_empty() {
                                if let Some(bits) = seen.get_mut(sym.0 as usize) {
                                    if (*bits & 2) == 0 {
                                        *bits |= 2;
                                        card += 1;
                                    }
                                }
                            }
                        }
                        if let Some(card_slot) = cardinalities.get_mut(c_idx) {
                            *card_slot = card;
                        }
                    }
                    if let Some(max_slot) = max_sym_ids.get_mut(c_idx) {
                        *max_slot = next_id.saturating_sub(1);
                    }
                }
            } else {
                let mut pool: FxHashMap<Cow<'_, str>, SymbolId> = FxHashMap::default();
                for (c_idx, &(ca, cb)) in common_cols.iter().enumerate() {
                    if pool.capacity() > 4096 {
                        pool = FxHashMap::default();
                    } else {
                        pool.clear();
                    }
                    let mut next_id: u32 = 1;

                    for ra in 0..ha {
                        let raw = match &left_dense {
                            Some(d) => d.cell(ca, ra).unwrap_or(""),
                            None => left.cell(ca, ra).unwrap_or(""),
                        };
                        let norm = normalize_cell(raw, options.ignore_whitespace, true);
                        let sym = if norm.is_empty() {
                            SymbolId::EMPTY
                        } else if let Some(&existing) = pool.get(&norm) {
                            existing
                        } else {
                            let assigned = SymbolId(next_id);
                            next_id = next_id.saturating_add(1);
                            pool.insert(norm, assigned);
                            assigned
                        };
                        let idx = ra.saturating_mul(num_common).saturating_add(c_idx);
                        if let Some(slot) = syms_left.get_mut(idx) {
                            *slot = sym;
                        }
                    }

                    for rb in 0..hb {
                        let raw = match &right_dense {
                            Some(d) => d.cell(cb, rb).unwrap_or(""),
                            None => right.cell(cb, rb).unwrap_or(""),
                        };
                        let norm = normalize_cell(raw, options.ignore_whitespace, true);
                        let sym = if norm.is_empty() {
                            SymbolId::EMPTY
                        } else if let Some(&existing) = pool.get(&norm) {
                            existing
                        } else {
                            let assigned = SymbolId(next_id);
                            next_id = next_id.saturating_add(1);
                            pool.insert(norm, assigned);
                            assigned
                        };
                        let idx = rb.saturating_mul(num_common).saturating_add(c_idx);
                        if let Some(slot) = syms_right.get_mut(idx) {
                            *slot = sym;
                        }
                    }

                    seen.clear();
                    seen.resize((next_id as usize).saturating_add(1), 0);
                    let mut card = 0usize;
                    for ra in left_start..ha {
                        let idx = ra.saturating_mul(num_common).saturating_add(c_idx);
                        let sym = syms_left.get(idx).copied().unwrap_or(SymbolId::EMPTY);
                        if !sym.is_empty() {
                            if let Some(bits) = seen.get_mut(sym.0 as usize) {
                                if (*bits & 1) == 0 {
                                    *bits |= 1;
                                    card += 1;
                                }
                            }
                        }
                    }
                    for rb in right_start..hb {
                        let idx = rb.saturating_mul(num_common).saturating_add(c_idx);
                        let sym = syms_right.get(idx).copied().unwrap_or(SymbolId::EMPTY);
                        if !sym.is_empty() {
                            if let Some(bits) = seen.get_mut(sym.0 as usize) {
                                if (*bits & 2) == 0 {
                                    *bits |= 2;
                                    card += 1;
                                }
                            }
                        }
                    }
                    if let Some(card_slot) = cardinalities.get_mut(c_idx) {
                        *card_slot = card;
                    }
                    if let Some(max_slot) = max_sym_ids.get_mut(c_idx) {
                        *max_slot = next_id.saturating_sub(1);
                    }
                }
            }
        }

        let mut row_hashes_left = Vec::new();
        let mut row_hashes_right = Vec::new();
        if compute_hashes {
            row_hashes_left.reserve(ha);
            for ra in 0..ha {
                let mut hasher = FxHasher::default();
                if num_common > 0 {
                    let start = ra.saturating_mul(num_common);
                    let end = start.saturating_add(num_common);
                    if let Some(slice) = syms_left.get(start..end) {
                        slice.hash(&mut hasher);
                    }
                }
                row_hashes_left.push(hasher.finish());
            }

            row_hashes_right.reserve(hb);
            for rb in 0..hb {
                let mut hasher = FxHasher::default();
                if num_common > 0 {
                    let start = rb.saturating_mul(num_common);
                    let end = start.saturating_add(num_common);
                    if let Some(slice) = syms_right.get(start..end) {
                        slice.hash(&mut hasher);
                    }
                }
                row_hashes_right.push(hasher.finish());
            }
        }

        Self {
            common_cols: common_cols.to_vec(),
            num_common,
            left_height: ha,
            right_height: hb,
            syms_left,
            syms_right,
            cardinalities,
            max_sym_ids,
            row_hashes_left,
            row_hashes_right,
        }
    }

    /// Maximum non-empty `SymbolId` assigned in column `common_idx` (`0` if all empty).
    #[inline]
    pub fn max_symbol_id(&self, common_idx: usize) -> u32 {
        self.max_sym_ids.get(common_idx).copied().unwrap_or(0)
    }

    /// Number of paired common columns interned.
    #[inline]
    pub const fn common_col_count(&self) -> usize {
        self.num_common
    }

    /// Returns the paired `(left_col, right_col)` indices.
    #[inline]
    pub fn common_cols(&self) -> &[(usize, usize)] {
        &self.common_cols
    }

    /// Height (row count) of the interned left table.
    #[inline]
    pub const fn left_height(&self) -> usize {
        self.left_height
    }

    /// Height (row count) of the interned right table.
    #[inline]
    pub const fn right_height(&self) -> usize {
        self.right_height
    }

    /// Combined data-region cardinality (`distinct_left + distinct_right`) for `common_idx`.
    #[inline]
    pub fn col_cardinality(&self, common_idx: usize) -> usize {
        self.cardinalities.get(common_idx).copied().unwrap_or(0)
    }

    /// Returns the `SymbolId` in `left` for `(common_idx, row)`, or `SymbolId::EMPTY` if out of bounds.
    #[inline]
    pub fn sym_left(&self, common_idx: usize, row: usize) -> SymbolId {
        if common_idx >= self.num_common || row >= self.left_height {
            return SymbolId::EMPTY;
        }
        let Some(idx) = row
            .checked_mul(self.num_common)
            .and_then(|base| base.checked_add(common_idx))
        else {
            return SymbolId::EMPTY;
        };
        self.syms_left.get(idx).copied().unwrap_or(SymbolId::EMPTY)
    }

    /// Returns the `SymbolId` in `right` for `(common_idx, row)`, or `SymbolId::EMPTY` if out of bounds.
    #[inline]
    pub fn sym_right(&self, common_idx: usize, row: usize) -> SymbolId {
        if common_idx >= self.num_common || row >= self.right_height {
            return SymbolId::EMPTY;
        }
        let Some(idx) = row
            .checked_mul(self.num_common)
            .and_then(|base| base.checked_add(common_idx))
        else {
            return SymbolId::EMPTY;
        };
        self.syms_right.get(idx).copied().unwrap_or(SymbolId::EMPTY)
    }

    /// Precomputed `u64` hash across all `common_cols` for `row` in `left`.
    #[inline]
    pub fn row_hash_left(&self, row: usize) -> u64 {
        self.row_hashes_left.get(row).copied().unwrap_or(0)
    }

    /// Precomputed `u64` hash across all `common_cols` for `row` in `right`.
    #[inline]
    pub fn row_hash_right(&self, row: usize) -> u64 {
        self.row_hashes_right.get(row).copied().unwrap_or(0)
    }

    /// Checks whether `row_a` in `left` and `row_b` in `right` are equal across all `common_cols`.
    ///
    /// Uses an O(1) `u64` row-hash precheck and contiguous `SymbolId` slice equality when
    /// `options.ignore_epsilon` is `None`, and falls back to `cells_equal` on mismatched symbols
    /// when numeric tolerance is active.
    pub fn rows_equal_on_common(
        &self,
        row_a: usize,
        row_b: usize,
        left: &dyn TableView,
        right: &dyn TableView,
        options: &CompareOptions,
    ) -> bool {
        if row_a >= self.left_height || row_b >= self.right_height {
            return false;
        }
        if self.num_common == 0 {
            return true;
        }

        let start_a = row_a.saturating_mul(self.num_common);
        let end_a = start_a.saturating_add(self.num_common);
        let start_b = row_b.saturating_mul(self.num_common);
        let end_b = start_b.saturating_add(self.num_common);

        if options.ignore_epsilon.is_none() {
            if self.row_hash_left(row_a) != self.row_hash_right(row_b) {
                return false;
            }
            return match (
                self.syms_left.get(start_a..end_a),
                self.syms_right.get(start_b..end_b),
            ) {
                (Some(sa), Some(sb)) => sa == sb,
                _ => false,
            };
        }

        if self.row_hash_left(row_a) == self.row_hash_right(row_b)
            && matches!(
                (
                    self.syms_left.get(start_a..end_a),
                    self.syms_right.get(start_b..end_b)
                ),
                (Some(sa), Some(sb)) if sa == sb
            )
        {
            return true;
        }

        for (c_idx, &(ca, cb)) in self.common_cols.iter().enumerate() {
            if self.sym_left(c_idx, row_a) == self.sym_right(c_idx, row_b) {
                continue;
            }
            let va = left.cell(ca, row_a).unwrap_or("");
            let vb = right.cell(cb, row_b).unwrap_or("");
            if !cells_equal(va, vb, options) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(val: &str) -> String {
        val.to_string()
    }

    fn read_via_generic_view<T: TableView>(
        view: T,
        col: usize,
        row: usize,
    ) -> (usize, Option<String>) {
        (view.width(), view.cell(col, row).map(str::to_owned))
    }

    #[test]
    fn empty_and_jagged_dense_table_safety() {
        let empty = DenseTable::empty();
        assert_eq!(empty.width(), 0);
        assert_eq!(empty.height(), 0);
        assert!(empty.is_effectively_empty());
        assert_eq!(empty.cell(0, 0), None);
        assert_eq!(empty.cell(usize::MAX, usize::MAX), None);
        assert!(!empty.row_equals_exact(0, &empty, 0));

        let zero_cols = DenseTable::new(vec![vec![], vec![]]);
        assert_eq!(zero_cols.width(), 0);
        assert_eq!(zero_cols.height(), 2);
        assert!(zero_cols.is_effectively_empty());
        assert_eq!(zero_cols.cell(0, 0), None);
        assert!(zero_cols.row_equals_exact(0, &zero_cols, 1));
        assert!(!zero_cols.row_equals_exact(2, &zero_cols, 0));

        let mut jagged = DenseTable::new(vec![
            vec![s("id"), s("name")],
            vec![s("1"), s("Alice"), s("extra_col"), s("fourth")],
            vec![s("2")],
        ]);
        assert_eq!(jagged.width(), 4);
        assert_eq!(jagged.height(), 3);
        assert!(!jagged.is_effectively_empty());
        assert_eq!(jagged.cell(2, 0), Some(""));
        assert_eq!(jagged.cell(2, 1), Some("extra_col"));
        assert_eq!(jagged.cell(3, 2), Some(""));
        assert_eq!(jagged.cell(4, 0), None);
        assert_eq!(jagged.cell(0, 3), None);
        assert!(jagged.row_equals_exact(1, &jagged, 1));
        assert!(!jagged.row_equals_exact(0, &jagged, 1));

        assert!(jagged.set_cell(1, 2, "Bob"));
        assert_eq!(jagged.cell(1, 2), Some("Bob"));
        assert!(!jagged.set_cell(4, 0, "oob"));
        assert!(!jagged.set_cell(0, 3, "oob"));

        let view_ref: &dyn TableView = &jagged;
        assert_eq!(
            read_via_generic_view(view_ref, 1, 2),
            (4, Some("Bob".to_string()))
        );
    }

    #[test]
    fn trim_trailing_blank_handles_all_blank_and_partial_tables() {
        let mut all_blank = DenseTable::new(vec![vec![s(""), s("   ")], vec![s("\t"), s("\n")]]);
        assert!(all_blank.is_effectively_empty());
        all_blank.trim_trailing_blank();
        assert_eq!(all_blank.width(), 0);
        assert_eq!(all_blank.height(), 0);

        let mut padded = DenseTable::new(vec![
            vec![s("a"), s("b"), s(""), s("  ")],
            vec![s("1"), s(""), s(""), s("")],
            vec![s(" "), s(""), s(""), s("")],
        ]);
        padded.trim_trailing_blank();
        assert_eq!(padded.width(), 2);
        assert_eq!(padded.height(), 2);
        assert_eq!(padded.cell(0, 0), Some("a"));
        assert_eq!(padded.cell(1, 0), Some("b"));
        assert_eq!(padded.cell(0, 1), Some("1"));
        assert_eq!(padded.cell(1, 1), Some(""));
        assert_eq!(padded.cell(2, 0), None);
    }

    #[test]
    fn normalize_cell_zero_alloc_and_cells_equal_epsilon() {
        assert!(matches!(
            normalize_cell("hello_123", false, true),
            Cow::Borrowed("hello_123")
        ));
        assert!(matches!(
            normalize_cell("  中文配置  ", true, true),
            Cow::Borrowed("中文配置")
        ));
        assert_eq!(normalize_cell("  HeLLo ", true, true), "hello");

        let mut opts = CompareOptions::default();
        assert!(!cells_equal("1.0000001", "1.0000002", &opts));

        opts.ignore_epsilon = Some(1e-6);
        assert!(cells_equal("1.0000001", "1.0000002", &opts));
        assert!(!cells_equal("1.001", "1.003", &opts));
        assert!(cells_equal("NaN", "NaN", &opts));
        assert!(!cells_equal("NaN", "nan", &opts));
        assert!(!cells_equal("inf", "infinity", &opts));
    }

    #[test]
    fn interned_pair_cardinality_and_row_equality() {
        let left = DenseTable::new(vec![
            vec![s("id"), s("dept"), s("val")],
            vec![s("101"), s("eng"), s("1.0000001")],
            vec![s("102"), s("eng"), s("2.0")],
            vec![s("103"), s("art"), s("")],
        ]);
        let right = DenseTable::new(vec![
            vec![s("id"), s("dept"), s("val")],
            vec![s("101"), s("ENG"), s("1.0000004")],
            vec![s("104"), s("qa"), s("2.0")],
        ]);

        let mut opts = CompareOptions {
            ignore_whitespace: true,
            ignore_case: true,
            ignore_epsilon: None,
            ..CompareOptions::default()
        };
        let common = vec![(0, 0), (1, 1), (2, 2)];
        let interned = InternedPair::new(&left, &right, &common, 1, 1, &opts);

        assert_eq!(interned.common_col_count(), 3);
        // id: left has {101, 102, 103} (3) + right has {101, 104} (2) = 5
        assert_eq!(interned.col_cardinality(0), 5);
        // dept: left has {eng, art} (2) + right has {eng, qa} (2) = 4
        assert_eq!(interned.col_cardinality(1), 4);
        assert_eq!(interned.sym_left(2, 3), SymbolId::EMPTY);
        assert_eq!(interned.sym_left(99, 99), SymbolId::EMPTY);

        assert!(!interned.rows_equal_on_common(1, 1, &left, &right, &opts));
        opts.ignore_epsilon = Some(1e-6);
        assert!(interned.rows_equal_on_common(1, 1, &left, &right, &opts));

        let single_interned = InternedTable::new(&left, 1, &opts);
        assert_eq!(single_interned.width(), 3);
        assert_eq!(single_interned.height(), 4);
        assert_eq!(single_interned.col_cardinality(0), 3);
        assert_eq!(single_interned.sym(2, 3), SymbolId::EMPTY);
    }
}
