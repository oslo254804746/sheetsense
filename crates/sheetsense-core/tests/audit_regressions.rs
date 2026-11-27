use sheetsense_core::{
    align_tables, build_side_by_side_grid, build_structured_diff, cells_equal, compare_tables,
    compute_diff_summary, detect_moved_pairs, validate_options_for_tables, CompareOptions,
    ConfigError, DenseTable, HeaderMode, MoveDisplayStrategy, TableAllocationError,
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
