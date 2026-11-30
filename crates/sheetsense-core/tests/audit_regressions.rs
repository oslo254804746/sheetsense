use sheetsense_core::{
    align_tables, build_side_by_side_grid, build_structured_diff, cells_equal, compare_tables,
    compute_diff_summary, detect_moved_pairs, numbers_within_epsilon, validate_options_for_tables,
    CompareOptions, ConfigError, DenseTable, HeaderMode, MoveDisplayStrategy, TableAllocationError,
    TableView, Unit, DEFAULT_MAX_TABLE_BYTES, DEFAULT_MAX_TABLE_CELLS,
};

fn make_table(rows: &[&[&str]]) -> DenseTable {
    DenseTable::new(
        rows.iter()
            .map(|r| r.iter().map(|s| (*s).to_string()).collect())
            .collect(),
    )
}

#[test]
fn p0_02_dense_table_overflow_and_serde_guards() {
    let err = DenseTable::try_from_flat(usize::MAX, 2, Vec::new())
        .expect_err("overflowing dimensions must return Err");
    assert_eq!(
        err,
        TableAllocationError::DimensionsOverflow {
            width: usize::MAX,
            height: 2,
        }
    );

    let err_cap =
        DenseTable::try_from_flat_with_limits(100, 100, vec![String::new(); 10_000], 500, 1024)
            .expect_err("exceeding max_cells must return Err");
    assert!(matches!(
        err_cap,
        TableAllocationError::CellLimitExceeded {
            cells: 10_000,
            max_cells: 500
        }
    ));

    let err_bytes =
        DenseTable::try_from_flat_with_limits(2, 2, vec!["abcdefghij".into(); 4], 500, 16)
            .expect_err("exceeding max_bytes must return Err");
    assert!(matches!(
        err_bytes,
        TableAllocationError::ByteLimitExceeded { .. }
    ));

    // Legacy `from_flat` must never panic even on overflowing dimensions.
    let fallback = DenseTable::from_flat(usize::MAX, 2, Vec::new());
    assert_eq!(fallback.width(), 0);
    assert_eq!(fallback.height(), 0);

    #[cfg(feature = "serde")]
    {
        let bad_json = r#"{"width":18446744073709551615,"height":2,"cells":[]}"#;
        let res: Result<DenseTable, _> = serde_json::from_str(bad_json);
        assert!(
            res.is_err(),
            "overflowing dimensions in JSON must return Err"
        );
    }
}

#[test]
fn p1_02_header_detection_banner_offset_and_headless_numeric() {
    // 1. Two-line preamble banner before actual header
    let left_banner = make_table(&[
        &["Export Report", ""],
        &["Generated 2026-01-01", ""],
        &["id", "score"],
        &["1", "10"],
        &["2", "20"],
    ]);
    let right_banner = make_table(&[
        &["Export Report", ""],
        &["Generated 2026-01-01", ""],
        &["id", "score"],
        &["1", "15"],
        &["2", "20"],
    ]);
    let al_banner = align_tables(&left_banner, &right_banner, &CompareOptions::default());
    assert_eq!(al_banner.key_row_left, Some(2));
    assert_eq!(al_banner.key_row_right, Some(2));

    // 2. Offset header at row 8 (> legacy 5-row scan limit)
    let mut rows_a: Vec<Vec<String>> = (0..8).map(|_| vec![String::new(), String::new()]).collect();
    rows_a.push(vec!["id".into(), "name".into()]);
    rows_a.push(vec!["1".into(), "Sword".into()]);
    let mut rows_b = rows_a.clone();
    rows_b[9][1] = "Shield".into();
    let t_a = DenseTable::new(rows_a);
    let t_b = DenseTable::new(rows_b);
    let al_offset = align_tables(&t_a, &t_b, &CompareOptions::default());
    assert_eq!(al_offset.key_row_left, Some(8));
    assert_eq!(al_offset.key_row_right, Some(8));

    // 3. Headless pure-numeric tables must not treat row 0 as renamed headers
    let num_a = make_table(&[&["1", "100"], &["2", "200"]]);
    let num_b = make_table(&[&["3", "100"], &["4", "200"]]);
    let out_num = compare_tables(&num_a, &num_b, &CompareOptions::default());
    assert_eq!(out_num.alignment.key_row_left, None);
    assert_eq!(out_num.alignment.key_row_right, None);
    assert_eq!(out_num.structured.summary.renamed_cols, 0);
}

#[test]
fn p1_03_all_ignored_columns_pair_rows_without_false_delete_insert() {
    let left = make_table(&[&["a", "b"], &["1", "x"], &["2", "y"]]);
    let right = make_table(&[&["a", "b"], &["9", "z"], &["8", "w"]]);
    let opts = CompareOptions {
        ignored_columns: vec!["a".into(), "b".into()],
        ..CompareOptions::default()
    };
    let out = compare_tables(&left, &right, &opts);
    assert!(!out.structured.has_changes());
    assert_eq!(out.structured.summary.deleted_rows, 0);
    assert_eq!(out.structured.summary.inserted_rows, 0);
    assert_eq!(out.structured.summary.unchanged_rows, 2);
}

#[test]
fn p1_04_and_p1_05_epsilon_row_col_alignment_and_large_integer_precision() {
    // P1-04: Row keys and renamed column values differing only within epsilon
    let left = make_table(&[
        &["key", "price"],
        &["0.100000", "10.0000"],
        &["0.200000", "20.0000"],
        &["0.300000", "30.0000"],
    ]);
    let right = make_table(&[
        &["key", "cost"],
        &["0.200004", "20.0003"],
        &["0.100004", "10.0003"],
        &["0.300004", "30.0003"],
    ]);
    let opts = CompareOptions {
        ignore_epsilon: Some(1e-3),
        ordered: false,
        ..CompareOptions::default()
    };
    let out = compare_tables(&left, &right, &opts);
    assert_eq!(out.structured.summary.renamed_cols, 1);
    assert_eq!(out.structured.summary.deleted_rows, 0);
    assert_eq!(out.structured.summary.inserted_rows, 0);
    assert_eq!(out.structured.summary.modified_rows, 0);

    // Augmenting-path bipartite matching:
    let bip_a = make_table(&[&["k", "v"], &["1.000", "A"], &["1.004", "B"]]);
    let bip_b = make_table(&[&["k", "v"], &["0.996", "A"], &["1.001", "B"]]);
    let bip_opts = CompareOptions {
        ignore_epsilon: Some(0.005),
        ordered: false,
        ..CompareOptions::default()
    };
    let bip_out = compare_tables(&bip_a, &bip_b, &bip_opts);
    assert!(!bip_out.structured.has_changes());
    // Exact Case 41 (`41-epsilon-matching`): [1, 0] vs [0.8, 1.8], eps = 1.0, unordered
    let c41_a = make_table(&[&["amount"], &["1"], &["0"]]);
    let c41_b = make_table(&[&["amount"], &["0.8"], &["1.8"]]);
    let c41_opts = CompareOptions {
        ignore_epsilon: Some(1.0),
        ordered: false,
        ..CompareOptions::default()
    };
    let c41_out = compare_tables(&c41_a, &c41_b, &c41_opts);
    assert!(!c41_out.structured.has_changes());
    assert_eq!(c41_out.structured.summary.deleted_rows, 0);
    assert_eq!(c41_out.structured.summary.inserted_rows, 0);

    // P1-05: 64-bit integer precision beyond f64's 2^53 mantissa
    let eps_opts = CompareOptions {
        ignore_epsilon: Some(1e-6),
        ..CompareOptions::default()
    };
    assert!(
        !cells_equal("9007199254740992", "9007199254740993", &eps_opts),
        "distinct integers differing by 1 must not collapse under epsilon=1e-6"
    );
    assert!(
        cells_equal("9007199254740992", "9007199254740992.0000005", &eps_opts),
        "decimal within 1e-6 of large integer must still compare equal"
    );
}

#[test]
fn p1_06_validate_primary_key_errors() {
    let left = make_table(&[&["id", "dup", "dup", "ign"], &["1", "a", "b", "x"]]);
    let right = make_table(&[&["id", "dup", "dup", "ign"], &["1", "a", "b", "y"]]);

    let missing_opts = CompareOptions {
        primary_keys: vec!["non_existent".into()],
        ..CompareOptions::default()
    };
    assert!(matches!(
        validate_options_for_tables(&left, &right, &missing_opts),
        Err(ConfigError::PrimaryKeyNotFound { key }) if key == "non_existent"
    ));

    let dup_opts = CompareOptions {
        primary_keys: vec!["dup".into()],
        ..CompareOptions::default()
    };
    assert!(matches!(
        validate_options_for_tables(&left, &right, &dup_opts),
        Err(ConfigError::PrimaryKeyAmbiguous { key }) if key == "dup"
    ));

    let conflict_opts = CompareOptions {
        primary_keys: vec!["ign".into()],
        ignored_columns: vec!["ign".into()],
        ..CompareOptions::default()
    };
    assert!(matches!(
        validate_options_for_tables(&left, &right, &conflict_opts),
        Err(ConfigError::PrimaryKeyIgnored { key }) if key == "ign"
    ));
}

#[test]
fn p1_07_low_quality_subset_still_links_full_width_unique_row_move() {
    // Exact Case 54 (`54-quality-gate`): 32 unique `aXX,yXX` rows, 10 duplicate `"",bulk` rows
    // (pushing `quality_ratio` on `y` and `(x,y)` to `10 / 66 = 0.1515 >= 0.1`), and `"",target`
    // surrounded by distinct stop/end rows so neighbor propagation cannot reach it.
    let mut base: Vec<Vec<String>> = vec![vec!["x".into(), "y".into()]];
    for i in 0..32 {
        base.push(vec![format!("a{i:02}"), format!("y{i:02}")]);
    }
    let bulk: Vec<Vec<String>> = (0..10)
        .map(|_| vec![String::new(), "bulk".into()])
        .collect();

    let mut rows_a = Vec::new();
    rows_a.extend_from_slice(&base[..8]);
    rows_a.push(vec![String::new(), "left-stop".into()]);
    rows_a.push(vec![String::new(), "target".into()]);
    rows_a.push(vec![String::new(), "left-end".into()]);
    rows_a.extend_from_slice(&base[8..15]);
    rows_a.extend_from_slice(&bulk);
    rows_a.extend_from_slice(&base[15..]);

    let mut rows_b = Vec::new();
    rows_b.extend_from_slice(&base[..12]);
    rows_b.push(vec![String::new(), "right-stop".into()]);
    rows_b.push(vec![String::new(), "target".into()]);
    rows_b.push(vec![String::new(), "right-end".into()]);
    rows_b.extend_from_slice(&base[12..15]);
    rows_b.extend_from_slice(&bulk);
    rows_b.extend_from_slice(&base[15..]);

    let left = DenseTable::new(rows_a);
    let right = DenseTable::new(rows_b);
    let opts = CompareOptions {
        header_mode: HeaderMode::SingleRow(0),
        ..CompareOptions::default()
    };
    let out = compare_tables(&left, &right, &opts);
    assert_eq!(out.structured.summary.moved_rows, 1);
    assert_eq!(out.structured.summary.deleted_rows, 2);
    assert_eq!(out.structured.summary.inserted_rows, 2);
}

#[test]
fn p1_11_and_p3_01_unordered_split_monotonicity_and_summary_consistency() {
    let left = make_table(&[&["id", "val"], &["1", "a"], &["2", "b"], &["3", "c"]]);
    let right = make_table(&[&["id", "val"], &["3", "c"], &["1", "a"], &["2", "b"]]);

    for ordered in [true, false] {
        let opts = CompareOptions {
            ordered,
            move_strategy: MoveDisplayStrategy::SplitDeleteInsert,
            ..CompareOptions::default()
        };
        let alignment = align_tables(&left, &right, &opts);
        let grid = build_side_by_side_grid(&left, &right, &alignment, &opts);
        let structured = build_structured_diff(&left, &right, &alignment, &opts);
        let fast_summary = compute_diff_summary(&left, &right, &alignment, &opts);

        assert_eq!(
            structured.summary, fast_summary,
            "compute_diff_summary must match StructuredDiff::summary (ordered={ordered})"
        );

        let mut prev_l: Option<usize> = None;
        let mut prev_r: Option<usize> = None;
        for u in &grid.row_units {
            if let Some(l) = u.left {
                if let Some(pl) = prev_l {
                    assert!(
                        pl < l,
                        "left coordinates must be strictly monotonic under SplitDeleteInsert"
                    );
                }
                prev_l = Some(l);
            }
            if let Some(r) = u.right {
                if let Some(pr) = prev_r {
                    assert!(
                        pr < r,
                        "right coordinates must be strictly monotonic under SplitDeleteInsert"
                    );
                }
                prev_r = Some(r);
            }
        }
    }
}

#[test]
fn p2_01_exact_dp_mover_minimizes_moved_elements() {
    // Moving 3 items [0, 1, 2] past 3 items [3, 4, 5] while [6, 7, 8] stays at end -> 3 moved items (not 6!)
    let pairs_a: Vec<(usize, usize)> = [3usize, 4, 5, 0, 1, 2, 6, 7, 8]
        .into_iter()
        .enumerate()
        .map(|(r, l)| (l, r))
        .collect();
    let moved_a = detect_moved_pairs(&pairs_a);
    assert_eq!(moved_a.iter().filter(|&&m| m).count(), 3);

    // [2, 4, 0, 1, 3] -> LIS has length 3 ([0, 1, 3]), so minimum moved count is 2 ([2, 4]), not 3!
    let pairs_b: Vec<(usize, usize)> = [2usize, 4, 0, 1, 3]
        .into_iter()
        .enumerate()
        .map(|(r, l)| (l, r))
        .collect();
    let moved_b = detect_moved_pairs(&pairs_b);
    assert_eq!(moved_b.iter().filter(|&&m| m).count(), 2);
}

#[test]
fn p2_06_column_diff_tracks_explicit_and_auto_key_columns() {
    let left = make_table(&[
        &["meta", "item_id", "qty"],
        &["x", "10", "1"],
        &["x", "20", "2"],
    ]);
    let right = make_table(&[
        &["meta", "item_id", "qty"],
        &["x", "10", "5"],
        &["x", "20", "2"],
    ]);

    let explicit_opts = CompareOptions {
        primary_keys: vec!["item_id".into()],
        ..CompareOptions::default()
    };
    let out_exp = compare_tables(&left, &right, &explicit_opts);
    assert!(!out_exp.structured.columns[0].is_key);
    assert!(out_exp.structured.columns[1].is_key);
    assert!(!out_exp.structured.columns[2].is_key);
}

struct ZeroHeightHugeWidthView;

impl TableView for ZeroHeightHugeWidthView {
    fn width(&self) -> usize {
        usize::MAX
    }

    fn height(&self) -> usize {
        0
    }

    fn cell(&self, _col: usize, _row: usize) -> Option<&str> {
        None
    }
}

#[test]
fn n04_zero_area_limits_streaming_serde_sparse_and_diff_guard() {
    // 1. Zero-area tables with extreme single dimension must return CellLimitExceeded
    for (w, h) in [
        (usize::MAX, 0),
        (0, usize::MAX),
        (1usize << 40, 0),
        (0, DEFAULT_MAX_TABLE_CELLS + 1),
    ] {
        let err = DenseTable::try_from_flat(w, h, Vec::new())
            .expect_err("huge zero-area dimension must fail");
        assert!(matches!(
            err,
            TableAllocationError::CellLimitExceeded { .. }
        ));

        let err_sparse = DenseTable::try_from_sparse_with_limits(
            w,
            h,
            &[],
            DEFAULT_MAX_TABLE_CELLS,
            DEFAULT_MAX_TABLE_BYTES,
        )
        .expect_err("huge zero-area sparse dimension must fail");
        assert!(matches!(
            err_sparse,
            TableAllocationError::CellLimitExceeded { .. }
        ));

        let fallback = DenseTable::from_flat(w, h, Vec::new());
        assert_eq!(fallback, DenseTable::empty());
    }

    let err_new_zero = DenseTable::try_new_with_limits(vec![Vec::new(); 10], 5, 1024)
        .expect_err("0-width rows exceeding max_cells must fail");
    assert!(matches!(
        err_new_zero,
        TableAllocationError::CellLimitExceeded {
            cells: 10,
            max_cells: 5
        }
    ));

    // Small zero-area tables canonicalize to DenseTable::empty()
    assert_eq!(
        DenseTable::try_from_flat_with_limits(5, 0, Vec::new(), 10, 1024)
            .expect("small zero-height table should canonicalize"),
        DenseTable::empty()
    );
    assert_eq!(
        DenseTable::try_new_with_limits(vec![Vec::new(); 3], 10, 1024)
            .expect("small zero-width rows should canonicalize"),
        DenseTable::empty()
    );
    assert_eq!(
        DenseTable::try_from_sparse_with_limits(0, 5, &[], 10, 1024)
            .expect("small sparse zero-width table should canonicalize"),
        DenseTable::empty()
    );

    // 2. try_from_sparse_with_limits matches flat assembly (sorted unique + unsorted/dup fallback)
    let entries = vec![
        (4u32, 2u32, "id".to_string()),
        (4, 3, "val".to_string()),
        (5, 2, "1".to_string()),
        (5, 3, "old".to_string()),
    ];
    let sparse = DenseTable::try_from_sparse_with_limits(4, 6, &entries, 1000, 10_000)
        .expect("sorted sparse assembly should succeed");
    assert_eq!(sparse.width(), 4);
    assert_eq!(sparse.height(), 6);
    assert_eq!(sparse.cell(0, 0), Some(""));
    assert_eq!(sparse.cell(2, 4), Some("id"));
    assert_eq!(sparse.cell(3, 4), Some("val"));
    assert_eq!(sparse.cell(2, 5), Some("1"));
    assert_eq!(sparse.cell(3, 5), Some("old"));

    let unsorted_dup = vec![
        (1u32, 1u32, "first".to_string()),
        (0, 0, "top".to_string()),
        (1, 1, "second".to_string()),
        (99, 99, "oob".to_string()),
    ];
    let sparse_fb = DenseTable::try_from_sparse_with_limits(2, 2, &unsorted_dup, 100, 10_000)
        .expect("unsorted/duplicate sparse assembly should succeed");
    assert_eq!(sparse_fb.cell(0, 0), Some("top"));
    assert_eq!(sparse_fb.cell(1, 0), Some(""));
    assert_eq!(sparse_fb.cell(0, 1), Some(""));
    assert_eq!(sparse_fb.cell(1, 1), Some("second"));

    assert!(matches!(
        DenseTable::try_from_sparse_with_limits(10, 10, &[], 50, 100_000),
        Err(TableAllocationError::CellLimitExceeded {
            cells: 100,
            max_cells: 50
        })
    ));
    assert!(matches!(
        DenseTable::try_from_sparse_with_limits(2, 2, &unsorted_dup, 100, 16),
        Err(TableAllocationError::ByteLimitExceeded { .. })
    ));

    // 3. Streaming Deserialize rejects Case 68 zero-area huge dimensions and round-trips valid tables
    #[cfg(feature = "serde")]
    {
        for bad in [
            r#"{"cells":[],"width":18446744073709551615,"height":0}"#,
            r#"{"cells":[],"width":0,"height":18446744073709551615}"#,
            r#"{"cells":[],"width":1099511627776,"height":0}"#,
            r#"{"cells":[],"width":0,"height":1000000000}"#,
            r#"{"width":18446744073709551615,"height":0,"cells":[]}"#,
            r#"{"cells":[],"width":8000,"height":8000}"#,
        ] {
            assert!(
                serde_json::from_str::<DenseTable>(bad).is_err(),
                "must reject {bad}"
            );
        }

        // Extra cells truncated safely; different field order + unknown field accepted
        let trunc: DenseTable =
            serde_json::from_str(r#"{"extra":true,"width":1,"height":1,"cells":["a","b","c"]}"#)
                .expect("valid truncated JSON should deserialize");
        assert_eq!(trunc.width(), 1);
        assert_eq!(trunc.height(), 1);
        assert_eq!(trunc.cell(0, 0), Some("a"));

        let round_trip_json =
            serde_json::to_string(&sparse).expect("sparse table should serialize");
        let decoded: DenseTable =
            serde_json::from_str(&round_trip_json).expect("round-trip JSON should deserialize");
        assert_eq!(decoded, sparse);

        let seq_decoded: DenseTable =
            serde_json::from_str(r#"[["x","y"],2,1]"#).expect("seq JSON should deserialize");
        assert_eq!(seq_decoded.cell(0, 0), Some("x"));
        assert_eq!(seq_decoded.cell(1, 0), Some("y"));
    }

    // 4. Custom TableView with huge width and 0 height must not panic/OOM in diff.rs
    let small = make_table(&[&["id", "val"], &["1", "x"]]);
    let out = compare_tables(&small, &ZeroHeightHugeWidthView, &CompareOptions::default());
    assert_eq!(out.side_by_side.width, 2);
    assert_eq!(out.side_by_side.height, 2);
}

#[test]
fn n05_unordered_side_by_side_grid_monotonic_across_3000_permutations() {
    fn next(seed: &mut u64) -> u64 {
        let mut x = *seed;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *seed = x;
        x
    }

    fn is_strictly_mono(units: &[Unit]) -> bool {
        let mut pl: Option<usize> = None;
        let mut pr: Option<usize> = None;
        for u in units {
            if let Some(l) = u.left {
                if pl.is_some_and(|p| l <= p) {
                    return false;
                }
                pl = Some(l);
            }
            if let Some(r) = u.right {
                if pr.is_some_and(|p| r <= p) {
                    return false;
                }
                pr = Some(r);
            }
        }
        true
    }

    fn covers_all(units: &[Unit], h_left: usize, h_right: usize) -> bool {
        let mut l: Vec<usize> = units.iter().filter_map(|u| u.left).collect();
        let mut r: Vec<usize> = units.iter().filter_map(|u| u.right).collect();
        l.sort_unstable();
        r.sort_unstable();
        l.len() == h_left
            && r.len() == h_right
            && l.iter().enumerate().all(|(i, &v)| i == v)
            && r.iter().enumerate().all(|(i, &v)| i == v)
    }

    // Minimal repro from Case 79
    let min_a = make_table(&[&["id"], &["1"], &["2"]]);
    let min_b = make_table(&[&["id"], &["2"], &["1"]]);
    for strat in [
        MoveDisplayStrategy::FollowTarget,
        MoveDisplayStrategy::SplitDeleteInsert,
    ] {
        let opts = CompareOptions {
            ordered: false,
            move_strategy: strat,
            ..CompareOptions::default()
        };
        let out = compare_tables(&min_a, &min_b, &opts);
        assert!(is_strictly_mono(&out.side_by_side.row_units));
        assert!(covers_all(&out.side_by_side.row_units, 3, 3));
        assert!(!out.structured.has_changes());
        assert_eq!(out.structured.summary.moved_rows, 0);
        assert_eq!(out.structured.summary.inserted_rows, 0);
        assert_eq!(out.structured.summary.deleted_rows, 0);
    }

    for seed_idx in 1..=3000u64 {
        let mut s = seed_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1;
        let n = 3 + (next(&mut s) as usize % 20);
        let dup_heavy = next(&mut s).is_multiple_of(3);
        let frozen = next(&mut s).is_multiple_of(3);

        let mut base: Vec<Vec<String>> = (0..n)
            .map(|i| {
                let id = if dup_heavy {
                    format!("k{}", next(&mut s) % 4)
                } else {
                    format!("k{i}")
                };
                let v = if dup_heavy {
                    format!("v{}", next(&mut s) % 3)
                } else {
                    format!("v{}", next(&mut s) % 1000)
                };
                vec![id, v]
            })
            .collect();

        let mut old = vec![vec!["id".to_string(), "val".to_string()]];
        if frozen {
            old.push(vec!["##int".to_string(), "##str".to_string()]);
        }
        let mut new = old.clone();
        old.extend(base.iter().cloned());

        for j in (1..base.len()).rev() {
            let k = (next(&mut s) as usize) % (j + 1);
            base.swap(j, k);
        }
        let pure_perm = seed_idx % 5 == 0;
        if pure_perm {
            new.extend(base);
        } else {
            let mut nb = Vec::new();
            for mut r in base {
                let x = next(&mut s) % 10;
                if x == 0 {
                    continue;
                }
                if x == 1 {
                    r[1].push('*');
                }
                nb.push(r);
                if next(&mut s).is_multiple_of(8) {
                    nb.push(vec![format!("new{}", next(&mut s) % 100), "ins".into()]);
                }
            }
            new.extend(nb);
        }

        let ho = old.len();
        let hn = new.len();
        let to = DenseTable::new(old);
        let tn = DenseTable::new(new);

        for strat in [
            MoveDisplayStrategy::FollowTarget,
            MoveDisplayStrategy::SplitDeleteInsert,
        ] {
            let opts = CompareOptions {
                ordered: false,
                move_strategy: strat,
                ..CompareOptions::default()
            };
            let out = compare_tables(&to, &tn, &opts);
            assert!(
                is_strictly_mono(&out.side_by_side.row_units),
                "seed={seed_idx} strat={strat:?} non-monotonic: {:?}",
                out.side_by_side.row_units
            );
            assert!(
                covers_all(&out.side_by_side.row_units, ho, hn),
                "seed={seed_idx} strat={strat:?} coverage mismatch"
            );
            if pure_perm {
                assert_eq!(out.structured.summary.moved_rows, 0);
                assert_eq!(out.structured.summary.inserted_rows, 0);
                assert_eq!(out.structured.summary.deleted_rows, 0);
                assert_eq!(out.structured.summary.modified_rows, 0);
            }
        }
    }
}

#[test]
fn n06_explicit_primary_keys_never_fallback_to_heuristic_stage2() {
    let old = make_table(&[&["id", "val"], &["1", "x"], &["2", "y"]]);
    let new = make_table(&[&["id", "val"], &["2", "y"], &["1", "X"]]);

    for (keys, ignored) in [
        (vec!["missing"], vec![]),
        (vec!["id", "missing"], vec![]),
        (vec![""], vec![]),
        (vec!["id"], vec!["id"]),
    ] {
        let opts = CompareOptions {
            primary_keys: keys.iter().map(|s| (*s).to_string()).collect(),
            ignored_columns: ignored.iter().map(|s| (*s).to_string()).collect(),
            ..CompareOptions::default()
        };
        assert!(validate_options_for_tables(&old, &new, &opts).is_err());
        let out = compare_tables(&old, &new, &opts);
        assert!(
            out.structured.columns.iter().all(|c| !c.is_key),
            "invalid explicit primary_keys={keys:?} must never trigger heuristic key discovery"
        );
        assert_eq!(
            out.structured.summary.modified_rows, 0,
            "invalid explicit primary_keys={keys:?} must not pair row 1 via heuristic `id`"
        );
    }

    // Empty primary key must be rejected even if the table has an unnamed blank header cell
    let blank_hdr_old = make_table(&[&["id", "", "val"], &["1", "a", "x"], &["2", "b", "y"]]);
    let blank_hdr_new = make_table(&[&["id", "", "val"], &["2", "b", "y"], &["1", "a", "X"]]);
    let empty_pk_opts = CompareOptions {
        primary_keys: vec![String::new()],
        ..CompareOptions::default()
    };
    assert!(matches!(
        validate_options_for_tables(&blank_hdr_old, &blank_hdr_new, &empty_pk_opts),
        Err(ConfigError::PrimaryKeyNotFound { .. })
    ));
}

#[test]
fn n09_exact_decimal_and_scientific_numbers_within_epsilon() {
    // Scientific notation vs integer beyond 2^53
    assert!(!numbers_within_epsilon(
        "9007199254740993",
        "9007199254740992e0",
        0.0
    ));
    assert!(numbers_within_epsilon(
        "9007199254740993",
        "9007199254740992e0",
        1.0
    ));
    assert!(!numbers_within_epsilon(
        "9007199254740993",
        "9.007199254740992e15",
        0.0
    ));
    assert!(numbers_within_epsilon("1e2", "100.000", 0.0));
    assert!(numbers_within_epsilon("1.5", "15e-1", 0.0));
    assert!(numbers_within_epsilon("+0.0", "-0.0", 0.0));
    assert!(numbers_within_epsilon("-0.000", "0", 0.0));

    // Underflow below f64 subnormal
    assert!(!numbers_within_epsilon("1e-400", "0", 0.0));
    assert!(numbers_within_epsilon("1e-400", "0", 4.9e-324));
    assert!(numbers_within_epsilon("4.9e-324", "0", 4.9e-324));
    assert!(!numbers_within_epsilon("4.9e-324", "0", 0.0));

    // Beyond i128 and beyond f64::MAX
    let ten50 = format!("1{}", "0".repeat(50));
    let ten50_plus_1e9 = format!("1{}1{}", "0".repeat(40), "0".repeat(9));
    assert!(!numbers_within_epsilon(&ten50, &ten50_plus_1e9, 1.0));
    assert!(numbers_within_epsilon(&ten50, &ten50_plus_1e9, 1e9));

    let ten400 = format!("1{}", "0".repeat(400));
    let ten400_plus_1 = format!("1{}1", "0".repeat(399));
    assert!(!numbers_within_epsilon(&ten400, &ten400_plus_1, 0.0));
    assert!(numbers_within_epsilon(&ten400, &ten400_plus_1, 1.0));

    let nines401 = "9".repeat(401);
    let nines400_8 = format!("{}8", "9".repeat(400));
    assert!(numbers_within_epsilon(&nines401, &nines400_8, 1.0));
    assert!(!numbers_within_epsilon(&nines401, &nines400_8, 0.5));

    // High-precision fractional difference > eps that previously overflowed i128 and collapsed in f64
    assert!(!numbers_within_epsilon(
        "123456789012345678901.5",
        "123456789012345678901.000000000000000001",
        1e-12
    ));
    assert!(numbers_within_epsilon(
        "123456789012345678901.5",
        "123456789012345678901.000000000000000001",
        0.5
    ));
    assert!(!numbers_within_epsilon(
        "1.0000000000000000001",
        "1.0000000000000000002",
        1e-20
    ));
    assert!(numbers_within_epsilon(
        "1.0000000000000000001",
        "1.0000000000000000002",
        1e-18
    ));

    // Borrow and opposite-sign boundary cases
    assert!(numbers_within_epsilon("100", "99", 1.0));
    assert!(!numbers_within_epsilon("100", "99", 0.5));
    assert!(numbers_within_epsilon("100.1", "99.9", 0.25));
    assert!(numbers_within_epsilon("0.25", "-0.25", 0.5));
    assert!(!numbers_within_epsilon("0.2500001", "-0.25", 0.5));
    assert!(numbers_within_epsilon("0.2499", "-0.2501", 0.5));
    assert!(!numbers_within_epsilon("0.2499", "-0.2502", 0.5));

    // Non-decimal / non-finite tokens
    assert!(!numbers_within_epsilon("NaN", "NaN", 1.0));
    assert!(!numbers_within_epsilon("NaN", "nan", 1.0));
    assert!(!numbers_within_epsilon("inf", "Inf", 1.0));
    assert!(!numbers_within_epsilon("inf", "1e400", 1.0));
    assert!(!numbers_within_epsilon("1,000", "1000", 1.0));
    assert!(!numbers_within_epsilon("0x10", "16", 1.0));
    assert!(!numbers_within_epsilon("1_000", "1000", 1.0));

    // Huge exponents must not OOM or panic
    assert!(!numbers_within_epsilon("1e999999999", "2e999999999", 1e10));
    assert!(numbers_within_epsilon("1e999999999", "10e999999998", 0.0));
    assert!(!numbers_within_epsilon("1e-999999999", "0", 0.0));
    assert!(numbers_within_epsilon("1e-999999999", "0", 1e-30));
    assert!(!numbers_within_epsilon("0.5", "-1e-999999999", 0.5));
    assert!(numbers_within_epsilon(
        "0e99999999999999999999999999999999999999999",
        "0",
        0.0
    ));
}

#[test]
fn n12_auto_header_empty_index_banner_and_kv_preambles() {
    // (a) 2-column unnamed index header with all column names renamed (Case 71a)
    let p2_old = make_table(&[&["", "old_color"], &["row_a", "red"], &["row_b", "blue"]]);
    let p2_new = make_table(&[&["", "new_color"], &["row_a", "green"], &["row_b", "blue"]]);
    let al_p2 = align_tables(&p2_old, &p2_new, &CompareOptions::default());
    assert_eq!(al_p2.key_row_left, Some(0));
    assert_eq!(al_p2.key_row_right, Some(0));

    // (a) 3-column Pandas numeric index, text index, and trailing empty header (Case 71a)
    for (old, new) in [
        (
            make_table(&[
                &["", "old_id", "old_color"],
                &["0", "alice", "green"],
                &["1", "bob", "yellow"],
            ]),
            make_table(&[
                &["", "new_id", "new_color"],
                &["0", "alice", "green"],
                &["1", "bob", "yellow"],
            ]),
        ),
        (
            make_table(&[
                &["", "old_id", "old_color"],
                &["r0", "alice", "green"],
                &["r1", "bob", "yellow"],
            ]),
            make_table(&[
                &["", "new_id", "new_color"],
                &["r0", "alice", "green"],
                &["r1", "bob", "yellow"],
            ]),
        ),
        (
            make_table(&[
                &["old_id", "old_color", ""],
                &["alice", "green", "x"],
                &["bob", "yellow", "x"],
            ]),
            make_table(&[
                &["new_id", "new_color", ""],
                &["alice", "green", "x"],
                &["bob", "yellow", "x"],
            ]),
        ),
    ] {
        let out = compare_tables(&old, &new, &CompareOptions::default());
        assert_eq!(out.alignment.key_row_left, Some(0));
        assert_eq!(out.alignment.key_row_right, Some(0));
        assert_eq!(out.structured.summary.renamed_cols, 2);
        assert_eq!(out.structured.summary.inserted_rows, 0);
        assert_eq!(out.structured.summary.deleted_rows, 0);
        assert_eq!(out.structured.summary.modified_rows, 0);
    }

    // (b) Identical 1-cell title banner at row 0 + all-renamed header at row 1 (Case 71b)
    let b_old = make_table(&[
        &["Quarterly Report", ""],
        &["old_id", "old_color"],
        &["alice", "green"],
        &["bob", "yellow"],
    ]);
    let b_new = make_table(&[
        &["Quarterly Report", ""],
        &["new_id", "new_color"],
        &["alice", "green"],
        &["bob", "yellow"],
    ]);
    let out_b = compare_tables(&b_old, &b_new, &CompareOptions::default());
    assert_eq!(out_b.alignment.key_row_left, Some(1));
    assert_eq!(out_b.alignment.key_row_right, Some(1));
    assert_eq!(out_b.structured.summary.renamed_cols, 2);
    assert_eq!(out_b.structured.summary.inserted_rows, 0);
    assert_eq!(out_b.structured.summary.deleted_rows, 0);
    assert_eq!(out_b.structured.summary.modified_rows, 0);

    // (c) Multi-cell KV preamble rows (Case 70b & 80-header-kv)
    let kv1_old = make_table(&[
        &["Prepared by", "Alice", "Dept", "Ops"],
        &["id", "name", "dept", "role"],
        &["1", "Bob", "Eng", "SWE"],
        &["2", "Carol", "Eng", "SRE"],
    ]);
    let kv1_new = make_table(&[
        &["Prepared by", "Alice", "Dept", "Ops"],
        &["id", "name", "dept", "role"],
        &["1", "Bob", "Eng", "Staff"],
        &["2", "Carol", "Eng", "SRE"],
    ]);
    let out_kv1 = compare_tables(&kv1_old, &kv1_new, &CompareOptions::default());
    assert_eq!(out_kv1.alignment.key_row_left, Some(1));
    assert_eq!(out_kv1.alignment.key_row_right, Some(1));
    assert_eq!(out_kv1.structured.summary.modified_rows, 1);

    let kv2_old = make_table(&[
        &["Generated", "2024-01-03", "By", "alice", "Final"],
        &["id", "name", "qty", "price", "region"],
        &["1", "apple", "10", "1.5", "east"],
        &["2", "banana", "20", "0.5", "west"],
    ]);
    let kv2_new = make_table(&[
        &["Generated", "2024-02-07", "By", "bob", "Final"],
        &["id", "name", "qty", "price", "region"],
        &["1", "apple", "10", "1.5", "east"],
        &["2", "banana", "21", "0.5", "west"],
    ]);
    let out_kv2 = compare_tables(&kv2_old, &kv2_new, &CompareOptions::default());
    assert_eq!(out_kv2.alignment.key_row_left, Some(1));
    assert_eq!(out_kv2.alignment.key_row_right, Some(1));
    assert_eq!(out_kv2.structured.summary.modified_rows, 1);
    assert_eq!(out_kv2.structured.summary.modified_cells, 1);

    // Wider KV preamble on both sides (`populated = 6` > header `populated = 5`)
    let kvw_old = make_table(&[
        &["Prepared by", "Alice0", "Dept", "Sales", "Status", "Final"],
        &["id", "name", "qty", "price", "region", ""],
        &["1", "apple", "10", "1.5", "east", ""],
        &["2", "banana", "20", "0.5", "west", ""],
    ]);
    let kvw_new = make_table(&[
        &["Prepared by", "Alice0", "Dept", "Sales", "Status", "Final"],
        &["id", "name", "qty", "price", "region", ""],
        &["1", "apple", "10", "1.5", "east", ""],
        &["2", "banana", "21", "0.5", "west", ""],
    ]);
    let out_kvw = compare_tables(&kvw_old, &kvw_new, &CompareOptions::default());
    assert_eq!(out_kvw.alignment.key_row_left, Some(1));
    assert_eq!(out_kvw.alignment.key_row_right, Some(1));
    assert_eq!(out_kvw.structured.summary.modified_rows, 1);

    // Non-regression: normal header with spaces + text-only first data row must keep row 0 as header
    let spaced_old = make_table(&[
        &["First Name", "Last Name", "Age"],
        &["Alice", "Smith", "Unknown"],
        &["Bob", "Jones", "25"],
    ]);
    let spaced_new = make_table(&[
        &["First Name", "Last Name", "Age"],
        &["Alice", "Smith", "Unknown"],
        &["Bob", "Jones", "26"],
    ]);
    let al_spaced = align_tables(&spaced_old, &spaced_new, &CompareOptions::default());
    assert_eq!(al_spaced.key_row_left, Some(0));
    assert_eq!(al_spaced.key_row_right, Some(0));
}

#[test]
fn n14_large_n_epsilon_matching_eliminates_cliff_above_500() {
    for n in [501usize, 1200] {
        // Reversed-distinct: every row has a unique epsilon partner at distance 0.01
        let mut left_rows = vec![vec!["amount".to_string()]];
        let mut right_rows = vec![vec!["amount".to_string()]];
        for i in 0..n {
            left_rows.push(vec![format!("{}", i * 10)]);
        }
        for i in (0..n).rev() {
            right_rows.push(vec![format!("{}.01", i * 10)]);
        }
        let tl = DenseTable::new(left_rows);
        let tr = DenseTable::new(right_rows);

        for ordered in [true, false] {
            let opts = CompareOptions {
                ordered,
                ignore_epsilon: Some(0.02),
                ..CompareOptions::default()
            };
            let out = compare_tables(&tl, &tr, &opts);
            assert_eq!(
                out.structured.summary.unchanged_rows, n,
                "n={n} ordered={ordered} should pair all rows without N=501 cliff"
            );
            assert_eq!(out.structured.summary.inserted_rows, 0);
            assert_eq!(out.structured.summary.deleted_rows, 0);
        }
    }

    // Chain-shuffled at N=600 (unordered, eps=1.0)
    let n = 600usize;
    let mut left_chain = vec![vec!["v".to_string()]];
    let mut right_chain = vec![vec!["v".to_string()]];
    for i in 0..n {
        let a_idx = (i * 17 + 5) % n;
        let b_idx = (i * 23 + 11) % n;
        left_chain.push(vec![format!("{a_idx}")]);
        right_chain.push(vec![format!("{b_idx}.5")]);
    }
    let out_chain = compare_tables(
        &DenseTable::new(left_chain),
        &DenseTable::new(right_chain),
        &CompareOptions {
            ordered: false,
            ignore_epsilon: Some(1.0),
            ..CompareOptions::default()
        },
    );
    assert_eq!(out_chain.structured.summary.unchanged_rows, n);
    assert_eq!(out_chain.structured.summary.inserted_rows, 0);
    assert_eq!(out_chain.structured.summary.deleted_rows, 0);

    // Complete dense cluster at N=600 (unordered, eps=1.0)
    let mut left_comp = vec![vec!["amount".to_string()]];
    let mut right_comp = vec![vec!["amount".to_string()]];
    for i in 0..n {
        left_comp.push(vec![format!("{:.9}", (i as f64) * 1e-9)]);
    }
    for i in (0..n).rev() {
        right_comp.push(vec![format!("{:.9}", (i as f64) * 1e-9 + 5e-10)]);
    }
    let out_comp = compare_tables(
        &DenseTable::new(left_comp),
        &DenseTable::new(right_comp),
        &CompareOptions {
            ordered: false,
            ignore_epsilon: Some(1.0),
            ..CompareOptions::default()
        },
    );
    assert_eq!(out_comp.structured.summary.unchanged_rows, n);
    assert_eq!(out_comp.structured.summary.inserted_rows, 0);
    assert_eq!(out_comp.structured.summary.deleted_rows, 0);
}

#[test]
fn r3_05_validate_options_rejects_infinity_and_blank_pk_on_empty_tables() {
    let empty = DenseTable::empty();
    let non_empty = make_table(&[&["id", "val"], &["1", "100"], &["2", "200"]]);

    for bad_eps in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -1e-9] {
        assert!(!numbers_within_epsilon("1", "2", bad_eps));
        assert!(matches!(
            validate_options_for_tables(
                &non_empty,
                &non_empty,
                &CompareOptions {
                    ignore_epsilon: Some(bad_eps),
                    ..CompareOptions::default()
                }
            ),
            Err(ConfigError::InvalidEpsilon(_))
        ));
    }

    for bad_pk in ["", "   "] {
        assert!(matches!(
            validate_options_for_tables(
                &empty,
                &empty,
                &CompareOptions {
                    primary_keys: vec![bad_pk.to_string()],
                    ..CompareOptions::default()
                }
            ),
            Err(ConfigError::PrimaryKeyNotFound { .. })
        ));
    }
}
