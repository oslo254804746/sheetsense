//! Stage 3 Golden Test Matrix for `sheetsense-render` (Spec Section 7).

use sheetsense_core::{compare_tables, CompareOptions, DenseTable};
use sheetsense_render::{
    build_highlighter, render_ansi, render_highlighter_csv, render_html_fragment,
    render_html_fragment_with_options, render_html_page, strip_ansi_codes, HighlighterRowTag,
    HtmlOptions,
};
use unicode_width::UnicodeWidthChar;

fn row(cols: &[&str]) -> Vec<String> {
    cols.iter().map(|s| (*s).to_string()).collect()
}

/// Golden Case 1:
/// 单元格含 `"Lv1->Lv2"` 及 `"..."` 时动态升级 `"-->"` 且不误伤未改单元格
#[test]
fn golden_1_dynamic_arrow_upgrade_preserves_lv1_to_lv2_and_ellipsis_cells() {
    let left = DenseTable::new(vec![
        row(&["id", "progression", "notes", "atk"]),
        row(&["1", "Lv1->Lv2", "loading...", "100"]),
        row(&["2", "Lv2->Lv3", "unchanged...", "200"]),
    ]);
    let right = DenseTable::new(vec![
        row(&["id", "progression", "notes", "atk"]),
        row(&["1", "Lv1->Lv2", "loading...", "150"]), // atk modified 100 -> 150
        row(&["2", "Lv2->Lv3", "unchanged...", "200"]),
    ]);

    let opts = CompareOptions {
        show_unchanged_rows: true,
        ..CompareOptions::default()
    };
    let out = compare_tables(&left, &right, &opts);
    let hl = build_highlighter(&out.structured, &opts);

    // Arrow MUST dynamically upgrade to "-->" because "Lv1->Lv2" contains "->"
    assert_eq!(hl.arrow, "-->");
    assert_eq!(
        hl.row_tags[1],
        HighlighterRowTag::Modified("-->".to_string())
    );

    // Modified cell uses "-->"
    assert_eq!(hl.table.cell(4, 1), Some("100-->150"));

    // Unchanged cells containing "Lv1->Lv2" and "..." MUST remain 100% untouched!
    assert_eq!(hl.table.cell(2, 1), Some("Lv1->Lv2"));
    assert_eq!(hl.table.cell(3, 1), Some("loading..."));
    assert_eq!(hl.table.cell(2, 2), Some("Lv2->Lv3"));
    assert_eq!(hl.table.cell(3, 2), Some("unchanged..."));

    let csv_out = render_highlighter_csv(&out.structured, &opts).expect("CSV render");
    assert!(csv_out.contains("100-->150"));
    assert!(csv_out.contains("Lv1->Lv2"));
    assert!(csv_out.contains("loading..."));
}

/// Golden Case 2:
/// 中英混排表格 ANSI 输出列宽垂直对齐校验
#[test]
fn golden_2_cjk_mixed_ansi_vertical_border_alignment() {
    let left = DenseTable::new(vec![
        row(&["id", "名称Name", "描述Desc", "数值"]),
        row(&["1", "轩辕剑Excalibur", "上古神兵，锋利无比", "100"]),
        row(&["2", "Iron Shield", "基础护盾A", "50"]),
        row(&[
            "3",
            "魔法杖Wand",
            "超长中文描述测试看看截断边界是否严格对齐不会歪斜一列",
            "80",
        ]),
    ]);
    let right = DenseTable::new(vec![
        row(&["id", "名称Name", "描述Desc", "数值"]),
        row(&["1", "轩辕剑Excalibur", "上古神兵，锋利无比", "125"]),
        row(&["2", "Iron Shield", "强化护盾B", "50"]),
        row(&[
            "3",
            "魔法杖Wand",
            "超长中文描述测试看看截断边界是否严格对齐不会歪斜一列",
            "80",
        ]),
        row(&["4", "新增药水Potion", "恢复HP+500", "10"]),
    ]);

    let opts = CompareOptions {
        show_unchanged_rows: true,
        ..CompareOptions::default()
    };
    let out = compare_tables(&left, &right, &opts);
    let ansi = render_ansi(&out.structured, &opts);
    assert!(ansi.contains("\x1b["));

    let stripped = strip_ansi_codes(&ansi);
    let content_lines: Vec<&str> = stripped.lines().filter(|l| l.contains('│')).collect();
    assert!(
        content_lines.len() >= 5,
        "Expected bordered table lines, got:\n{stripped}"
    );

    // Compute exact visual column positions of every '│' border on each row
    let mut expected_bar_positions: Option<Vec<usize>> = None;
    for line in content_lines {
        let mut col_pos = 0usize;
        let mut bars = Vec::new();
        for ch in line.chars() {
            if ch == '│' {
                bars.push(col_pos);
            }
            col_pos += UnicodeWidthChar::width(ch).unwrap_or(0);
        }
        if let Some(ref exp) = expected_bar_positions {
            assert_eq!(
                &bars, exp,
                "Vertical border misalignment detected on line:\n{line}\nFull table:\n{stripped}"
            );
        } else {
            expected_bar_positions = Some(bars);
        }
    }
}

/// Golden Case 3:
/// HTML 转义防 XSS 注入校验与字符级高亮校验
#[test]
fn golden_3_html_xss_prevention_and_inline_char_diff() {
    let left = DenseTable::new(vec![
        row(&["id", "<script>alert(1)</script>", "payload", "spaces"]),
        row(&["1", "safe", "version_1.0_beta", "hello world"]),
        row(&["2", "<img src=x onerror=alert(2)>", "keep", "trim"]),
    ]);
    let right = DenseTable::new(vec![
        row(&["id", "<script>alert(1)</script>", "payload", "spaces"]),
        row(&[
            "1",
            "<svg onload=alert(3)>",
            "version_2.0_beta",
            "hello  world ",
        ]),
        row(&["2", "<img src=x onerror=alert(2)>", "keep", "trim"]),
        row(&["3", "<iframe src=\"javascript:alert(4)\">", "added", "ok"]),
    ]);

    let opts = CompareOptions {
        show_unchanged_rows: true,
        ..CompareOptions::default()
    };
    let out = compare_tables(&left, &right, &opts);

    let fragment = render_html_fragment(&out.structured, &opts);
    let page = render_html_page(&out.structured, &opts);

    // Zero raw XSS tags may survive anywhere in fragment or full page
    assert!(!fragment.contains("<script>"));
    assert!(!fragment.contains("<img "));
    assert!(!fragment.contains("<svg"));
    assert!(!fragment.contains("<iframe"));
    assert!(!page.contains("<script>"));
    assert!(fragment.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(fragment.contains("&lt;img src=x onerror=alert(2)&gt;"));
    assert!(fragment.contains("&lt;iframe src=&quot;javascript:alert(4)&quot;&gt;"));

    // Also verify non-inline mode escapes modified "<svg onload=alert(3)>" as a contiguous string
    let non_inline = render_html_fragment_with_options(
        &out.structured,
        &opts,
        &HtmlOptions {
            inline_diff: false,
            ..HtmlOptions::default()
        },
    );
    assert!(non_inline.contains("&lt;svg onload=alert(3)&gt;"));

    // Character-level inline diff highlights only "1" -> "2" inside "version_1.0_beta" -> "version_2.0_beta"
    assert!(fragment.contains("version_<del>1</del><ins>2</ins>.0_beta"));

    // Whitespace-only difference visualized with '␣' (U+2423)
    assert!(fragment.contains('␣'));

    // Standalone page includes sticky header CSS
    assert!(page.contains("position: sticky"));
}
