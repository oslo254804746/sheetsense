use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::table::{InternedPair, SymbolId};

/// Stack-inlined composite key of up to 5 `SymbolId`s (spills cleanly to heap if `> 5` primary keys).
pub type KeyVec = SmallVec<[SymbolId; 5]>;

/// Occurrence counts and first-seen 0-based row indices for a key in `left` (A) and `right` (B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RowSpot {
    /// Number of data rows in `left` matching this key.
    pub count_a: u32,
    /// First 0-based row index in `left` matching this key (valid when `count_a > 0`).
    pub first_a: u32,
    /// Number of data rows in `right` matching this key.
    pub count_b: u32,
    /// First 0-based row index in `right` matching this key (valid when `count_b > 0`).
    pub first_b: u32,
}

impl RowSpot {
    /// Returns `true` when the key appears uniquely (`== 1`) in both `left` and `right`.
    #[inline]
    pub const fn is_unique_match(&self) -> bool {
        self.count_a == 1 && self.count_b == 1
    }
}

/// Reusable column-subset hash index mapping non-empty `KeyVec`s to `RowSpot` locations.
///
/// Reusing a single `IndexPair` via [`IndexPair::populate`] across up to 31 subset masks avoids
/// repeated hash table allocations during Stage 2 row alignment.
#[derive(Debug, Clone, Default)]
pub struct IndexPair {
    map: FxHashMap<KeyVec, RowSpot>,
    dense_single: Vec<RowSpot>,
    single_len: usize,
    is_single_col: bool,
    top_freq: usize,
}

impl IndexPair {
    /// Creates an empty `IndexPair`.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty `IndexPair` with pre-allocated bucket capacity.
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            map: FxHashMap::default(),
            dense_single: Vec::with_capacity(cap.saturating_add(1)),
            single_len: 0,
            is_single_col: false,
            top_freq: 0,
        }
    }

    /// Clears all entries while retaining allocated capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.map.clear();
        self.dense_single.clear();
        self.single_len = 0;
        self.is_single_col = false;
        self.top_freq = 0;
    }

    /// Populates the index for the column subset `subset_common_indices` over data rows
    /// `ha_hdr..ha` (left) and `hb_hdr..hb` (right).
    ///
    /// Keys whose symbols are all `SymbolId::EMPTY` are skipped so blank separator rows
    /// neither match spuriously nor inflate `top_freq`.
    pub fn populate(
        &mut self,
        interned: &InternedPair,
        subset_common_indices: &[usize],
        ha_hdr: usize,
        ha: usize,
        hb_hdr: usize,
        hb: usize,
    ) {
        self.top_freq = 0;
        self.single_len = 0;

        if subset_common_indices.is_empty() {
            self.is_single_col = false;
            self.map.clear();
            return;
        }

        let left_end = ha.min(interned.left_height());
        let right_end = hb.min(interned.right_height());
        let left_start = ha_hdr.min(left_end);
        let right_start = hb_hdr.min(right_end);

        // Fast O(1) dense table path for single-column subsets (`mask = 1, 2, 4, 8, 16`).
        if let &[c0] = subset_common_indices {
            self.is_single_col = true;
            let max_sym = interned.max_symbol_id(c0) as usize;
            self.dense_single.clear();
            self.dense_single
                .resize(max_sym.saturating_add(1), RowSpot::default());

            for ra in left_start..left_end {
                let sym = interned.sym_left(c0, ra);
                if sym.is_empty() {
                    continue;
                }
                let Some(spot) = self.dense_single.get_mut(sym.0 as usize) else {
                    continue;
                };
                if spot.count_a == 0 && spot.count_b == 0 {
                    self.single_len += 1;
                }
                let ra_u32 = u32::try_from(ra).unwrap_or(u32::MAX);
                if spot.count_a == 0 {
                    spot.first_a = ra_u32;
                }
                spot.count_a = spot.count_a.saturating_add(1);
                let freq = spot.count_a as usize;
                if freq > self.top_freq {
                    self.top_freq = freq;
                }
            }

            for rb in right_start..right_end {
                let sym = interned.sym_right(c0, rb);
                if sym.is_empty() {
                    continue;
                }
                let Some(spot) = self.dense_single.get_mut(sym.0 as usize) else {
                    continue;
                };
                if spot.count_a == 0 && spot.count_b == 0 {
                    self.single_len += 1;
                }
                let rb_u32 = u32::try_from(rb).unwrap_or(u32::MAX);
                if spot.count_b == 0 {
                    spot.first_b = rb_u32;
                }
                spot.count_b = spot.count_b.saturating_add(1);
                let freq = spot.count_b as usize;
                if freq > self.top_freq {
                    self.top_freq = freq;
                }
            }
            return;
        }

        self.is_single_col = false;
        self.map.clear();
        let est = (left_end - left_start).max(right_end - right_start);
        if self.map.capacity() < est {
            self.map.reserve(est - self.map.capacity());
        }

        for ra in left_start..left_end {
            let key = Self::extract_key_left(interned, subset_common_indices, ra);
            if !Self::is_key_non_empty(&key) {
                continue;
            }
            let ra_u32 = u32::try_from(ra).unwrap_or(u32::MAX);
            let spot = self.map.entry(key).or_insert(RowSpot {
                count_a: 0,
                first_a: ra_u32,
                count_b: 0,
                first_b: 0,
            });
            if spot.count_a == 0 {
                spot.first_a = ra_u32;
            }
            spot.count_a = spot.count_a.saturating_add(1);
            let freq = spot.count_a as usize;
            if freq > self.top_freq {
                self.top_freq = freq;
            }
        }

        for rb in right_start..right_end {
            let key = Self::extract_key_right(interned, subset_common_indices, rb);
            if !Self::is_key_non_empty(&key) {
                continue;
            }
            let rb_u32 = u32::try_from(rb).unwrap_or(u32::MAX);
            let spot = self.map.entry(key).or_insert(RowSpot {
                count_a: 0,
                first_a: 0,
                count_b: 0,
                first_b: rb_u32,
            });
            if spot.count_b == 0 {
                spot.first_b = rb_u32;
            }
            spot.count_b = spot.count_b.saturating_add(1);
            let freq = spot.count_b as usize;
            if freq > self.top_freq {
                self.top_freq = freq;
            }
        }
    }

    /// Maximum single-key frequency observed across non-empty keys (`max(max_count_a, max_count_b)`).
    #[inline]
    pub const fn top_freq(&self) -> usize {
        self.top_freq
    }

    /// Computes the Stage 2 `f64` collision quality ratio:
    /// `top_freq as f64 / ((max(ha, hb, 1) + 20) as f64)`.
    #[inline]
    pub fn quality_ratio(&self, ha: usize, hb: usize) -> f64 {
        let denom = ha.max(hb).max(1).saturating_add(20) as f64;
        (self.top_freq as f64) / denom
    }

    /// Looks up the `RowSpot` for `key`, returning `None` if absent (or all-empty).
    #[inline]
    pub fn query(&self, key: &[SymbolId]) -> Option<RowSpot> {
        if self.is_single_col {
            let sym = key.first().copied()?;
            if sym.is_empty() {
                return None;
            }
            let spot = *self.dense_single.get(sym.0 as usize)?;
            return (spot.count_a > 0 || spot.count_b > 0).then_some(spot);
        }
        self.map.get(key).copied()
    }

    /// Number of distinct non-empty keys stored in this index.
    #[inline]
    pub fn len(&self) -> usize {
        if self.is_single_col {
            self.single_len
        } else {
            self.map.len()
        }
    }

    /// Returns `true` if no non-empty keys are indexed.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Extracts the composite `KeyVec` for `row` in `left` across `subset_common_indices`.
    #[inline]
    pub fn extract_key_left(
        interned: &InternedPair,
        subset_common_indices: &[usize],
        row: usize,
    ) -> KeyVec {
        let mut key = KeyVec::with_capacity(subset_common_indices.len());
        for &c_idx in subset_common_indices {
            key.push(interned.sym_left(c_idx, row));
        }
        key
    }

    /// Extracts the composite `KeyVec` for `row` in `right` across `subset_common_indices`.
    #[inline]
    pub fn extract_key_right(
        interned: &InternedPair,
        subset_common_indices: &[usize],
        row: usize,
    ) -> KeyVec {
        let mut key = KeyVec::with_capacity(subset_common_indices.len());
        for &c_idx in subset_common_indices {
            key.push(interned.sym_right(c_idx, row));
        }
        key
    }

    /// Returns `true` if at least one `SymbolId` in `key` is non-empty (`!= SymbolId::EMPTY`).
    #[inline]
    pub fn is_key_non_empty(key: &[SymbolId]) -> bool {
        key.iter().any(|s| !s.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::CompareOptions;
    use crate::table::DenseTable;

    fn s(val: &str) -> String {
        val.to_string()
    }

    #[test]
    fn index_pair_ignores_blank_keys_and_computes_f64_quality_ratio() {
        let left = DenseTable::new(vec![
            vec![s("id"), s("group")],
            vec![s("1"), s("dup")],
            vec![s(""), s("")],
            vec![s(""), s("")],
            vec![s(""), s("")],
            vec![s("2"), s("dup")],
            vec![s("3"), s("dup")],
        ]);
        let right = DenseTable::new(vec![
            vec![s("id"), s("group")],
            vec![s("1"), s("dup")],
            vec![s(""), s("")],
            vec![s("2"), s("other")],
        ]);

        let opts = CompareOptions::default();
        let common = vec![(0, 0), (1, 1)];
        let interned = InternedPair::new(&left, &right, &common, 1, 1, &opts);

        let mut idx = IndexPair::new();
        // Subset [0] ("id"): 3 blank rows in left must NOT inflate top_freq!
        idx.populate(&interned, &[0], 1, left.height(), 1, right.height());
        assert_eq!(idx.top_freq(), 1);
        let ratio_id = idx.quality_ratio(left.height(), right.height());
        let expected_id = 1.0_f64 / ((7usize + 20) as f64);
        assert!((ratio_id - expected_id).abs() < 1e-12);
        assert!(ratio_id > 0.0);
        assert!(ratio_id < 0.1);

        let key_r1 = IndexPair::extract_key_left(&interned, &[0], 1);
        assert!(IndexPair::is_key_non_empty(&key_r1));
        assert_eq!(
            idx.query(&key_r1),
            Some(RowSpot {
                count_a: 1,
                first_a: 1,
                count_b: 1,
                first_b: 1,
            })
        );

        let blank_key = IndexPair::extract_key_left(&interned, &[0, 1], 2);
        assert!(!IndexPair::is_key_non_empty(&blank_key));
        assert_eq!(idx.query(&blank_key), None);

        // Reuse the same IndexPair for subset [1] ("group"), where "dup" appears 3 times in left.
        idx.populate(&interned, &[1], 1, left.height(), 1, right.height());
        assert_eq!(idx.top_freq(), 3);
        let ratio_group = idx.quality_ratio(left.height(), right.height());
        let expected_group = 3.0_f64 / 27.0_f64;
        assert!((ratio_group - expected_group).abs() < 1e-12);
        assert!(ratio_group > 0.1);

        // Degenerate 0x0 quality_ratio never divides by zero.
        idx.clear();
        assert_eq!(idx.quality_ratio(0, 0), 0.0);
    }
}
