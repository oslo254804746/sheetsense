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

    fn try_from_sparse(
        width: usize,
        height: usize,
        sorted_unique_entries: &[(u32, u32, String)],
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<Self, TableAllocationError> {
        let total = width
            .checked_mul(height)
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        if total == 0 {
            return Ok(Self::default());
        }
        if total > max_cells {
            return Err(TableAllocationError::CellLimitExceeded {
                cells: total,
                max_cells,
            });
        }

        // Fast pass: verify whether in-bounds entries are strictly sorted in row-major order
        // with unique `(r, c)` coordinates while computing `byte_cap`.
        let mut is_strictly_sorted = true;
        let mut prev_idx: Option<usize> = None;
        let mut byte_cap = 0usize;
        for &(r_u32, c_u32, ref val) in sorted_unique_entries {
            let r = r_u32 as usize;
            let c = c_u32 as usize;
            if r >= height || c >= width {
                continue;
            }
            let flat_idx = r * width + c;
            if prev_idx.is_some_and(|prev| flat_idx <= prev) {
                is_strictly_sorted = false;
                break;
            }
            prev_idx = Some(flat_idx);
            byte_cap = byte_cap
                .checked_add(val.len())
                .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        }

        if is_strictly_sorted {
            let (_, mut buf, mut offsets, mut lens) =
                Self::validate_and_reserve(width, height, byte_cap, max_cells, max_bytes)?;
            let mut has_oversized = false;
            offsets.push(0);
            let mut cursor = 0usize;

            for &(r_u32, c_u32, ref val) in sorted_unique_entries {
                let r = r_u32 as usize;
                let c = c_u32 as usize;
                if r >= height || c >= width {
                    continue;
                }
                let target_idx = r * width + c;
                let gap = target_idx - cursor;
                if gap > 0 {
                    let cur_off = buf.len();
                    offsets.resize(offsets.len() + gap, cur_off);
                    lens.resize(lens.len() + gap, 0);
                }
                buf.push_str(val);
                offsets.push(buf.len());
                match u32::try_from(val.len()) {
                    Ok(len_u32) => lens.push(len_u32),
                    Err(_) => {
                        has_oversized = true;
                        lens.push(u32::MAX);
                    }
                }
                cursor = target_idx + 1;
            }

            let rem = total - cursor;
            if rem > 0 {
                let cur_off = buf.len();
                offsets.resize(offsets.len() + rem, cur_off);
                lens.resize(lens.len() + rem, 0);
            }

            return Ok(Self {
                buf,
                offsets,
                lens,
                has_oversized,
            });
        }

        // Defensive fallback if caller passed unsorted or duplicate `(r, c)` coordinates:
        // stable-sort by `(r, c)` and keep the last entry per coordinate (last-write-wins).
        let mut ordered: Vec<(usize, usize)> = Vec::new();
        ordered
            .try_reserve(sorted_unique_entries.len().min(total))
            .map_err(|_| TableAllocationError::OutOfMemory)?;
        for (orig_idx, &(r_u32, c_u32, _)) in sorted_unique_entries.iter().enumerate() {
            let r = r_u32 as usize;
            let c = c_u32 as usize;
            if r < height && c < width {
                ordered.push((r * width + c, orig_idx));
            }
        }
        ordered.sort_by_key(|&(flat_idx, orig_idx)| (flat_idx, orig_idx));

        let mut deduped: Vec<(usize, usize)> = Vec::new();
        for (flat_idx, orig_idx) in ordered {
            if let Some(last) = deduped.last_mut() {
                if last.0 == flat_idx {
                    last.1 = orig_idx;
                    continue;
                }
            }
            deduped.push((flat_idx, orig_idx));
        }

        let mut fallback_byte_cap = 0usize;
        for &(_, orig_idx) in &deduped {
            if let Some((_, _, val)) = sorted_unique_entries.get(orig_idx) {
                fallback_byte_cap = fallback_byte_cap
                    .checked_add(val.len())
                    .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
            }
        }

        let (_, mut buf, mut offsets, mut lens) =
            Self::validate_and_reserve(width, height, fallback_byte_cap, max_cells, max_bytes)?;
        let mut has_oversized = false;
        offsets.push(0);
        let mut cursor = 0usize;

        for (target_idx, orig_idx) in deduped {
            let val = sorted_unique_entries
                .get(orig_idx)
                .map_or("", |(_, _, s)| s.as_str());
            let gap = target_idx - cursor;
            if gap > 0 {
                let cur_off = buf.len();
                offsets.resize(offsets.len() + gap, cur_off);
                lens.resize(lens.len() + gap, 0);
            }
            buf.push_str(val);
            offsets.push(buf.len());
            match u32::try_from(val.len()) {
                Ok(len_u32) => lens.push(len_u32),
                Err(_) => {
                    has_oversized = true;
                    lens.push(u32::MAX);
                }
            }
            cursor = target_idx + 1;
        }

        let rem = total - cursor;
        if rem > 0 {
            let cur_off = buf.len();
            offsets.resize(offsets.len() + rem, cur_off);
            lens.resize(lens.len() + rem, 0);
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
        if self.width > 0 && self.height > 0 {
            for r in 0..self.height {
                for c in 0..self.width {
                    cells.push(self.cell(c, r).unwrap_or(""));
                }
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
struct StreamedCells {
    buf: String,
    offsets: Vec<usize>,
    lens: Vec<u32>,
    has_oversized: bool,
}

#[cfg(feature = "serde")]
impl StreamedCells {
    fn finalize(
        mut self,
        width: usize,
        height: usize,
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<DenseTable, TableAllocationError> {
        if width == 0 || height == 0 {
            let non_zero_dim = width.max(height);
            if non_zero_dim > max_cells {
                return Err(TableAllocationError::CellLimitExceeded {
                    cells: non_zero_dim,
                    max_cells,
                });
            }
            return Ok(DenseTable::empty());
        }

        let total = width
            .checked_mul(height)
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        if total > max_cells {
            return Err(TableAllocationError::CellLimitExceeded {
                cells: total,
                max_cells,
            });
        }

        let parsed_cells = self.lens.len();
        if parsed_cells > total {
            let trunc_byte_len = self.offsets.get(total).copied().unwrap_or(self.buf.len());
            self.buf.truncate(trunc_byte_len);
            self.offsets.truncate(total + 1);
            self.lens.truncate(total);
            if self.has_oversized {
                self.has_oversized = self.lens.iter().enumerate().any(|(i, &l)| {
                    if l != u32::MAX {
                        return false;
                    }
                    let start = self.offsets.get(i).copied().unwrap_or(0);
                    let end = self.offsets.get(i + 1).copied().unwrap_or(start);
                    end.saturating_sub(start) > (u32::MAX as usize)
                });
            }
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
        let est_bytes = self
            .buf
            .len()
            .checked_add(offsets_bytes)
            .and_then(|acc| acc.checked_add(lens_bytes))
            .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
        if est_bytes > max_bytes {
            return Err(TableAllocationError::ByteLimitExceeded {
                bytes: est_bytes,
                max_bytes,
            });
        }

        if parsed_cells < total {
            let pad = total - parsed_cells;
            self.offsets
                .try_reserve_exact(pad)
                .map_err(|_| TableAllocationError::OutOfMemory)?;
            self.lens
                .try_reserve_exact(pad)
                .map_err(|_| TableAllocationError::OutOfMemory)?;
            let cur_off = self.buf.len();
            self.offsets.resize(offsets_len, cur_off);
            self.lens.resize(total, 0);
        }

        Ok(DenseTable {
            arena: Arc::new(DenseArena {
                buf: self.buf,
                offsets: self.offsets,
                lens: self.lens,
                has_oversized: self.has_oversized,
            }),
            width,
            height,
        })
    }
}

#[cfg(feature = "serde")]
struct CellAppendSeed<'a> {
    cells: &'a mut StreamedCells,
    max_cells: usize,
    max_bytes: usize,
}

#[cfg(feature = "serde")]
impl<'de> serde::de::DeserializeSeed<'de> for CellAppendSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct StrVisitor<'a> {
            cells: &'a mut StreamedCells,
            max_cells: usize,
            max_bytes: usize,
        }

        impl StrVisitor<'_> {
            fn push_cell<E: serde::de::Error>(&mut self, s: &str) -> Result<(), E> {
                let next_count = self.cells.lens.len().saturating_add(1);
                if next_count > self.max_cells {
                    return Err(E::custom(TableAllocationError::CellLimitExceeded {
                        cells: next_count,
                        max_cells: self.max_cells,
                    }));
                }
                let next_buf_len = self.cells.buf.len().checked_add(s.len()).ok_or_else(|| {
                    E::custom(TableAllocationError::ByteLimitExceeded {
                        bytes: usize::MAX,
                        max_bytes: self.max_bytes,
                    })
                })?;
                let offsets_bytes = next_count
                    .checked_add(1)
                    .and_then(|n| n.checked_mul(std::mem::size_of::<usize>()))
                    .ok_or_else(|| {
                        E::custom(TableAllocationError::ByteLimitExceeded {
                            bytes: usize::MAX,
                            max_bytes: self.max_bytes,
                        })
                    })?;
                let lens_bytes = next_count
                    .checked_mul(std::mem::size_of::<u32>())
                    .ok_or_else(|| {
                        E::custom(TableAllocationError::ByteLimitExceeded {
                            bytes: usize::MAX,
                            max_bytes: self.max_bytes,
                        })
                    })?;
                let est_bytes = next_buf_len
                    .checked_add(offsets_bytes)
                    .and_then(|acc| acc.checked_add(lens_bytes))
                    .ok_or_else(|| {
                        E::custom(TableAllocationError::ByteLimitExceeded {
                            bytes: usize::MAX,
                            max_bytes: self.max_bytes,
                        })
                    })?;
                if est_bytes > self.max_bytes {
                    return Err(E::custom(TableAllocationError::ByteLimitExceeded {
                        bytes: est_bytes,
                        max_bytes: self.max_bytes,
                    }));
                }

                self.cells
                    .buf
                    .try_reserve(s.len())
                    .map_err(|_| E::custom(TableAllocationError::OutOfMemory))?;
                self.cells
                    .offsets
                    .try_reserve(1)
                    .map_err(|_| E::custom(TableAllocationError::OutOfMemory))?;
                self.cells
                    .lens
                    .try_reserve(1)
                    .map_err(|_| E::custom(TableAllocationError::OutOfMemory))?;

                self.cells.buf.push_str(s);
                self.cells.offsets.push(self.cells.buf.len());
                match u32::try_from(s.len()) {
                    Ok(len_u32) => self.cells.lens.push(len_u32),
                    Err(_) => {
                        self.cells.has_oversized = true;
                        self.cells.lens.push(u32::MAX);
                    }
                }
                Ok(())
            }
        }

        impl serde::de::Visitor<'_> for StrVisitor<'_> {
            type Value = ();

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string cell")
            }

            fn visit_str<E: serde::de::Error>(mut self, v: &str) -> Result<(), E> {
                self.push_cell(v)
            }

            fn visit_string<E: serde::de::Error>(mut self, v: String) -> Result<(), E> {
                self.push_cell(&v)
            }
        }

        deserializer.deserialize_str(StrVisitor {
            cells: self.cells,
            max_cells: self.max_cells,
            max_bytes: self.max_bytes,
        })
    }
}

#[cfg(feature = "serde")]
struct BoundedCellsSeed {
    max_cells: usize,
    max_bytes: usize,
}

#[cfg(feature = "serde")]
impl<'de> serde::de::DeserializeSeed<'de> for BoundedCellsSeed {
    type Value = StreamedCells;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<StreamedCells, D::Error> {
        struct CellsSeqVisitor {
            max_cells: usize,
            max_bytes: usize,
        }

        impl<'de> serde::de::Visitor<'de> for CellsSeqVisitor {
            type Value = StreamedCells;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence of string cells")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<StreamedCells, A::Error> {
                // Never trust an untrusted size_hint directly; cap initial reservation.
                let init_cap = seq.size_hint().unwrap_or(0).min(1024);
                let mut offsets = Vec::with_capacity(init_cap.saturating_add(1));
                offsets.push(0);
                let mut cells = StreamedCells {
                    buf: String::new(),
                    offsets,
                    lens: Vec::with_capacity(init_cap),
                    has_oversized: false,
                };
                while seq
                    .next_element_seed(CellAppendSeed {
                        cells: &mut cells,
                        max_cells: self.max_cells,
                        max_bytes: self.max_bytes,
                    })?
                    .is_some()
                {}
                Ok(cells)
            }
        }

        deserializer.deserialize_seq(CellsSeqVisitor {
            max_cells: self.max_cells,
            max_bytes: self.max_bytes,
        })
    }
}

#[cfg(feature = "serde")]
fn prevalidate_deserialized_dims(
    width: usize,
    height: usize,
    max_cells: usize,
    max_bytes: usize,
) -> Result<(), TableAllocationError> {
    if width == 0 || height == 0 {
        let non_zero_dim = width.max(height);
        if non_zero_dim > max_cells {
            return Err(TableAllocationError::CellLimitExceeded {
                cells: non_zero_dim,
                max_cells,
            });
        }
        return Ok(());
    }
    let total = width
        .checked_mul(height)
        .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
    if total > max_cells {
        return Err(TableAllocationError::CellLimitExceeded {
            cells: total,
            max_cells,
        });
    }
    let offsets_bytes = total
        .checked_add(1)
        .and_then(|n| n.checked_mul(std::mem::size_of::<usize>()))
        .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
    let lens_bytes = total
        .checked_mul(std::mem::size_of::<u32>())
        .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
    let meta_bytes = offsets_bytes
        .checked_add(lens_bytes)
        .ok_or(TableAllocationError::DimensionsOverflow { width, height })?;
    if meta_bytes > max_bytes {
        return Err(TableAllocationError::ByteLimitExceeded {
            bytes: meta_bytes,
            max_bytes,
        });
    }
    Ok(())
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for DenseTable {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        enum Field {
            Cells,
            Width,
            Height,
            Ignore,
        }

        impl<'de> serde::Deserialize<'de> for Field {
            fn deserialize<D2: serde::Deserializer<'de>>(
                deserializer: D2,
            ) -> Result<Self, D2::Error> {
                struct FieldVisitor;

                impl serde::de::Visitor<'_> for FieldVisitor {
                    type Value = Field;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("`cells`, `width`, or `height`")
                    }

                    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Field, E> {
                        Ok(match value {
                            "cells" => Field::Cells,
                            "width" => Field::Width,
                            "height" => Field::Height,
                            _ => Field::Ignore,
                        })
                    }
                }

                deserializer.deserialize_identifier(FieldVisitor)
            }
        }

        struct DenseTableVisitor;

        impl<'de> serde::de::Visitor<'de> for DenseTableVisitor {
            type Value = DenseTable;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("struct DenseTable")
            }

            fn visit_seq<V: serde::de::SeqAccess<'de>>(
                self,
                mut seq: V,
            ) -> Result<DenseTable, V::Error> {
                let cells = seq
                    .next_element_seed(BoundedCellsSeed {
                        max_cells: DEFAULT_MAX_TABLE_CELLS,
                        max_bytes: DEFAULT_MAX_TABLE_BYTES,
                    })?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let width: usize = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                let height: usize = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(2, &self))?;
                cells
                    .finalize(
                        width,
                        height,
                        DEFAULT_MAX_TABLE_CELLS,
                        DEFAULT_MAX_TABLE_BYTES,
                    )
                    .map_err(serde::de::Error::custom)
            }

            fn visit_map<V: serde::de::MapAccess<'de>>(
                self,
                mut map: V,
            ) -> Result<DenseTable, V::Error> {
                let mut cells: Option<StreamedCells> = None;
                let mut width: Option<usize> = None;
                let mut height: Option<usize> = None;

                while let Some(key) = map.next_key::<Field>()? {
                    match key {
                        Field::Cells => {
                            if cells.is_some() {
                                return Err(serde::de::Error::duplicate_field("cells"));
                            }
                            if let (Some(w), Some(h)) = (width, height) {
                                prevalidate_deserialized_dims(
                                    w,
                                    h,
                                    DEFAULT_MAX_TABLE_CELLS,
                                    DEFAULT_MAX_TABLE_BYTES,
                                )
                                .map_err(serde::de::Error::custom)?;
                            }
                            cells = Some(map.next_value_seed(BoundedCellsSeed {
                                max_cells: DEFAULT_MAX_TABLE_CELLS,
                                max_bytes: DEFAULT_MAX_TABLE_BYTES,
                            })?);
                        }
                        Field::Width => {
                            if width.is_some() {
                                return Err(serde::de::Error::duplicate_field("width"));
                            }
                            width = Some(map.next_value()?);
                        }
                        Field::Height => {
                            if height.is_some() {
                                return Err(serde::de::Error::duplicate_field("height"));
                            }
                            height = Some(map.next_value()?);
                        }
                        Field::Ignore => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let cells = cells.ok_or_else(|| serde::de::Error::missing_field("cells"))?;
                let width = width.ok_or_else(|| serde::de::Error::missing_field("width"))?;
                let height = height.ok_or_else(|| serde::de::Error::missing_field("height"))?;
                cells
                    .finalize(
                        width,
                        height,
                        DEFAULT_MAX_TABLE_CELLS,
                        DEFAULT_MAX_TABLE_BYTES,
                    )
                    .map_err(serde::de::Error::custom)
            }
        }

        const FIELDS: &[&str] = &["cells", "width", "height"];
        deserializer.deserialize_struct("DenseTable", FIELDS, DenseTableVisitor)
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
            if height > max_cells {
                return Err(TableAllocationError::CellLimitExceeded {
                    cells: height,
                    max_cells,
                });
            }
            return Ok(Self::empty());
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
            let non_zero_dim = width.max(height);
            if non_zero_dim > max_cells {
                return Err(TableAllocationError::CellLimitExceeded {
                    cells: non_zero_dim,
                    max_cells,
                });
            }
            return Ok(Self::empty());
        }
        let arena = DenseArena::try_from_flat_slice(&cells, width, height, max_cells, max_bytes)?;
        Ok(Self {
            arena: Arc::new(arena),
            width,
            height,
        })
    }

    /// Fallibly constructs a `DenseTable` directly from sparse `(row, col, value)` entries sorted
    /// in ascending row-major order without allocating an intermediate `Vec<String>`.
    pub fn try_from_sparse_with_limits(
        width: usize,
        height: usize,
        sorted_unique_entries: &[(u32, u32, String)],
        max_cells: usize,
        max_bytes: usize,
    ) -> Result<Self, TableAllocationError> {
        if width == 0 || height == 0 {
            let non_zero_dim = width.max(height);
            if non_zero_dim > max_cells {
                return Err(TableAllocationError::CellLimitExceeded {
                    cells: non_zero_dim,
                    max_cells,
                });
            }
            return Ok(Self::empty());
        }
        let arena = DenseArena::try_from_sparse(
            width,
            height,
            sorted_unique_entries,
            max_cells,
            max_bytes,
        )?;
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

const MAX_PARSED_DECIMAL_ABS_EXP: i128 = 1_000_000_000_000_000_000_000_000_000_000;

#[derive(Debug, Clone, Copy)]
struct NonZeroDecimal<'a> {
    neg: bool,
    int_sig: &'a [u8],
    frac_sig: &'a [u8],
    exp10: i128,
}

impl<'a> NonZeroDecimal<'a> {
    #[inline]
    fn sig_len(self) -> usize {
        self.int_sig.len() + self.frac_sig.len()
    }

    #[inline]
    fn sig_digit(self, idx: usize) -> u8 {
        if idx < self.int_sig.len() {
            self.int_sig[idx] - b'0'
        } else {
            self.frac_sig[idx - self.int_sig.len()] - b'0'
        }
    }

    #[inline]
    fn top(self) -> i128 {
        self.exp10 + (self.sig_len() as i128) - 1
    }

    #[inline]
    fn digit(self, place: i128) -> u8 {
        let top = self.top();
        if place > top || place < self.exp10 {
            return 0;
        }
        let offset = (top - place) as usize;
        self.sig_digit(offset)
    }

    fn eq_exact(self, other: Self) -> bool {
        if self.neg != other.neg || self.exp10 != other.exp10 {
            return false;
        }
        let len = self.sig_len();
        if len != other.sig_len() {
            return false;
        }
        (0..len).all(|i| self.sig_digit(i) == other.sig_digit(i))
    }

    fn cmp_abs(self, other: Self) -> std::cmp::Ordering {
        let ord = self.top().cmp(&other.top());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        let len_a = self.sig_len();
        let len_b = other.sig_len();
        let min_len = len_a.min(len_b);
        for i in 0..min_len {
            let da = self.sig_digit(i);
            let db = other.sig_digit(i);
            if da != db {
                return da.cmp(&db);
            }
        }
        len_a.cmp(&len_b)
    }

    fn cmp_abs_with_eps(self, eps: &OwnedDecimal) -> std::cmp::Ordering {
        let ord = self.top().cmp(&eps.top());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        let len_a = self.sig_len();
        let len_b = eps.sig.len();
        let min_len = len_a.min(len_b);
        for (i, &db) in eps.sig.iter().enumerate().take(min_len) {
            let da = self.sig_digit(i);
            if da != db {
                return da.cmp(&db);
            }
        }
        len_a.cmp(&len_b)
    }
}

#[derive(Debug, Clone, Copy)]
enum ParsedDecimal<'a> {
    Zero,
    NonZero(NonZeroDecimal<'a>),
}

#[derive(Debug, Clone)]
struct OwnedDecimal {
    /// Big-endian significant digits `0..=9`, no leading or trailing zeros (non-empty).
    sig: Vec<u8>,
    exp10: i128,
}

impl OwnedDecimal {
    #[inline]
    fn top(&self) -> i128 {
        self.exp10 + (self.sig.len() as i128) - 1
    }
}

fn parse_decimal_exponent(bytes: &[u8]) -> Option<Option<i128>> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = match bytes[0] {
        b'-' => (true, &bytes[1..]),
        b'+' => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let trimmed = trim_leading_ascii_zeros(digits);
    if trimmed.is_empty() {
        return Some(Some(0));
    }
    let mut acc: i128 = 0;
    for &b in trimmed {
        let d = i128::from(b - b'0');
        let Some(next) = acc.checked_mul(10).and_then(|v| v.checked_add(d)) else {
            return Some(None);
        };
        if next > MAX_PARSED_DECIMAL_ABS_EXP {
            return Some(None);
        }
        acc = next;
    }
    Some(Some(if neg { -acc } else { acc }))
}

#[inline]
fn trim_leading_ascii_zeros(mut s: &[u8]) -> &[u8] {
    while let Some((&b'0', rest)) = s.split_first() {
        s = rest;
    }
    s
}

#[inline]
fn trim_trailing_ascii_zeros(mut s: &[u8]) -> &[u8] {
    while let Some((&b'0', rest)) = s.split_last() {
        s = rest;
    }
    s
}

/// Parses standard decimal or scientific notation (`[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?`)
/// into a canonical zero-allocation representation. Rejects non-finite tokens (`NaN`, `inf`),
/// thousands separators, underscores, hex literals, and non-ASCII digits.
fn parse_decimal(raw: &str) -> Option<ParsedDecimal<'_>> {
    let trimmed = raw.trim().as_bytes();
    if trimmed.is_empty() {
        return None;
    }
    let (neg, unsigned) = match trimmed[0] {
        b'-' => (true, &trimmed[1..]),
        b'+' => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    if unsigned.is_empty() {
        return None;
    }

    let (mantissa, raw_exp_opt) =
        if let Some(e_pos) = unsigned.iter().position(|&b| b == b'e' || b == b'E') {
            let exp_parsed = parse_decimal_exponent(&unsigned[e_pos + 1..])?;
            (&unsigned[..e_pos], exp_parsed)
        } else {
            (unsigned, Some(0))
        };

    let (int_raw, frac_raw) = if let Some(dot_pos) = mantissa.iter().position(|&b| b == b'.') {
        let after = &mantissa[dot_pos + 1..];
        if after.contains(&b'.') {
            return None;
        }
        (&mantissa[..dot_pos], after)
    } else {
        (mantissa, &b""[..])
    };

    if int_raw.is_empty() && frac_raw.is_empty() {
        return None;
    }
    if !int_raw.iter().all(u8::is_ascii_digit) || !frac_raw.iter().all(u8::is_ascii_digit) {
        return None;
    }

    let int_trimmed = trim_leading_ascii_zeros(int_raw);
    let frac_trimmed = trim_trailing_ascii_zeros(frac_raw);
    if int_trimmed.is_empty() && frac_trimmed.is_empty() {
        return Some(ParsedDecimal::Zero);
    }

    let raw_exp = raw_exp_opt?;
    let (int_sig, frac_sig, exp10) = if !int_trimmed.is_empty() && !frac_trimmed.is_empty() {
        let exp10 = raw_exp.checked_sub(frac_trimmed.len() as i128)?;
        (int_trimmed, frac_trimmed, exp10)
    } else if int_trimmed.is_empty() {
        let frac_sig = trim_leading_ascii_zeros(frac_trimmed);
        let exp10 = raw_exp.checked_sub(frac_trimmed.len() as i128)?;
        (&b""[..], frac_sig, exp10)
    } else {
        let int_sig = trim_trailing_ascii_zeros(int_trimmed);
        let tz = int_trimmed.len() - int_sig.len();
        let exp10 = raw_exp.checked_add(tz as i128)?;
        (int_sig, &b""[..], exp10)
    };

    if exp10.abs() > MAX_PARSED_DECIMAL_ABS_EXP {
        return None;
    }

    Some(ParsedDecimal::NonZero(NonZeroDecimal {
        neg,
        int_sig,
        frac_sig,
        exp10,
    }))
}

/// Converts a finite strictly positive IEEE-754 `f64` into its exact decimal representation.
fn f64_to_exact_decimal(eps: f64) -> OwnedDecimal {
    const BASE: u64 = 1_000_000_000;
    let bits = eps.to_bits();
    let biased_exp = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & 0x000f_ffff_ffff_ffff;
    let (mut m, mut e2) = if biased_exp == 0 {
        (frac, -1074_i32)
    } else {
        ((1_u64 << 52) | frac, biased_exp - 1075)
    };
    let tz = m.trailing_zeros();
    m >>= tz;
    e2 += tz as i32;

    let mut limbs: Vec<u32> = Vec::with_capacity(90);
    while m > 0 {
        limbs.push((m % BASE) as u32);
        m /= BASE;
    }

    let mul_limbs = |limbs: &mut Vec<u32>, factor: u64| {
        let mut carry = 0_u64;
        for limb in limbs.iter_mut() {
            let prod = u64::from(*limb) * factor + carry;
            *limb = (prod % BASE) as u32;
            carry = prod / BASE;
        }
        while carry > 0 {
            limbs.push((carry % BASE) as u32);
            carry /= BASE;
        }
    };

    let mut exp10: i128;
    if e2 > 0 {
        let mut rem = e2 as u32;
        while rem > 0 {
            let step = rem.min(30);
            mul_limbs(&mut limbs, 1_u64 << step);
            rem -= step;
        }
        exp10 = 0;
    } else if e2 < 0 {
        let mut rem = (-e2) as u32;
        while rem > 0 {
            let step = rem.min(13);
            mul_limbs(&mut limbs, 5_u64.pow(step));
            rem -= step;
        }
        exp10 = i128::from(e2);
    } else {
        exp10 = 0;
    }

    let mut sig: Vec<u8> = Vec::with_capacity(limbs.len().saturating_mul(9));
    for (idx, &limb) in limbs.iter().rev().enumerate() {
        if idx == 0 {
            let mut buf = [0_u8; 10];
            let mut n = limb;
            let mut len = 0usize;
            while n > 0 {
                buf[len] = (n % 10) as u8;
                n /= 10;
                len += 1;
            }
            for k in (0..len).rev() {
                sig.push(buf[k]);
            }
        } else {
            let mut div = 100_000_000_u32;
            let mut n = limb;
            for _ in 0..9 {
                sig.push((n / div) as u8);
                n %= div;
                div /= 10;
            }
        }
    }

    while sig.last() == Some(&0) {
        sig.pop();
        exp10 += 1;
    }

    OwnedDecimal { sig, exp10 }
}

fn highest_nonzero_place_below(x: NonZeroDecimal<'_>, limit_p: i128) -> Option<i128> {
    if x.exp10 >= limit_p {
        return None;
    }
    let top = x.top();
    if top < limit_p {
        return Some(top);
    }
    let mut p = limit_p - 1;
    while p >= x.exp10 {
        if x.digit(p) != 0 {
            return Some(p);
        }
        p -= 1;
    }
    None
}

/// Compares `tail_a(< limit_p)` against `tail_b(< limit_p)` in `O(sig_len_a + sig_len_b)` time,
/// independent of exponent magnitude.
fn cmp_tail(a: NonZeroDecimal<'_>, b: NonZeroDecimal<'_>, limit_p: i128) -> std::cmp::Ordering {
    match (
        highest_nonzero_place_below(a, limit_p),
        highest_nonzero_place_below(b, limit_p),
    ) {
        (None, None) => std::cmp::Ordering::Equal,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(pa), Some(pb)) => {
            if pa != pb {
                return pa.cmp(&pb);
            }
            let stop = a.exp10.max(b.exp10);
            let mut p = pa;
            while p >= stop {
                let da = a.digit(p);
                let db = b.digit(p);
                if da != db {
                    return da.cmp(&db);
                }
                p -= 1;
            }
            b.exp10.cmp(&a.exp10)
        }
    }
}

/// Returns `true` iff `tail_a(< k) + tail_b(< k) <= 10^k` in `O(sig_len_a + sig_len_b)` time.
fn sum_tails_le_pow10(a: NonZeroDecimal<'_>, b: NonZeroDecimal<'_>, mut k: i128) -> bool {
    loop {
        let p = k - 1;
        let s = a.digit(p) + b.digit(p);
        if s <= 8 {
            return true;
        }
        if s >= 11 {
            return false;
        }
        if s == 10 {
            return a.exp10 >= p && b.exp10 >= p;
        }
        k = p;
    }
}

fn strip_leading_zero_digits(v: &mut Vec<u8>) {
    let first_nz = v.iter().position(|&d| d != 0).unwrap_or(v.len());
    if first_nz > 0 {
        v.drain(..first_nz);
    }
}

fn cmp_be_digits(lhs: &[u8], rhs: &[u8]) -> std::cmp::Ordering {
    lhs.len().cmp(&rhs.len()).then_with(|| lhs.cmp(rhs))
}

fn add_one_be(digits: &[u8]) -> Vec<u8> {
    let mut out = digits.to_vec();
    let mut carry = 1_u8;
    for d in out.iter_mut().rev() {
        let s = *d + carry;
        if s >= 10 {
            *d = s - 10;
            carry = 1;
        } else {
            *d = s;
            carry = 0;
            break;
        }
    }
    if carry > 0 {
        out.insert(0, carry);
    }
    out
}

fn add_windows(a: NonZeroDecimal<'_>, b: NonZeroDecimal<'_>, hi_p: i128, k: i128) -> Vec<u8> {
    if hi_p < k {
        return Vec::new();
    }
    let len = (hi_p - k + 1) as usize;
    let mut out = vec![0_u8; len + 1];
    let mut carry = 0_u8;
    for i in 0..len {
        let p = k + (i as i128);
        let s = a.digit(p) + b.digit(p) + carry;
        out[len - i] = s % 10;
        carry = s / 10;
    }
    out[0] = carry;
    strip_leading_zero_digits(&mut out);
    out
}

fn sub_windows_pos(
    a: NonZeroDecimal<'_>,
    b: NonZeroDecimal<'_>,
    hi_p: i128,
    k: i128,
    leading_one: bool,
) -> Vec<u8> {
    if hi_p < k {
        return if leading_one { vec![1] } else { Vec::new() };
    }
    let len = (hi_p - k + 1) as usize;
    let extra = usize::from(leading_one);
    let mut out = vec![0_u8; len + extra];
    let mut borrow = 0_i8;
    for i in 0..len {
        let p = k + (i as i128);
        let mut diff = (a.digit(p) as i8) - (b.digit(p) as i8) - borrow;
        if diff < 0 {
            diff += 10;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out[len + extra - 1 - i] = diff as u8;
    }
    if leading_one {
        out[0] = (1 - borrow) as u8;
    }
    strip_leading_zero_digits(&mut out);
    out
}

fn abs_diff_le_eps(a: NonZeroDecimal<'_>, b: NonZeroDecimal<'_>, eps: &OwnedDecimal) -> bool {
    if a.neg != b.neg {
        // Opposite signs: `|a - b| = |a| + |b|`.
        let max_top = a.top().max(b.top());
        let eps_top = eps.top();
        if max_top > eps_top {
            return false;
        }
        if max_top < eps_top - 1 {
            return true;
        }
        let k = eps.exp10;
        let s_hi = add_windows(a, b, max_top, k);
        match cmp_be_digits(&s_hi, &eps.sig) {
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => a.exp10 >= k && b.exp10 >= k,
            std::cmp::Ordering::Less => {
                let s_hi_plus_1 = add_one_be(&s_hi);
                match cmp_be_digits(&s_hi_plus_1, &eps.sig) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Equal => sum_tails_le_pow10(a, b, k),
                    std::cmp::Ordering::Greater => false,
                }
            }
        }
    } else {
        // Same sign: `|a - b| = ||a| - |b||`. Order so `|hi| > |lo|`.
        let (hi, lo) = match a.cmp_abs(b) {
            std::cmp::Ordering::Greater => (a, b),
            std::cmp::Ordering::Less => (b, a),
            std::cmp::Ordering::Equal => return true,
        };

        let p_hi = if hi.top() > lo.top() {
            hi.top()
        } else {
            let top = hi.top();
            let mut p = top;
            while hi.digit(p) == lo.digit(p) {
                p -= 1;
            }
            p
        };

        let delta = hi.digit(p_hi) - lo.digit(p_hi);
        let borrow = delta == 1 && cmp_tail(hi, lo, p_hi) == std::cmp::Ordering::Less;
        let eps_top = eps.top();
        let k = eps.exp10;

        if !borrow {
            if p_hi > eps_top {
                return false;
            }
            if p_hi < eps_top {
                return true;
            }
            let d_win = sub_windows_pos(hi, lo, p_hi, k, false);
            match cmp_tail(hi, lo, k) {
                std::cmp::Ordering::Greater => {
                    cmp_be_digits(&d_win, &eps.sig) == std::cmp::Ordering::Less
                }
                std::cmp::Ordering::Equal | std::cmp::Ordering::Less => {
                    cmp_be_digits(&d_win, &eps.sig) != std::cmp::Ordering::Greater
                }
            }
        } else {
            let mut p_nz = p_hi - 1;
            while hi.digit(p_nz) == 0 && lo.digit(p_nz) == 9 {
                p_nz -= 1;
            }
            if p_nz > eps_top {
                return false;
            }
            if p_nz + 1 < eps_top {
                return true;
            }
            let d_win = sub_windows_pos(hi, lo, p_nz, k, true);
            match cmp_tail(hi, lo, k) {
                std::cmp::Ordering::Greater => {
                    cmp_be_digits(&d_win, &eps.sig) == std::cmp::Ordering::Less
                }
                std::cmp::Ordering::Equal | std::cmp::Ordering::Less => {
                    cmp_be_digits(&d_win, &eps.sig) != std::cmp::Ordering::Greater
                }
            }
        }
    }
}

/// Exact arbitrary-precision decimal numeric tolerance comparison supporting both standard
/// decimal and scientific notation strings (`[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?`) without
/// lossy `f64` rounding.
pub fn numbers_within_epsilon(a: &str, b: &str, eps: f64) -> bool {
    if eps.is_nan() || eps < 0.0 {
        return false;
    }

    let (Some(da), Some(db)) = (parse_decimal(a), parse_decimal(b)) else {
        return false;
    };

    if !eps.is_finite() {
        return true;
    }

    match (da, db) {
        (ParsedDecimal::Zero, ParsedDecimal::Zero) => true,
        (ParsedDecimal::NonZero(na), ParsedDecimal::NonZero(nb)) if na.eq_exact(nb) => true,
        _ if eps == 0.0 => false,
        (ParsedDecimal::NonZero(na), ParsedDecimal::Zero)
        | (ParsedDecimal::Zero, ParsedDecimal::NonZero(na)) => {
            let eps_dec = f64_to_exact_decimal(eps);
            na.cmp_abs_with_eps(&eps_dec) != std::cmp::Ordering::Greater
        }
        (ParsedDecimal::NonZero(na), ParsedDecimal::NonZero(nb)) => {
            let eps_dec = f64_to_exact_decimal(eps);
            abs_diff_le_eps(na, nb, &eps_dec)
        }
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
        assert_eq!(zero_cols.height(), 0);
        assert_eq!(zero_cols, DenseTable::empty());
        assert!(zero_cols.is_effectively_empty());
        assert_eq!(zero_cols.cell(0, 0), None);
        assert!(!zero_cols.row_equals_exact(0, &zero_cols, 0));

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
