//! Stage 4 SDK Golden & Integration Tests for `sheetsense`:
//! - Golden Case 1: `20,000 x 80` in-memory `DenseTable` diff benchmark (`< 50ms` in `--release`)
//! - Spec Section 6 fluent CSV & multi-sheet Excel SDK workflows (`left_sparse`, `right_sparse`, `diff_cells`)
//! - Added (`None, Some`) and deleted (`Some, None`) Excel workbooks
//! - `diff_paths` Git diff `/dev/null` & `NUL` handling, logical path hints, and `--sheet` filtering

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rust_xlsxwriter::Workbook;
use sheetsense::{
    align_tables, build_highlighter, compare_tables, decode_bytes, escape_html,
    escape_markdown_cell, is_excel_extension, pad_or_truncate_visual, read_csv_bytes,
    read_csv_file, read_excel_bytes, read_excel_file, read_excel_sheet_bytes, read_tsv_bytes,
    render_ansi, render_ansi_with_options, render_highlighter_csv, render_highlighter_tsv,
    render_html_fragment, render_html_fragment_with_options, render_html_page,
    render_html_page_with_options, render_json, render_json_pretty, render_markdown,
    render_markdown_with_options, sniff_delimiter, strip_ansi_codes, write_csv_string,
    AlignmentResult, AnsiOptions, AnyDiffReport, CellDiff, ColumnDiff, ColumnStatus,
    CompareOptions, CompareOutput, CsvReadOptions, DenseTable, DetectedEncoding, DiffOp,
    DiffSummary, HeaderMode, HighlighterOptions, HighlighterOutput, HighlighterRowTag, HtmlOptions,
    IoError, MarkdownOptions, MoveDisplayStrategy, MoveRecord, RenderError, RowDiff, RowKind,
    SheetDiffReport, SheetSense, SheetSenseBuilder, SheetSenseError, SheetStatus, SideBySideGrid,
    StructuredDiff, TableDiffReport, TableDiffer, TableView, Unit, WorkbookData,
    WorkbookDiffReport, WorkbookDiffSummary, WorkbookDiffer, WorkbookSheet,
};

fn build_20000x80_fixture() -> (DenseTable, DenseTable) {
    const TOTAL_ROWS: usize = 20_000;
    const COLS: usize = 80;
    const DATA_ROWS: usize = TOTAL_ROWS - 1;

    const TIERS: [&str; 5] = ["Common", "Rare", "Epic", "Legendary", "Mythic"];
    const REGIONS: [&str; 6] = ["NA", "EU", "APAC", "LATAM", "MEA", "CN"];
    const STATS: [&str; 8] = ["10", "25", "50", "100", "200", "400", "800", "1600"];

    let build_header = || -> Vec<String> {
        let mut hdr = Vec::with_capacity(COLS);
        hdr.push("id".to_string());
        hdr.push("sku".to_string());
        for c in 2..COLS {
            hdr.push(format!("attr_{c}"));
        }
        hdr
    };

    let build_data_row = |id_num: usize| -> Vec<String> {
        let mut row = Vec::with_capacity(COLS);
        row.push(id_num.to_string());
        row.push(format!("SKU_{id_num}"));
        for c in 2..COLS {
            let val = match c % 4 {
                0 => TIERS[(id_num + c) % TIERS.len()],
                1 => STATS[(id_num.wrapping_mul(3) + c) % STATS.len()],
                2 => REGIONS[(id_num + c.wrapping_mul(5)) % REGIONS.len()],
                // Sparse optional attribute column (empty string in real-world wide sheets)
                _ => "",
            };
            row.push(val.to_string());
        }
        row
    };

    let mut old_flat = Vec::with_capacity(TOTAL_ROWS * COLS);
    old_flat.extend(build_header());
    for id_num in 1..=DATA_ROWS {
        old_flat.extend(build_data_row(id_num));
    }
    let old_table = DenseTable::from_flat(COLS, TOTAL_ROWS, old_flat);

    // Construct `new_table` (also 20,000 rows x 80 cols):
    // - Delete 5 rows at IDs 10_000..=10_004
    // - Insert 5 brand-new rows (IDs 90_001..=90_005) right after ID 12_000
    // - Modify cells in 10 rows at IDs 5_000..=5_009
    let mut new_flat = Vec::with_capacity(TOTAL_ROWS * COLS);
    new_flat.extend(build_header());

    for id_num in 1..=DATA_ROWS {
        if (10_000..=10_004).contains(&id_num) {
            continue;
        }
        let mut row = build_data_row(id_num);
        if (5_000..=5_009).contains(&id_num) {
            if let Some(cell_a) = row.get_mut(2) {
                *cell_a = "Transcendent".to_string();
            }
            if let Some(cell_b) = row.get_mut(5) {
                *cell_b = "9999".to_string();
            }
        }
        new_flat.extend(row);

        if id_num == 12_000 {
            for ins_offset in 1..=5 {
                new_flat.extend(build_data_row(90_000 + ins_offset));
            }
        }
    }
    let new_table = DenseTable::from_flat(COLS, TOTAL_ROWS, new_flat);

    assert_eq!(old_table.height(), TOTAL_ROWS);
    assert_eq!(old_table.width(), COLS);
    assert_eq!(new_table.height(), TOTAL_ROWS);
    assert_eq!(new_table.width(), COLS);

    (old_table, new_table)
}

#[test]
fn golden_1_benchmark_20000x80_in_memory_diff() {
    let (old_table, new_table) = build_20000x80_fixture();
    let differ = SheetSense::builder();

    let iterations = if cfg!(not(debug_assertions)) { 3 } else { 1 };
    let mut best_elapsed = Duration::MAX;
    let mut last_report = None;

    for _ in 0..iterations {
        let start = Instant::now();
        let report = differ.diff_tables(&old_table, &new_table);
        let run_elapsed = start.elapsed();
        if run_elapsed < best_elapsed {
            best_elapsed = run_elapsed;
        }
        last_report = Some(report);
    }

    let report = last_report.expect("at least one benchmark iteration executed");
    println!(
        "Stage 4 Golden 1 (20,000 x 80 DenseTable in-memory diff): {:.2} ms",
        best_elapsed.as_secs_f64() * 1_000.0
    );

    assert!(report.has_changes());
    let summary = report.summary();
    assert_eq!(summary.header_rows, 1);
    assert_eq!(summary.deleted_rows, 5);
    assert_eq!(summary.inserted_rows, 5);
    assert_eq!(summary.modified_rows, 10);
    assert_eq!(summary.modified_cells, 20);
    assert_eq!(summary.moved_rows, 0);
    assert_eq!(summary.unchanged_rows, 19_999 - 5 - 10);

    if cfg!(not(debug_assertions)) {
        assert!(
            best_elapsed < Duration::from_millis(50),
            "Expected 20,000 x 80 in-memory diff < 50ms in --release mode, actual: {:.2}ms",
            best_elapsed.as_secs_f64() * 1_000.0
        );
    }
}

#[test]
fn sdk_spec_section6_csv_bytes_and_renderers() {
    let old_csv = b"\
##var,id,name,atk
##type,int,string,int
##desc,\xE7\xBC\x96\xE5\x8F\xB7,\xE5\x90\x8D\xE7\xA7\xB0,\xE6\x94\xBB\xE5\x87\xBB\xE5\x8A\x9B
,101,  Iron Sword  ,50
,102,Wooden Shield,20
,103,Flame Staff,120
";

    let new_csv = b"\
##var,id,name,atk
##type,int,string,int
##desc,\xE7\xBC\x96\xE5\x8F\xB7,\xE5\x90\x8D\xE7\xA7\xB0,\xE6\x94\xBB\xE5\x87\xBB\xE5\x8A\x9B
,103,Flame Staff,135
,101,Iron Sword,50
,104,Ice Bow,95
";

    let report: TableDiffReport = SheetSense::builder()
        .header_mode(HeaderMode::Auto {
            meta_prefix: Some("##".into()),
        })
        .move_strategy(MoveDisplayStrategy::FollowTarget)
        .ignore_whitespace(true)
        .diff_csv_bytes(old_csv, new_csv)
        .expect("diff_csv_bytes should succeed");

    assert!(report.has_changes());
    assert_eq!(report.summary().header_rows, 3);
    assert_eq!(report.summary().deleted_rows, 1);
    assert_eq!(report.summary().inserted_rows, 1);
    assert_eq!(report.summary().modified_rows, 1);
    assert_eq!(report.summary().moved_rows, 1);
    assert_eq!(report.summary().unchanged_rows, 1);

    let ansi = report.render_ansi();
    let plain_ansi = strip_ansi_codes(&ansi);
    assert!(plain_ansi.contains("Flame Staff"));
    assert!(plain_ansi.contains("120->135"));

    let ansi_no_color = report.render_ansi_with_options(&AnsiOptions {
        color: false,
        ..AnsiOptions::default()
    });
    assert!(!ansi_no_color.contains("\x1b["));

    let html_frag = report.render_html_fragment();
    assert!(html_frag.contains("<table class=\"sheetsense-diff\">"));
    assert!(html_frag.contains("Ice Bow"));

    let html_page = report.render_html_page_with_options(&HtmlOptions {
        title: "Weapon Config <Diff>".to_string(),
        inline_diff: true,
        visualize_whitespace: true,
    });
    assert!(html_page.contains("<!DOCTYPE html>"));
    assert!(html_page.contains("Weapon Config &lt;Diff&gt;"));

    let md = report.render_markdown_with_options(&MarkdownOptions {
        include_summary: true,
    });
    assert!(md.contains("Ice Bow"));
    assert!(md.contains("Wooden Shield"));

    let hl: HighlighterOutput = report.render_highlighter();
    assert_eq!(hl.arrow, "->");
    assert!(hl.row_tags.contains(&HighlighterRowTag::Header));

    let hl_csv = report
        .render_highlighter_csv()
        .expect("render_highlighter_csv should succeed");
    assert!(hl_csv.contains("120->135"));

    let hl_tsv = report
        .render_highlighter_tsv()
        .expect("render_highlighter_tsv should succeed");
    assert!(hl_tsv.contains('\t'));

    let json = report.render_json().expect("render_json should succeed");
    assert!(!json.contains('\n'));
    let json_pretty = report
        .render_json_pretty()
        .expect("render_json_pretty should succeed");
    assert!(json_pretty.contains('\n'));
}

fn build_workbook_old_bytes() -> Vec<u8> {
    let mut wb = Workbook::new();

    let items = wb.add_worksheet();
    items.set_name("Items").expect("set Items sheet name");
    items.write_string(0, 0, "id").expect("write header");
    items.write_string(0, 1, "name").expect("write header");
    items.write_string(0, 2, "price").expect("write header");
    items.write_number(1, 0, 1.0).expect("write id 1");
    items.write_string(1, 1, "Potion").expect("write Potion");
    items.write_number(1, 2, 100.0).expect("write 100");
    items.write_number(2, 0, 2.0).expect("write id 2");
    items
        .write_string(2, 1, "Antidote")
        .expect("write Antidote");
    items.write_number(2, 2, 50.0).expect("write 50");
    items.write_number(3, 0, 3.0).expect("write id 3");
    items.write_string(3, 1, "Elixir").expect("write Elixir");
    items.write_number(3, 2, 500.0).expect("write 500");

    let constants = wb.add_worksheet();
    constants
        .set_name("Constants")
        .expect("set Constants sheet name");
    constants.write_string(0, 0, "key").expect("write key");
    constants.write_string(0, 1, "val").expect("write val");
    constants
        .write_string(1, 0, "MAX_LV")
        .expect("write MAX_LV");
    constants.write_number(1, 1, 99.0).expect("write 99");

    let empty = wb.add_worksheet();
    empty.set_name("EmptyTab").expect("set EmptyTab name");

    let deprecated = wb.add_worksheet();
    deprecated
        .set_name("LegacyRewards")
        .expect("set LegacyRewards name");
    deprecated.write_string(0, 0, "id").expect("write id");
    deprecated.write_number(1, 0, 7.0).expect("write 7");

    wb.save_to_buffer().expect("serialize old workbook")
}

fn build_workbook_new_bytes() -> Vec<u8> {
    let mut wb = Workbook::new();

    let items = wb.add_worksheet();
    items.set_name("Items").expect("set Items sheet name");
    items.write_string(0, 0, "id").expect("write header");
    items.write_string(0, 1, "name").expect("write header");
    items.write_string(0, 2, "price").expect("write header");
    // Row 3 (Elixir) moved up above Row 1 (Potion), Row 2 (Antidote) deleted, Row 4 (Phoenix Down) added
    items.write_number(1, 0, 3.0).expect("write id 3");
    items.write_string(1, 1, "Elixir").expect("write Elixir");
    items.write_number(1, 2, 550.0).expect("write modified 550");
    items.write_number(2, 0, 1.0).expect("write id 1");
    items.write_string(2, 1, "Potion").expect("write Potion");
    items.write_number(2, 2, 100.0).expect("write 100");
    items.write_number(3, 0, 4.0).expect("write id 4");
    items
        .write_string(3, 1, "Phoenix Down")
        .expect("write Phoenix Down");
    items.write_number(3, 2, 300.0).expect("write 300");

    let constants = wb.add_worksheet();
    constants
        .set_name("Constants")
        .expect("set Constants sheet name");
    constants.write_string(0, 0, "key").expect("write key");
    constants.write_string(0, 1, "val").expect("write val");
    constants
        .write_string(1, 0, "MAX_LV")
        .expect("write MAX_LV");
    constants.write_number(1, 1, 99.0).expect("write 99");

    let empty = wb.add_worksheet();
    empty.set_name("EmptyTab").expect("set EmptyTab name");

    let quests = wb.add_worksheet();
    quests.set_name("NewQuests").expect("set NewQuests name");
    quests.write_string(0, 0, "quest_id").expect("write header");
    quests.write_string(1, 0, "Q_001").expect("write Q_001");

    wb.save_to_buffer().expect("serialize new workbook")
}

#[test]
fn sdk_spec_section6_excel_bytes_and_side_by_side_grid_contract() {
    let old_xlsx = Some(build_workbook_old_bytes());
    let new_xlsx = Some(build_workbook_new_bytes());

    let wb_report: WorkbookDiffReport = SheetSense::builder()
        .diff_excel_bytes(old_xlsx.as_deref(), new_xlsx.as_deref())
        .expect("diff_excel_bytes should succeed");

    assert!(wb_report.has_changes());
    let wb_summary: &WorkbookDiffSummary = wb_report.summary();
    assert_eq!(wb_summary.total_sheets, 5);
    assert_eq!(wb_summary.modified_sheets, 1);
    assert_eq!(wb_summary.unchanged_sheets, 1);
    assert_eq!(wb_summary.empty_sheets, 1);
    assert_eq!(wb_summary.deleted_sheets, 1);
    assert_eq!(wb_summary.added_sheets, 1);

    for sheet in wb_report.sheets() {
        let grid: &SideBySideGrid = sheet.side_by_side();
        let left_sparse = grid.left_sparse();
        let right_sparse = grid.right_sparse();
        let diff_cells = grid.diff_cells();

        if sheet.name() == "Items" {
            assert_eq!(sheet.status(), SheetStatus::Modified);
            assert!(sheet.has_changes());
            assert!(!left_sparse.is_empty());
            assert!(!right_sparse.is_empty());
            assert!(!grid.inserted_rows.is_empty());
            assert!(!grid.deleted_rows.is_empty());
            assert!(!grid.moved_rows.is_empty());
            assert!(diff_cells.iter().any(|&(_, _, op)| op == DiffOp::Deleted));
            assert!(diff_cells.iter().any(|&(_, _, op)| op == DiffOp::Added));
            assert!(diff_cells.iter().any(|&(_, _, op)| op == DiffOp::Modified));
        } else if sheet.name() == "Constants" {
            assert_eq!(sheet.status(), SheetStatus::Unchanged);
            assert!(!sheet.has_changes());
            assert!(diff_cells.is_empty());
        } else if sheet.name() == "EmptyTab" {
            assert_eq!(sheet.status(), SheetStatus::Empty);
            assert!(!sheet.has_changes());
            assert_eq!(grid.width, 0);
            assert_eq!(grid.height, 0);
        }
    }

    assert!(wb_report.render_ansi().contains("Items"));
    assert!(wb_report.render_html_fragment().contains("Phoenix Down"));
    assert!(wb_report.render_html_page().contains("<!DOCTYPE html>"));
    assert!(wb_report.render_markdown().contains("### Items (Modified)"));
    assert!(wb_report
        .render_highlighter_csv()
        .expect("workbook highlighter csv")
        .contains("500->550"));
    assert!(wb_report
        .render_highlighter_tsv()
        .expect("workbook highlighter tsv")
        .contains('\t'));

    let wb_json = wb_report.render_json().expect("workbook json");
    assert!(wb_json.contains("\"Items\""));
    assert!(wb_json.contains("\"Modified\""));
    let wb_json_pretty = wb_report
        .render_json_pretty()
        .expect("workbook pretty json");
    assert!(wb_json_pretty.contains('\n'));
}

#[test]
fn sdk_added_and_deleted_workbooks_via_none_sides() {
    let old_bytes = build_workbook_old_bytes();
    let new_bytes = build_workbook_new_bytes();

    // 1. Brand-new added workbook: `old_xlsx = None`
    let added_wb = SheetSense::builder()
        .diff_excel_bytes(None, Some(&new_bytes))
        .expect("added workbook diff should succeed");
    assert!(added_wb.has_changes());
    assert_eq!(added_wb.summary().added_sheets, 3);
    assert_eq!(added_wb.summary().empty_sheets, 1);
    assert_eq!(added_wb.summary().deleted_sheets, 0);
    let items_added: &SheetDiffReport = added_wb.sheet("Items").expect("Items sheet present");
    assert_eq!(items_added.status(), SheetStatus::Added);
    assert!(items_added.side_by_side().left_sparse().is_empty());
    assert!(!items_added.side_by_side().right_sparse().is_empty());

    // 2. Deleted workbook: `new_xlsx = None`
    let deleted_wb = SheetSense::builder()
        .diff_excel_bytes(Some(&old_bytes), None)
        .expect("deleted workbook diff should succeed");
    assert!(deleted_wb.has_changes());
    assert_eq!(deleted_wb.summary().deleted_sheets, 3);
    assert_eq!(deleted_wb.summary().empty_sheets, 1);
    assert_eq!(deleted_wb.summary().added_sheets, 0);
    let items_deleted = deleted_wb.sheet("Items").expect("Items sheet present");
    assert_eq!(items_deleted.status(), SheetStatus::Deleted);
    assert!(!items_deleted.side_by_side().left_sparse().is_empty());
    assert!(items_deleted.side_by_side().right_sparse().is_empty());

    // 3. Both `None`
    let empty_wb = SheetSense::builder()
        .diff_excel_bytes(None, None)
        .expect("None/None workbook diff should succeed");
    assert!(!empty_wb.has_changes());
    assert!(empty_wb.sheets().is_empty());
}

#[test]
fn sdk_diff_paths_git_null_sides_logical_hints_and_sheet_filter() {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir();

    let csv_old = dir.join(format!("ss_stage4_old_{pid}_{seq}.csv"));
    let csv_new = dir.join(format!("ss_stage4_new_{pid}_{seq}.csv"));
    let tsv_blob = dir.join(format!("ss_stage4_git_blob_{pid}_{seq}"));
    let xlsx_blob_old = dir.join(format!("ss_stage4_blob_old_{pid}_{seq}"));
    let xlsx_blob_new = dir.join(format!("ss_stage4_blob_new_{pid}_{seq}"));

    std::fs::write(&csv_old, b"id,val\n1,old\n").expect("write csv_old");
    std::fs::write(&csv_new, b"id,val\n1,new\n2,added\n").expect("write csv_new");
    std::fs::write(&tsv_blob, b"id\tval\n1\ttsv_only\n").expect("write tsv_blob");
    std::fs::write(&xlsx_blob_old, build_workbook_old_bytes()).expect("write xlsx_blob_old");
    std::fs::write(&xlsx_blob_new, build_workbook_new_bytes()).expect("write xlsx_blob_new");

    let differ = SheetSense::builder();

    // 1. Standard CSV `diff_paths` (with ignored sheet_filter on CSV)
    let csv_any = differ
        .diff_paths(None, Some(&csv_old), Some(&csv_new), Some("IgnoredOnCsv"))
        .expect("diff_paths on CSV should succeed");
    assert!(matches!(csv_any, AnyDiffReport::Table(_)));
    assert!(csv_any.has_changes());
    assert!(strip_ansi_codes(&csv_any.render_ansi()).contains("old->new"));
    assert!(csv_any.render_markdown().contains("old -> new"));
    assert!(csv_any.render_html_fragment().contains("<table"));
    assert!(csv_any.render_html_page().contains("<!DOCTYPE html>"));
    assert!(csv_any
        .render_highlighter_csv()
        .expect("any csv")
        .contains("old->new"));
    assert!(csv_any
        .render_highlighter_tsv()
        .expect("any tsv")
        .contains('\t'));
    assert!(csv_any.render_json().expect("any json").contains("\"old\""));
    assert!(csv_any
        .render_json_pretty()
        .expect("any json pretty")
        .contains('\n'));

    // 2. Git diff added TSV file where temp blob has NO extension, resolved via `logical_path_hint` and `/dev/null`
    let tsv_added = differ
        .diff_paths(
            Some(Path::new("configs/skills.tsv")),
            Some(Path::new("/dev/null")),
            Some(&tsv_blob),
            None,
        )
        .expect("diff_paths TSV with /dev/null should succeed");
    if let AnyDiffReport::Table(ref tbl) = tsv_added {
        assert_eq!(tbl.summary().inserted_rows, 2);
        assert_eq!(tbl.side_by_side().width, 2);
    } else {
        panic!("expected AnyDiffReport::Table for TSV");
    }

    // 3. Git diff Excel blobs without `.xlsx` extension, resolved via `logical_path_hint` + `sheet_filter`
    let excel_filtered = differ
        .diff_paths(
            Some(Path::new("configs/shop.xlsx")),
            Some(&xlsx_blob_old),
            Some(&xlsx_blob_new),
            Some("Items"),
        )
        .expect("diff_paths Excel with sheet filter should succeed");
    if let AnyDiffReport::Workbook(ref wb) = excel_filtered {
        assert_eq!(wb.sheets().len(), 1);
        assert_eq!(wb.sheets()[0].name(), "Items");
    } else {
        panic!("expected AnyDiffReport::Workbook for Excel");
    }

    // 4. Windows `NUL` missing side on deleted Excel workbook
    let excel_deleted = differ
        .diff_paths(
            Some(Path::new("configs/shop.xlsx")),
            Some(&xlsx_blob_old),
            Some(Path::new("NUL")),
            None,
        )
        .expect("diff_paths Excel with NUL should succeed");
    assert!(excel_deleted.has_changes());

    // 5. Non-existent `--sheet` filter returns `SheetSenseError::Io(IoError::SheetNotFound)`
    let sheet_err = differ
        .diff_paths(
            Some(Path::new("configs/shop.xlsx")),
            Some(&xlsx_blob_old),
            Some(&xlsx_blob_new),
            Some("NoSuchSheet"),
        )
        .expect_err("missing sheet filter should return Err");
    assert!(matches!(
        sheet_err,
        SheetSenseError::Io(IoError::SheetNotFound(ref s)) if s == "NoSuchSheet"
    ));

    let _ = std::fs::remove_file(&csv_old);
    let _ = std::fs::remove_file(&csv_new);
    let _ = std::fs::remove_file(&tsv_blob);
    let _ = std::fs::remove_file(&xlsx_blob_old);
    let _ = std::fs::remove_file(&xlsx_blob_new);
}

#[test]
fn sdk_public_reexports_and_builder_methods_compile_and_run() {
    let builder: SheetSenseBuilder = TableDiffer::new()
        .options(CompareOptions::default())
        .header_mode(HeaderMode::SingleRow(0))
        .primary_keys(["id"])
        .ignored_columns(["ts"])
        .ordered(true)
        .move_strategy(MoveDisplayStrategy::SplitDeleteInsert)
        .context_rows(2)
        .context_cols(2)
        .show_unchanged_rows(true)
        .show_unchanged_cols(true)
        .ignore_whitespace(true)
        .ignore_case(true)
        .ignore_epsilon(Some(1e-4));

    let wb_differ: WorkbookDiffer = builder.clone();
    let report = wb_differ
        .diff_tsv_bytes(
            b"id\tval\tts\n1\t1.00001\t10\n",
            b"ID\tVAL\tTS\n1\t1.00002\t99\n",
        )
        .expect("diff_tsv_bytes should succeed");
    assert!(!report.has_changes());

    // Verify crate-root re-exported functions & types are directly accessible.
    let (decoded, enc) = decode_bytes(b"a,b\n1,2\n");
    assert_eq!(enc, DetectedEncoding::Utf8);
    assert_eq!(sniff_delimiter(&decoded), b',');
    assert!(is_excel_extension(Path::new("demo.xlsx")));
    assert_eq!(escape_html("<tag>"), "&lt;tag&gt;");
    assert_eq!(escape_markdown_cell("a|b"), "a\\|b");
    assert_eq!(pad_or_truncate_visual("hi", 4), "hi  ");

    let t1 = read_csv_bytes(b"k,v\n1,a\n").expect("read_csv_bytes");
    let t2 = read_tsv_bytes(b"k\tv\n1\tb\n").expect("read_tsv_bytes");
    let _csv_opts = CsvReadOptions::default();
    let serialized = write_csv_string(&t1, b',').expect("write_csv_string");
    assert!(serialized.contains("k,v"));

    let align: AlignmentResult = align_tables(&t1, &t2, &CompareOptions::default());
    assert_eq!(align.col_units_follow.len(), 2);
    let cmp: CompareOutput = compare_tables(&t1, &t2, &CompareOptions::default());
    let sdiff: &StructuredDiff = &cmp.structured;
    assert!(sdiff.has_changes());

    let _hl_out = build_highlighter(sdiff, &CompareOptions::default());
    let _hl_opts = HighlighterOptions::default();
    let _ansi = render_ansi(sdiff, &CompareOptions::default());
    let _ansi2 =
        render_ansi_with_options(sdiff, &CompareOptions::default(), &AnsiOptions::default());
    let _hcsv = render_highlighter_csv(sdiff, &CompareOptions::default()).expect("hl csv");
    let _htsv = render_highlighter_tsv(sdiff, &CompareOptions::default()).expect("hl tsv");
    let _hfrag = render_html_fragment(sdiff, &CompareOptions::default());
    let _hfrag2 = render_html_fragment_with_options(
        sdiff,
        &CompareOptions::default(),
        &HtmlOptions::default(),
    );
    let _hpage = render_html_page(sdiff, &CompareOptions::default());
    let _hpage2 =
        render_html_page_with_options(sdiff, &CompareOptions::default(), &HtmlOptions::default());
    let _md = render_markdown(sdiff, &CompareOptions::default());
    let _md2 = render_markdown_with_options(
        sdiff,
        &CompareOptions::default(),
        &MarkdownOptions::default(),
    );
    let _js = render_json(sdiff).expect("json");
    let _jsp = render_json_pretty(sdiff).expect("json pretty");

    let tv: &dyn TableView = &t1;
    assert_eq!(tv.width(), 2);
    assert_eq!(tv.height(), 2);

    let col_info: &ColumnDiff = &sdiff.columns[0];
    assert_eq!(col_info.status, ColumnStatus::Unchanged);
    assert_eq!(col_info.unit, Unit::matched(0, 0));

    let data_row: &RowDiff = &sdiff.rows[1];
    assert_eq!(data_row.kind, RowKind::Modified);
    assert!(matches!(data_row.cells[1], CellDiff::Modified { .. }));
    let sum_copy: DiffSummary = sdiff.summary;
    assert_eq!(sum_copy.modified_rows, 1);

    let mv = MoveRecord {
        unified_index: 1,
        from_left: 2,
        to_right: 1,
    };
    assert_eq!(mv.from_left, 2);

    let xlsx_buf = build_workbook_old_bytes();
    let parsed_wb: WorkbookData = read_excel_bytes(&xlsx_buf).expect("read_excel_bytes");
    let first_ws: &WorkbookSheet = &parsed_wb.sheets[0];
    assert_eq!(first_ws.name, "Items");
    let single_sheet = read_excel_sheet_bytes(&xlsx_buf, "Constants").expect("read single sheet");
    assert_eq!(single_sheet.cell(0, 1), Some("MAX_LV"));

    let bad_csv = read_csv_file("/nonexistent/sheetsense_missing_file.csv");
    assert!(matches!(bad_csv, Err(IoError::Io(_))));
    let bad_xlsx = read_excel_file("/nonexistent/sheetsense_missing_file.xlsx");
    assert!(matches!(bad_xlsx, Err(IoError::Io(_))));
    if let Err(io_err) = bad_csv {
        let render_err = RenderError::from(io_err);
        let top_err = SheetSenseError::from(render_err);
        assert!(matches!(top_err, SheetSenseError::Render(_)));
    }
}
