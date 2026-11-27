//! Stage 2 Golden Test Matrix for `sheetsense-io` (Spec Section 7).

use sheetsense_io::{decode_bytes, read_csv_bytes, read_excel_bytes, DetectedEncoding};

/// Golden Case 1:
/// GBK 编码中文 CSV 自动无损解析
#[test]
fn golden_1_gbk_chinese_csv_lossless_auto_decode() {
    let original = "id,装备名称,品质,描述\r\n1001,轩辕剑,传说,\"上古神器，攻击+999\"\r\n1002,铁盾,普通,基础防御护具\r\n";
    let (gbk_cow, _, had_unmappable) = encoding_rs::GB18030.encode(original);
    assert!(!had_unmappable);
    let gbk_bytes = gbk_cow.as_ref();

    // Ensure raw bytes are NOT valid UTF-8 so GB18030 fallback is genuinely exercised
    assert!(std::str::from_utf8(gbk_bytes).is_err());
    let (_, enc) = decode_bytes(gbk_bytes);
    assert_eq!(enc, DetectedEncoding::Gb18030);

    let table = read_csv_bytes(gbk_bytes).expect("GBK CSV should parse cleanly");
    assert_eq!(table.width(), 4);
    assert_eq!(table.height(), 3);
    assert_eq!(table.cell(1, 0), Some("装备名称"));
    assert_eq!(table.cell(1, 1), Some("轩辕剑"));
    assert_eq!(table.cell(3, 1), Some("上古神器，攻击+999"));
    assert_eq!(table.cell(2, 2), Some("普通"));
}

/// Golden Case 2:
/// 首行 2 列、数据行 5 列的锯齿 CSV 不丢列
#[test]
fn golden_2_jagged_csv_two_col_header_five_col_data_preserves_all_columns() {
    let jagged_csv = b"id,name\n1,Alice,extra_1,extra_2,extra_3\n2,Bob,only_one\n";
    let table = read_csv_bytes(jagged_csv).expect("Jagged CSV must not error or drop columns");

    assert_eq!(table.width(), 5);
    assert_eq!(table.height(), 3);

    // Header row padded safely with empty strings for cols 2..5
    assert_eq!(table.cell(0, 0), Some("id"));
    assert_eq!(table.cell(1, 0), Some("name"));
    assert_eq!(table.cell(2, 0), Some(""));
    assert_eq!(table.cell(4, 0), Some(""));

    // 5-column data row preserved completely
    assert_eq!(table.cell(2, 1), Some("extra_1"));
    assert_eq!(table.cell(3, 1), Some("extra_2"));
    assert_eq!(table.cell(4, 1), Some("extra_3"));

    // 3-column data row padded safely for cols 3..5
    assert_eq!(table.cell(2, 2), Some("only_one"));
    assert_eq!(table.cell(3, 2), Some(""));
    assert_eq!(table.cell(4, 2), Some(""));
    assert_eq!(table.cell(5, 2), None);
}

/// Golden Case 3:
/// 损坏的 `.xlsx/.xls` 字节流优雅返回 `Err` 不 panic
#[test]
fn golden_3_corrupted_xlsx_and_xls_bytes_return_err_without_panic() {
    let malformed_inputs: &[&[u8]] = &[
        b"",
        b"not an excel file at all",
        // Truncated ZIP local file header (.xlsx signature PK\x03\x04)
        b"PK\x03\x04\x14\x00\x00\x00\x08\x00corrupted_payload",
        // Truncated OLE2 CFB header (.xls signature D0 CF 11 E0 A1 B1 1A E1)
        b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1\x00\x01\x02\x03truncated_ole",
        &[0xFF; 256],
    ];

    for (idx, bad_bytes) in malformed_inputs.iter().enumerate() {
        let res = read_excel_bytes(bad_bytes);
        assert!(
            res.is_err(),
            "Malformed Excel input #{idx} should return Err, got Ok"
        );
    }

    // Also verify valid generated .xlsx truncated in half returns Err gracefully
    let mut wb = rust_xlsxwriter::Workbook::new();
    let ws = wb.add_worksheet();
    ws.write_string(0, 0, "id").expect("write_string");
    ws.write_number(1, 0, 0.0).expect("write_number");
    let valid_bytes = wb.save_to_buffer().expect("save_to_buffer");

    let ok_wb = read_excel_bytes(&valid_bytes).expect("Valid xlsx buffer should parse");
    let sheet = ok_wb.sheet("Sheet1").expect("Sheet1 present");
    assert_eq!(sheet.cell(0, 0), Some("id"));
    // Verify numeric 0 is "0" and NOT empty ""
    assert_eq!(sheet.cell(0, 1), Some("0"));

    let truncated = &valid_bytes[..valid_bytes.len() / 2];
    assert!(read_excel_bytes(truncated).is_err());
}
