//! Stage 1 Golden Test Matrix for `sheetsense-core` (Spec Section 7).

use sheetsense_core::{
    compare_tables, CellDiff, ColumnStatus, CompareOptions, DenseTable, DiffOp,
    MoveDisplayStrategy, RowKind, TableView, Unit,
};

fn row(cols: &[&str]) -> Vec<String> {
    cols.iter().map(|s| (*s).to_string()).collect()
}

/// Golden Case 1:
/// 全空表 / `1x1` 空串表 / 单侧空表不死循环不 panic
#[test]
fn golden_1_empty_one_by_one_and_one_sided_empty_tables() {
    let opts = CompareOptions::default();

    // 0x0 vs 0x0
    let empty_a = DenseTable::empty();
    let empty_b = DenseTable::empty();
    assert_eq!(empty_a.cell(0, 0), None);
    assert_eq!(empty_a.cell(usize::MAX, usize::MAX), None);
    let out_0x0 = compare_tables(&empty_a, &empty_b, &opts);
    assert!(!out_0x0.structured.summary.has_changes());
    assert_eq!(out_0x0.side_by_side.width, 0);
    assert_eq!(out_0x0.side_by_side.height, 0);

    // 1x1 empty string vs whitespace-only 2x2
    let blank_1x1 = DenseTable::new(vec![row(&[""])]);
    let blank_2x2 = DenseTable::new(vec![row(&["  ", "\t"]), row(&["\n", ""])]);
    assert!(blank_1x1.is_effectively_empty());
    assert!(blank_2x2.is_effectively_empty());
    let out_blank = compare_tables(&blank_1x1, &blank_2x2, &opts);
    assert!(!out_blank.structured.summary.has_changes());

    // Left empty vs Right populated -> all inserted
    let populated = DenseTable::new(vec![
        row(&["id", "name"]),
        row(&["1", "Alice"]),
        row(&["2", "Bob"]),
    ]);
    let out_left_empty = compare_tables(&blank_1x1, &populated, &opts);
    assert_eq!(out_left_empty.side_by_side.inserted_rows, vec![0, 1, 2]);
    assert_eq!(out_left_empty.side_by_side.inserted_cols, vec![0, 1]);
    assert!(out_left_empty.side_by_side.deleted_rows.is_empty());
    assert!(out_left_empty
        .side_by_side
        .diff_cells()
        .iter()
        .all(|&(_, _, op)| op == DiffOp::Added));

    // Left populated vs Right empty -> all deleted
    let out_right_empty = compare_tables(&populated, &empty_b, &opts);
    assert_eq!(out_right_empty.side_by_side.deleted_rows, vec![0, 1, 2]);
    assert_eq!(out_right_empty.side_by_side.deleted_cols, vec![0, 1]);
    assert!(out_right_empty.side_by_side.inserted_rows.is_empty());
    assert!(out_right_empty
        .side_by_side
        .diff_cells()
        .iter()
        .all(|&(_, _, op)| op == DiffOp::Deleted));
}

/// Golden Case 2:
/// 中间增删多行后，下方万行数据 0 误报
#[test]
fn golden_2_ten_thousand_rows_zero_false_positives_after_middle_inserts_and_deletes() {
    let mut rows_a = Vec::with_capacity(10_005);
    let mut rows_b = Vec::with_capacity(10_010);

    let header = row(&["id", "sku", "category", "price", "stock"]);
    rows_a.push(header.clone());
    rows_b.push(header);

    for i in 1..=10_000usize {
        let r = vec![
            format!("{i}"),
            format!("SKU-{i:06}"),
            format!("CAT-{}", i % 25),
            format!("{}.99", (i * 7) % 500),
            format!("{}", (i * 13) % 1000),
        ];
        // Delete rows 500, 501, 502 in B
        if !(500..=502).contains(&i) {
            rows_b.push(r.clone());
        }
        // Insert 5 brand new rows right after row 1200 in B
        if i == 1200 {
            for ins in 1..=5 {
                rows_b.push(vec![
                    format!("NEW-{ins}"),
                    format!("SKU-NEW-{ins}"),
                    "CAT-NEW".to_string(),
                    "99.00".to_string(),
                    "10".to_string(),
                ]);
            }
        }
        rows_a.push(r);
    }

    let left = DenseTable::new(rows_a);
    let right = DenseTable::new(rows_b);
    let out = compare_tables(&left, &right, &CompareOptions::default());

    assert_eq!(out.structured.summary.deleted_rows, 3);
    assert_eq!(out.structured.summary.inserted_rows, 5);
    assert_eq!(out.structured.summary.modified_rows, 0);
    assert_eq!(out.structured.summary.modified_cells, 0);
    assert_eq!(out.structured.summary.moved_rows, 0);
    assert_eq!(out.structured.summary.unchanged_rows, 9_997);
}

/// Golden Case 3:
/// 第 0 列 ID 被修改时，依靠其余列子集仍能精准识别同行修改
#[test]
fn golden_3_modified_first_column_id_still_matches_same_row_via_subsets() {
    let left = DenseTable::new(vec![
        row(&["id", "username", "email", "department"]),
        row(&["1001", "alice", "alice@sheetsense.dev", "Core"]),
        row(&["1002", "bob", "bob@sheetsense.dev", "Storage"]),
        row(&["1003", "carol", "carol@sheetsense.dev", "Render"]),
    ]);
    let right = DenseTable::new(vec![
        row(&["id", "username", "email", "department"]),
        row(&["1001", "alice", "alice@sheetsense.dev", "Core"]),
        row(&["9999", "bob", "bob@sheetsense.dev", "Storage"]), // Col 0 ID changed 1002 -> 9999!
        row(&["1003", "carol", "carol@sheetsense.dev", "Render"]),
    ]);

    let out = compare_tables(&left, &right, &CompareOptions::default());
    assert_eq!(out.structured.summary.inserted_rows, 0);
    assert_eq!(out.structured.summary.deleted_rows, 0);
    assert_eq!(out.structured.summary.modified_rows, 1);
    assert_eq!(out.structured.summary.modified_cells, 1);

    let bob_row = &out.structured.rows[2];
    assert_eq!(bob_row.unit, Unit::matched(2, 2));
    assert_eq!(bob_row.kind, RowKind::Modified);
    assert_eq!(
        bob_row.cells[0],
        CellDiff::Modified {
            old: "1002".to_string(),
            new: "9999".to_string(),
        }
    );
    assert_eq!(out.side_by_side.diff_cells(), &[(2, 0, DiffOp::Modified)]);
}

/// Golden Case 4:
/// 重复表头列（`tag, tag`）与多个空表头列（`"", ""`）正确配对
#[test]
fn golden_4_duplicate_headers_and_multiple_empty_headers_pair_in_gap_order() {
    let left = DenseTable::new(vec![
        row(&["id", "tag", "tag", "", "", "score"]),
        row(&["1", "t1", "t2", "n1", "n2", "10"]),
        row(&["2", "t3", "t4", "n3", "n4", "20"]),
    ]);
    let right = DenseTable::new(vec![
        row(&["id", "tag", "tag", "", "", "score"]),
        row(&["1", "t1", "t2_mod", "n1", "n2", "10"]),
        row(&["2", "t3", "t4", "n3", "n4_mod", "20"]),
    ]);

    let out = compare_tables(&left, &right, &CompareOptions::default());
    assert_eq!(out.structured.summary.inserted_cols, 0);
    assert_eq!(out.structured.summary.deleted_cols, 0);
    assert_eq!(out.structured.columns.len(), 6);
    for (idx, col) in out.structured.columns.iter().enumerate() {
        assert_eq!(col.unit, Unit::matched(idx, idx));
        assert_eq!(col.status, ColumnStatus::Unchanged);
    }

    assert_eq!(out.structured.summary.modified_cells, 2);
    assert_eq!(
        out.side_by_side.diff_cells(),
        &[(1, 2, DiffOp::Modified), (2, 4, DiffOp::Modified)]
    );
}

/// Golden Case 5:
/// `##var / ##type / ##desc` 多行导表表头冻结不乱序
#[test]
fn golden_5_luban_multirow_meta_headers_frozen_in_order() {
    let left = DenseTable::new(vec![
        row(&["##var", "id", "name", "atk"]),
        row(&["##type", "int", "string", "int"]),
        row(&["##desc", "编号", "武器名", "攻击力"]),
        row(&["", "101", "铁剑", "50"]),
        row(&["", "102", "钢刀", "80"]),
        row(&["", "103", "长弓", "65"]),
    ]);
    // Reorder data rows (103 moved above 101) and edit ##desc header comment on col 3
    let right = DenseTable::new(vec![
        row(&["##var", "id", "name", "atk"]),
        row(&["##type", "int", "string", "int"]),
        row(&["##desc", "编号", "武器名", "基础攻击力"]),
        row(&["", "103", "长弓", "65"]),
        row(&["", "101", "铁剑", "55"]),
        row(&["", "102", "钢刀", "80"]),
    ]);

    let out = compare_tables(&left, &right, &CompareOptions::default());
    assert_eq!(out.alignment.frozen_rows_left, 3);
    assert_eq!(out.alignment.frozen_rows_right, 3);

    // First 3 unified rows MUST be the frozen headers (0,0), (1,1), (2,2) in exact order, never moved!
    for (hdr_idx, hdr_row) in out.structured.rows.iter().enumerate().take(3) {
        assert_eq!(hdr_row.kind, RowKind::Header);
        assert_eq!(hdr_row.unit, Unit::matched(hdr_idx, hdr_idx));
        assert!(!hdr_row.is_moved);
    }
    assert!(out.structured.summary.has_header_changes);
    assert_eq!(out.structured.summary.moved_rows, 1);
    assert_eq!(out.structured.summary.modified_rows, 1);
    assert_eq!(out.structured.summary.modified_cells, 1);
}

/// Golden Case 6:
/// 第 100 行上移至第 2 行同时删除第 50 行，`FollowTarget` 与 `SplitDeleteInsert` 双模式坐标均精确无误
#[test]
fn golden_6_row_100_moved_to_row_2_while_row_50_deleted_both_strategies() {
    let mut rows_a = Vec::with_capacity(101);
    rows_a.push(row(&["id", "payload"]));
    for r in 1..=100usize {
        rows_a.push(vec![format!("ID_{r:03}"), format!("VAL_{r:03}")]);
    }

    let mut rows_b = Vec::with_capacity(100);
    rows_b.push(row(&["id", "payload"]));
    rows_b.push(vec!["ID_001".to_string(), "VAL_001".to_string()]);
    // Old row 100 moved up to row 2 in new table (with payload also edited to verify modified detection!)
    rows_b.push(vec!["ID_100".to_string(), "VAL_100_EDITED".to_string()]);
    for r in 2..=99usize {
        if r == 50 {
            continue; // Old row 50 deleted!
        }
        rows_b.push(vec![format!("ID_{r:03}"), format!("VAL_{r:03}")]);
    }

    let left = DenseTable::new(rows_a);
    let right = DenseTable::new(rows_b);

    // 1. FollowTarget (default):
    //    - Unified row 2 MUST be (Some(100), Some(2)), NOT deleted row 50!
    //    - Deleted row 50 MUST remain between old row 49 (u_row=50) and old row 51 (u_row=52) -> u_row = 51!
    let opts_follow = CompareOptions {
        move_strategy: MoveDisplayStrategy::FollowTarget,
        ..CompareOptions::default()
    };
    let out_follow = compare_tables(&left, &right, &opts_follow);
    let grid_follow = &out_follow.side_by_side;

    assert_eq!(grid_follow.row_units[0], Unit::matched(0, 0));
    assert_eq!(grid_follow.row_units[1], Unit::matched(1, 1));
    assert_eq!(grid_follow.row_units[2], Unit::matched(100, 2));
    assert_eq!(grid_follow.row_units[50], Unit::matched(49, 50));
    assert_eq!(grid_follow.row_units[51], Unit::deleted(50));
    assert_eq!(grid_follow.row_units[52], Unit::matched(51, 51));

    assert_eq!(grid_follow.deleted_rows, vec![51]);
    assert!(grid_follow.inserted_rows.is_empty());
    assert_eq!(grid_follow.moved_rows.len(), 1);
    assert_eq!(grid_follow.moved_rows[0].unified_index, 2);
    assert_eq!(grid_follow.moved_rows[0].from_left, 100);
    assert_eq!(grid_follow.moved_rows[0].to_right, 2);

    // Only edited cell in moved row (u_row=2, u_col=1) + deleted row 50 (u_row=51, u_cols 0..2)
    assert_eq!(
        grid_follow.diff_cells(),
        &[
            (2, 1, DiffOp::Modified),
            (51, 0, DiffOp::Deleted),
            (51, 1, DiffOp::Deleted),
        ]
    );

    // 2. SplitDeleteInsert:
    //    - Moved row (100 -> 2) split into pure insert at u_row=2 and pure delete at u_row=101!
    //    - Deleted row 50 STILL at u_row=51!
    //    - Both left physical indices and right physical indices are strictly monotonic!
    let opts_split = CompareOptions {
        move_strategy: MoveDisplayStrategy::SplitDeleteInsert,
        ..CompareOptions::default()
    };
    let out_split = compare_tables(&left, &right, &opts_split);
    let grid_split = &out_split.side_by_side;

    assert!(grid_split.moved_rows.is_empty());
    assert_eq!(grid_split.inserted_rows, vec![2]);
    assert_eq!(grid_split.deleted_rows, vec![51, 101]);
    assert_eq!(grid_split.row_units[2], Unit::inserted(2));
    assert_eq!(grid_split.row_units[51], Unit::deleted(50));
    assert_eq!(grid_split.row_units[101], Unit::deleted(100));

    let left_indices: Vec<usize> = grid_split.row_units.iter().filter_map(|u| u.left).collect();
    let right_indices: Vec<usize> = grid_split
        .row_units
        .iter()
        .filter_map(|u| u.right)
        .collect();
    assert_eq!(left_indices, (0..=100).collect::<Vec<_>>());
    assert_eq!(right_indices, (0..=99).collect::<Vec<_>>());
}
