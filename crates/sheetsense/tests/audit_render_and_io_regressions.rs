//! Regression tests converted from the Codex audit Rust probes (`sheetsense-audit` & `audit_render`).

use sheetsense::{
    decode_bytes, escape_markdown_cell, pad_or_truncate_visual, read_csv_str, sniff_delimiter,
    strip_ansi_codes, AnsiOptions, CsvReadOptions, DenseTable, HtmlOptions, MoveDisplayStrategy,
    SheetSense, SheetSenseError, WorkbookData, WorkbookSheet,
};
use unicode_width::UnicodeWidthStr;

#[test]
fn p2_07_and_p2_08_bare_cr_html_compact_ansi_budget_and_workbook_banner_sanitization() {
    let a = DenseTable::new(vec![
        vec!["id".into(), "val".into()],
        vec!["1".into(), "\r".into()],
    ]);
    let mut b = a.clone();
    b.set_cell(1, 1, "");

    let diff = SheetSense::builder().diff_tables(&a, &b);
    let fragment = diff.render_html_fragment();
    assert!(
        fragment.contains("<del>\u{240d}</del>"),
        "bare CR deletion must render visible symbol `␍` inside <del>, got:\n{fragment}"
    );

    // P2-08: Compact ANSI with ultra-narrow `max_total_width = 6` must never exceed 6 visual columns!
    let shown = diff.render_ansi_with_options(&AnsiOptions {
        color: false,
        min_col_width: 1,
        max_col_width: 3,
        max_total_width: 6,
    });
    let max_line_w = shown.lines().map(UnicodeWidthStr::width).max().unwrap_or(0);
    assert!(
        max_line_w <= 6,
        "compact ANSI must respect max_total_width=6, got max={max_line_w}:\n{shown}"
    );

    // P2-08: Workbook sheet names containing tabs/newlines must be sanitized in ANSI banners!
    let workbook = WorkbookData {
        sheets: vec![WorkbookSheet {
            name: "Line\tTwo\nThree".into(),
            table: a,
        }],
    };
    let wb_ansi = SheetSense::builder()
        .diff_workbooks(None, Some(&workbook))
        .render_ansi_with_options(&AnsiOptions {
            color: false,
            ..AnsiOptions::default()
        });
    assert!(!wb_ansi.contains("Line\tTwo"));
    assert!(wb_ansi.contains("Line  Two↵Three"));
}

#[test]
fn ansi_220_grapheme_widths_and_30_boxed_configurations_hold_invariant() {
    for raw in [
        "👩\u{200d}💻x",
        "🏳️‍🌈",
        "👨‍👩‍👧‍👦",
        "e\u{301}\t中\u{7}文",
        "中文测试",
        "\u{301}a",
        "©️",
        "\u{200b}",
        "한글",
        "🇨🇳中",
    ] {
        for width in 0..22 {
            let v = pad_or_truncate_visual(raw, width);
            assert_eq!(v.width(), width, "{raw:?} -> {v:?}");
        }
    }

    let cjk_100 = "中".repeat(100);
    let samples = ["👩‍💻", "e\u{301}", cjk_100.as_str(), "a\tb\u{7}\ncd"];
    let mut flat = vec!["id".to_owned(), "text".to_owned()];
    for (i, s) in samples.iter().enumerate() {
        flat.push(i.to_string());
        flat.push((*s).to_owned());
    }
    let a = DenseTable::from_flat(2, 5, flat);
    let mut b = a.clone();
    b.set_cell(1, 1, "🧑‍🔬");
    b.set_cell(1, 2, "a\u{301}");

    let rep = SheetSense::builder()
        .show_unchanged_rows(true)
        .show_unchanged_cols(true)
        .diff_tables(&a, &b);

    for color in [true, false] {
        for w in 1..=15 {
            let out = rep.render_ansi_with_options(&AnsiOptions {
                color,
                min_col_width: 1,
                max_col_width: w,
                max_total_width: 120,
            });
            let plain = strip_ansi_codes(&out);
            let widths: Vec<usize> = plain.lines().map(UnicodeWidthStr::width).collect();
            assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{plain}");
        }
    }
}

#[test]
fn html_markdown_decode_65536_and_primary_key_validation_probe() {
    let aa = DenseTable::new(vec![
        vec!["id".into(), "html".into()],
        vec!["r".into(), "<b>old & \"</b>".into()],
    ]);
    let bb = DenseTable::new(vec![
        vec!["id".into(), "html".into()],
        vec!["r".into(), "<b>new & '</b>".into()],
    ]);
    let rr = SheetSense::builder().diff_tables(&aa, &bb);
    let page = rr.render_html_page_with_options(&HtmlOptions {
        title: "A <tag> & \"value\"".into(),
        inline_diff: true,
        ..HtmlOptions::default()
    });
    assert!(!page.contains("<b>"));
    assert!(!page.contains("<tag>"));
    assert!(page.contains("&lt;b&gt;"));
    assert!(page.contains("&lt;tag&gt;"));
    assert!(page.contains("<del>old</del>") && page.contains("<ins>new</ins>"));

    let md_esc = escape_markdown_cell("a|b\\c\\|\r\n<b>hi</b> &copy;");
    assert!(!md_esc.contains("<b>"));
    assert!(!md_esc.contains("&copy;"));
    assert!(md_esc.contains("<br>"));

    // All 65,536 2-byte inputs decode without panicking
    for x in 0u8..=255 {
        for y in 0u8..=255 {
            let _ = decode_bytes(&[x, y]);
        }
    }

    // Sniffing parity
    assert_eq!(sniff_delimiter("\n\nh1;h2\n1;2\n"), b';');
    assert_eq!(sniff_delimiter("\"\";\"\"\n1;2\n"), b';');
    assert_eq!(
        sniff_delimiter("\"a\nb;z\np;q\nx;y\",id\n\"c\nd\",r\n"),
        b','
    );
    assert_eq!(sniff_delimiter("title\na;b\nc;d\n"), b',');
    assert_eq!(sniff_delimiter("id;remark,alias;v\n1;aa,bb;2\n"), b';');
    let t_quote = read_csv_str(
        "\"h\", \"a\nb\"\n\"r\", \"c\nd\"\n",
        &CsvReadOptions::default(),
    )
    .expect("parse space-before-quote CSV");
    assert_eq!((t_quote.height(), t_quote.width()), (4, 2));

    // P1-06: Fallible `try_diff_tables` rejects missing primary key
    let err = SheetSense::builder()
        .primary_keys(["missing"])
        .ignored_columns(["id", "html"])
        .try_diff_tables(&aa, &bb)
        .expect_err("missing primary key must return InvalidConfig");
    assert!(matches!(err, SheetSenseError::InvalidConfig(_)));

    // P1-11: Unordered + SplitDeleteInsert preserves strict physical monotonicity on both sides
    let u_a = DenseTable::new(vec![vec!["id".into()], vec!["a".into()], vec!["b".into()]]);
    let u_b = DenseTable::new(vec![vec!["id".into()], vec!["b".into()], vec!["a".into()]]);
    let u_rep = SheetSense::builder()
        .ordered(false)
        .move_strategy(MoveDisplayStrategy::SplitDeleteInsert)
        .diff_tables(&u_a, &u_b);
    assert!(!u_rep.has_changes());
    let units = &u_rep.side_by_side().row_units;
    let left_coords: Vec<usize> = units.iter().filter_map(|u| u.left).collect();
    let right_coords: Vec<usize> = units.iter().filter_map(|u| u.right).collect();
    assert!(left_coords.windows(2).all(|w| w[0] < w[1]));
    assert!(right_coords.windows(2).all(|w| w[0] < w[1]));
}
