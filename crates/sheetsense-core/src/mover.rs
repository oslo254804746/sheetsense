/// Maximum number of contiguous blocks handled by greedy longest-block-first elimination
/// before switching to $O(K \log K)$ Longest Increasing Subsequence (LIS).
const GREEDY_BLOCK_LIMIT: usize = 512;

/// Contiguous run of matched pairs that are also consecutive (`prev_left + 1 == curr_left`)
/// in the source (`left`) table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Block {
    /// Sequential 0-based block identifier.
    pub id: usize,
    /// Starting `left` index of the block.
    pub src_pos: usize,
    /// Starting index of the block within `pairs_sorted_by_right`.
    pub dest_pos: usize,
    /// Number of consecutive matched elements in this block.
    pub len: usize,
}

/// Merges adjacent matched `(left, right)` pairs (ordered by `right`) into contiguous [`Block`]s
/// whenever `prev_left.checked_add(1) == Some(curr_left)`.
pub fn build_contiguous_blocks(pairs_sorted_by_right: &[(usize, usize)]) -> Vec<Block> {
    let Some(&(first_left, _)) = pairs_sorted_by_right.first() else {
        return Vec::new();
    };

    let mut blocks = Vec::new();
    let mut cur_src = first_left;
    let mut cur_dest = 0usize;
    let mut cur_len = 1usize;
    let mut prev_left = first_left;

    for (idx, &(curr_left, _)) in pairs_sorted_by_right.iter().enumerate().skip(1) {
        if prev_left.checked_add(1) == Some(curr_left) {
            cur_len += 1;
        } else {
            blocks.push(Block {
                id: blocks.len(),
                src_pos: cur_src,
                dest_pos: cur_dest,
                len: cur_len,
            });
            cur_src = curr_left;
            cur_dest = idx;
            cur_len = 1;
        }
        prev_left = curr_left;
    }

    blocks.push(Block {
        id: blocks.len(),
        src_pos: cur_src,
        dest_pos: cur_dest,
        len: cur_len,
    });

    blocks
}

/// Detects moved elements among matched `(left, right)` pairs sorted in ascending `right` order.
///
/// Returns a `Vec<bool>` of length `pairs_sorted_by_right.len()` where `true` denotes a moved
/// pair and `false` denotes a stationary trunk pair.
///
/// Mathematical guarantee: all elements marked `false` (stationary) have strictly increasing
/// `left` indices when traversed in `pairs_sorted_by_right` order.
pub fn detect_moved_pairs(pairs_sorted_by_right: &[(usize, usize)]) -> Vec<bool> {
    let n = pairs_sorted_by_right.len();
    if n <= 1 {
        return vec![false; n];
    }

    let blocks = build_contiguous_blocks(pairs_sorted_by_right);
    if blocks.len() <= 1 {
        return vec![false; n];
    }

    if blocks.len() <= GREEDY_BLOCK_LIMIT {
        detect_moved_block_dp(n, &blocks)
    } else {
        detect_moved_lis(pairs_sorted_by_right)
    }
}

/// Exact block-preserving minimum-move dynamic programming for `<= 512` contiguous blocks.
///
/// Because every `Block` is consecutive in both `left` (`src_pos..src_pos + len`) and `right`
/// (`dest_pos..dest_pos + len`) and physical indices are 1-to-1, an optimal Longest Increasing
/// Subsequence never splits a block internally. Maximizing total retained elements across
/// non-conflicting blocks (`prev.src_pos + prev.len <= curr.src_pos`) yields the exact global
/// minimum moved element count while breaking ties deterministically toward longer / earlier blocks.
fn detect_moved_block_dp(total_pairs: usize, blocks: &[Block]) -> Vec<bool> {
    let k = blocks.len();
    // Score tuple: `(total_retained_elements, max_block_len_in_chain, Reverse(first_block_id))`
    let mut best_score: Vec<(usize, usize, std::cmp::Reverse<usize>)> = Vec::with_capacity(k);
    let mut prev_block: Vec<Option<usize>> = vec![None; k];

    for i in 0..k {
        let bi = blocks[i];
        let mut cur_best = (bi.len, bi.len, std::cmp::Reverse(bi.id));
        let mut cur_prev = None;

        for j in 0..i {
            let bj = blocks[j];
            if bj.src_pos.saturating_add(bj.len) <= bi.src_pos {
                let (prev_elems, prev_max_len, first_id) = best_score[j];
                let candidate = (
                    prev_elems.saturating_add(bi.len),
                    prev_max_len.max(bi.len),
                    first_id,
                );
                if candidate > cur_best {
                    cur_best = candidate;
                    cur_prev = Some(j);
                }
            }
        }

        best_score.push(cur_best);
        prev_block[i] = cur_prev;
    }

    let mut best_end = 0usize;
    for i in 1..k {
        if best_score[i] > best_score[best_end] {
            best_end = i;
        }
    }

    let mut is_stationary_block = vec![false; k];
    let mut cursor = Some(best_end);
    while let Some(idx) = cursor {
        is_stationary_block[idx] = true;
        cursor = prev_block[idx];
    }

    let mut moved = vec![false; total_pairs];
    for (block_idx, &keep_stationary) in is_stationary_block.iter().enumerate() {
        if !keep_stationary {
            let b = blocks[block_idx];
            let end = b.dest_pos.saturating_add(b.len);
            if let Some(slice) = moved.get_mut(b.dest_pos..end) {
                slice.fill(true);
            }
        }
    }
    moved
}

fn detect_moved_lis(pairs_sorted_by_right: &[(usize, usize)]) -> Vec<bool> {
    let n = pairs_sorted_by_right.len();
    let mut tails_val: Vec<usize> = Vec::with_capacity(n);
    let mut tails_idx: Vec<usize> = Vec::with_capacity(n);
    let mut prev_idx: Vec<usize> = vec![usize::MAX; n];

    for (i, &(left_val, _)) in pairs_sorted_by_right.iter().enumerate() {
        let pos = tails_val.partition_point(|&x| x < left_val);
        if pos > 0 {
            prev_idx[i] = tails_idx[pos - 1];
        }
        if pos == tails_val.len() {
            tails_val.push(left_val);
            tails_idx.push(i);
        } else {
            tails_val[pos] = left_val;
            tails_idx[pos] = i;
        }
    }

    let mut moved = vec![true; n];
    if let Some(&last_idx) = tails_idx.last() {
        let mut curr = last_idx;
        while curr < n {
            moved[curr] = false;
            curr = prev_idx[curr];
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_stationary_strictly_monotonic(pairs: &[(usize, usize)], moved: &[bool]) {
        assert_eq!(pairs.len(), moved.len());
        let mut prev_left: Option<usize> = None;
        let mut prev_right: Option<usize> = None;
        for (&(l, r), &is_moved) in pairs.iter().zip(moved.iter()) {
            if is_moved {
                continue;
            }
            if let Some(pl) = prev_left {
                assert!(
                    l > pl,
                    "stationary left indices must be strictly increasing: {pl} -> {l}"
                );
            }
            if let Some(pr) = prev_right {
                assert!(
                    r > pr,
                    "stationary right indices must be strictly increasing: {pr} -> {r}"
                );
            }
            prev_left = Some(l);
            prev_right = Some(r);
        }
    }

    #[test]
    fn empty_and_unmoved_inputs() {
        assert!(build_contiguous_blocks(&[]).is_empty());
        assert!(detect_moved_pairs(&[]).is_empty());

        let single = [(5, 2)];
        assert_eq!(
            build_contiguous_blocks(&single),
            vec![Block {
                id: 0,
                src_pos: 5,
                dest_pos: 0,
                len: 1,
            }]
        );
        assert_eq!(detect_moved_pairs(&single), vec![false]);

        let unmoved = [(0, 0), (1, 1), (2, 3), (3, 4)];
        let blocks = build_contiguous_blocks(&unmoved);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].len, 4);
        assert_eq!(detect_moved_pairs(&unmoved), vec![false; 4]);
    }

    #[test]
    fn greedy_block_mover_detects_single_row_jump_across_trunk() {
        // Row 100 moved up to right=2 while 0..8 stays in order (with row 5 deleted on left).
        let pairs = vec![
            (0, 0),
            (1, 1),
            (100, 2), // moved row
            (2, 3),
            (3, 4),
            (4, 5),
            // row 5 deleted on left, so left jumps from 4 to 6
            (6, 6),
            (7, 7),
        ];

        let blocks = build_contiguous_blocks(&pairs);
        assert_eq!(blocks.len(), 4);

        let moved = detect_moved_pairs(&pairs);
        assert_eq!(
            moved,
            vec![false, false, true, false, false, false, false, false]
        );
        assert_stationary_strictly_monotonic(&pairs, &moved);
    }

    #[test]
    fn lis_fallback_over_512_blocks_maintains_strict_monotonicity() {
        // Construct > 512 non-contiguous blocks by interleaving an increasing trunk of 600 even
        // left indices with 600 reversed odd left indices (> 1100 blocks total).
        let mut pairs = Vec::with_capacity(1200);
        let mut r = 0usize;
        for i in 0..600usize {
            let trunk_left = i * 2;
            let moved_left = (599 - i) * 2 + 1;
            pairs.push((trunk_left, r));
            r += 1;
            pairs.push((moved_left, r));
            r += 1;
        }

        let blocks = build_contiguous_blocks(&pairs);
        assert!(blocks.len() > GREEDY_BLOCK_LIMIT);

        let moved = detect_moved_pairs(&pairs);
        let stationary_count = moved.iter().filter(|&&m| !m).count();
        // LIS has length >= 600 (in fact 601: 600 trunk elements + 1 crossing odd element).
        assert!(stationary_count >= 600);
        assert_stationary_strictly_monotonic(&pairs, &moved);
    }
}
