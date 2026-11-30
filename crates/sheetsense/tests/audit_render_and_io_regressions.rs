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

#[test]
fn r3_01_02_03_ole2_guards_headerless_daff_projection_and_bidi_sanitization() {
    use sheetsense::{read_excel_bytes, read_excel_bytes_with_options, ExcelReadOptions, IoError};

    // 1. R3-01 Path A: 1,536-byte OLE2 `.xls` with zero-length EOF sector self-cycle (`fats[2] = 2`)
    let mut eof_hang = vec![0u8; 3 * 512];
    eof_hang[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    eof_hang[24..26].copy_from_slice(&0x003Eu16.to_le_bytes());
    eof_hang[26..28].copy_from_slice(&0x0003u16.to_le_bytes());
    eof_hang[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
    eof_hang[30..32].copy_from_slice(&0x0009u16.to_le_bytes());
    eof_hang[32..34].copy_from_slice(&0x0006u16.to_le_bytes());
    eof_hang[44..48].copy_from_slice(&1u32.to_le_bytes());
    eof_hang[48..52].copy_from_slice(&2u32.to_le_bytes());
    eof_hang[60..64].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    eof_hang[68..72].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    eof_hang[76..80].copy_from_slice(&0u32.to_le_bytes());
    for off in (80..512).step_by(4) {
        eof_hang[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    }
    for i in 0..128usize {
        let val: u32 = match i {
            0 => 0xFFFF_FFFD,
            2 => 2,
            _ => 0xFFFF_FFFF,
        };
        eof_hang[512 + i * 4..512 + i * 4 + 4].copy_from_slice(&val.to_le_bytes());
    }
    assert!(matches!(
        read_excel_bytes(&eof_hang),
        Err(IoError::InvalidExcel(_))
    ));

    // 2. R3-01 Path B: OLE2 `.xls` with `wb_dir.len = 4096` and `dirs[0]` Root Ministream 2GiB cycle
    let mut mini_bomb = vec![0u8; 12 * 512];
    mini_bomb[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    mini_bomb[24..26].copy_from_slice(&0x003Eu16.to_le_bytes());
    mini_bomb[26..28].copy_from_slice(&0x0003u16.to_le_bytes());
    mini_bomb[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
    mini_bomb[30..32].copy_from_slice(&0x0009u16.to_le_bytes());
    mini_bomb[32..34].copy_from_slice(&0x0006u16.to_le_bytes());
    mini_bomb[44..48].copy_from_slice(&1u32.to_le_bytes());
    mini_bomb[48..52].copy_from_slice(&1u32.to_le_bytes());
    mini_bomb[56..60].copy_from_slice(&4096u32.to_le_bytes());
    mini_bomb[60..64].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    mini_bomb[64..68].copy_from_slice(&1u32.to_le_bytes());
    mini_bomb[68..72].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    mini_bomb[76..80].copy_from_slice(&0u32.to_le_bytes());
    for off in (80..512).step_by(4) {
        mini_bomb[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    }
    for i in 0..128usize {
        let val: u32 = match i {
            0 => 0xFFFF_FFFD,
            1 | 10 => 0xFFFF_FFFE,
            2 => 2,
            3..=9 => (i + 1) as u32,
            _ => 0xFFFF_FFFF,
        };
        mini_bomb[512 + i * 4..512 + i * 4 + 4].copy_from_slice(&val.to_le_bytes());
    }
    let dir_base = 2 * 512;
    for (i, u) in "Root Entry\0".encode_utf16().enumerate() {
        mini_bomb[dir_base + i * 2..dir_base + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
    }
    mini_bomb[dir_base + 64..dir_base + 66].copy_from_slice(&22u16.to_le_bytes());
    mini_bomb[dir_base + 66] = 5;
    mini_bomb[dir_base + 116..dir_base + 120].copy_from_slice(&2u32.to_le_bytes());
    mini_bomb[dir_base + 120..dir_base + 124].copy_from_slice(&2_000_000_000u32.to_le_bytes());
    let e1 = dir_base + 128;
    for (i, u) in "Workbook\0".encode_utf16().enumerate() {
        mini_bomb[e1 + i * 2..e1 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
    }
    mini_bomb[e1 + 64..e1 + 66].copy_from_slice(&18u16.to_le_bytes());
    mini_bomb[e1 + 66] = 2;
    mini_bomb[e1 + 116..e1 + 120].copy_from_slice(&3u32.to_le_bytes());
    mini_bomb[e1 + 120..e1 + 124].copy_from_slice(&4096u32.to_le_bytes());

    assert!(matches!(
        read_excel_bytes_with_options(
            &mini_bomb,
            &ExcelReadOptions {
                max_bytes: 1024,
                ..ExcelReadOptions::default()
            }
        ),
        Err(IoError::ResourceLimitExceeded { .. })
    ));

    // 3. R3-02: Headerless numeric matrix & one-sided empty CSV emit `!` + `@@` (never bogus single-col `@:@`)
    let num_diff = SheetSense::builder()
        .diff_csv_bytes(b"10,20,30\n40,50,60\n", b"10,20,35\n40,55,60\n")
        .expect("numeric matrix diff")
        .render_highlighter_csv()
        .expect("render csv");
    assert!(!num_diff.starts_with("@:@"));
    assert!(num_diff.contains("@@,10,20,35"));

    let added_csv = SheetSense::builder()
        .diff_csv_bytes(b"", b"id,v\n1,a\n2,b\n")
        .expect("empty -> populated diff")
        .render_highlighter_csv()
        .expect("render csv");
    assert_eq!(
        added_csv.replace("\r\n", "\n"),
        "!,+++,+++\n@@,id,v\n+++,1,a\n+++,2,b\n"
    );

    // 4. R3-03: Standalone HTML `<title>`, HTML cells, and Markdown cells neutralize Bidi RLO & C0/C1
    let bidi_old = DenseTable::new(vec![
        vec!["id".into(), "user".into()],
        vec!["1".into(), "alice".into()],
    ]);
    let bidi_new = DenseTable::new(vec![
        vec!["id".into(), "user".into()],
        vec!["1".into(), "mallory\u{202E}ecila\x1b]52;c;X\x07".into()],
    ]);
    let bidi_rep = SheetSense::builder().diff_tables(&bidi_old, &bidi_new);
    let bidi_html = bidi_rep.render_html_page_with_options(&HtmlOptions {
        title: "Title\x1b[31m\u{009b}32m\u{202E}exe".into(),
        inline_diff: true,
        visualize_whitespace: true,
    });
    assert!(!bidi_html.contains('\x1b'));
    assert!(!bidi_html.contains('\x07'));
    assert!(!bidi_html.contains('\u{009b}'));
    assert!(!bidi_html.contains('\u{202E}'));
    assert!(bidi_html.contains("[U+202E]"));

    let bidi_md = bidi_rep.render_markdown();
    assert!(!bidi_md.contains('\x1b'));
    assert!(!bidi_md.contains('\u{202E}'));
    assert!(bidi_md.contains("[U+202E]"));
}
