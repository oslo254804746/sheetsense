use std::borrow::Cow;

/// Character encoding detected when decoding raw byte streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetectedEncoding {
    /// Valid UTF-8 without a byte-order mark.
    Utf8,
    /// UTF-8 prefixed with the 3-byte BOM (`0xEF, 0xBB, 0xBF`).
    Utf8Bom,
    /// UTF-16 Little-Endian prefixed with the 2-byte BOM (`0xFF, 0xFE`).
    Utf16Le,
    /// UTF-16 Big-Endian prefixed with the 2-byte BOM (`0xFE, 0xFF`).
    Utf16Be,
    /// GB18030 fallback encoding (a full superset of GBK and GB2312).
    Gb18030,
}

/// Decodes raw CSV/TSV bytes into UTF-8 text using BOM inspection, strict UTF-8 validation,
/// and lossless GB18030 (GBK/GB2312) fallback.
///
/// Detection order (SheetSense Spec Section 5.4):
/// 1. UTF-8 BOM (`EF BB BF`) -> strips the 3-byte BOM; borrows directly if valid UTF-8,
///    otherwise decodes via `encoding_rs::UTF_8`.
/// 2. UTF-16 LE BOM (`FF FE`) -> strips the 2-byte BOM and decodes via `encoding_rs::UTF_16LE`.
/// 3. UTF-16 BE BOM (`FE FF`) -> strips the 2-byte BOM and decodes via `encoding_rs::UTF_16BE`.
/// 4. Strict `std::str::from_utf8` -> zero-copy `Cow::Borrowed` as `DetectedEncoding::Utf8`.
/// 5. Fallback -> decodes via `encoding_rs::GB18030` as `DetectedEncoding::Gb18030`.
pub fn decode_bytes(bytes: &[u8]) -> (Cow<'_, str>, DetectedEncoding) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(rest) {
            return (Cow::Borrowed(s), DetectedEncoding::Utf8Bom);
        }
        return (
            encoding_rs::UTF_8.decode_without_bom_handling(rest).0,
            DetectedEncoding::Utf8Bom,
        );
    }

    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return (
            encoding_rs::UTF_16LE.decode_without_bom_handling(rest).0,
            DetectedEncoding::Utf16Le,
        );
    }

    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return (
            encoding_rs::UTF_16BE.decode_without_bom_handling(rest).0,
            DetectedEncoding::Utf16Be,
        );
    }

    if let Ok(s) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(s), DetectedEncoding::Utf8);
    }

    (
        encoding_rs::GB18030.decode_without_bom_handling(bytes).0,
        DetectedEncoding::Gb18030,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_empty_and_plain_utf8_borrows_zero_copy() {
        let (empty_text, empty_enc) = decode_bytes(b"");
        assert_eq!(empty_enc, DetectedEncoding::Utf8);
        assert_eq!(empty_text, "");
        assert!(matches!(empty_text, Cow::Borrowed(_)));

        let sample = "编号,名称,备注\n1,铁剑,锋利\n";
        let (text, enc) = decode_bytes(sample.as_bytes());
        assert_eq!(enc, DetectedEncoding::Utf8);
        assert_eq!(text, sample);
        assert!(matches!(text, Cow::Borrowed(_)));
    }

    #[test]
    fn test_decode_utf8_bom_valid_and_lossy() {
        let payload = "id,name\n1,Sword\n";
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(payload.as_bytes());

        let (text, enc) = decode_bytes(&bytes);
        assert_eq!(enc, DetectedEncoding::Utf8Bom);
        assert_eq!(text, payload);
        assert!(matches!(text, Cow::Borrowed(_)));

        // UTF-8 BOM followed by an invalid UTF-8 byte falls back to replacement decoding.
        let malformed = [0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b'];
        let (lossy_text, lossy_enc) = decode_bytes(&malformed);
        assert_eq!(lossy_enc, DetectedEncoding::Utf8Bom);
        assert!(lossy_text.starts_with('a'));
        assert!(lossy_text.ends_with('b'));
        assert!(lossy_text.contains('\u{FFFD}'));
    }

    #[test]
    fn test_decode_utf16_le_bom() {
        let expected = "编号,名称\n1,铁剑\n";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in expected.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }

        let (text, enc) = decode_bytes(&bytes);
        assert_eq!(enc, DetectedEncoding::Utf16Le);
        assert_eq!(text, expected);
    }

    #[test]
    fn test_decode_utf16_be_bom() {
        let expected = "编号,名称\n1,精钢盾\n";
        let mut bytes = vec![0xFE, 0xFF];
        for unit in expected.encode_utf16() {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }

        let (text, enc) = decode_bytes(&bytes);
        assert_eq!(enc, DetectedEncoding::Utf16Be);
        assert_eq!(text, expected);
    }

    #[test]
    fn test_decode_gb18030_gbk_chinese_text() {
        let expected = "编号,名称,备注\n1,铁剑,锋利\n";
        let encoded = encoding_rs::GB18030.encode(expected).0;
        // Verify the encoded GBK bytes are indeed not valid UTF-8.
        assert!(std::str::from_utf8(&encoded).is_err());

        let (text, enc) = decode_bytes(&encoded);
        assert_eq!(enc, DetectedEncoding::Gb18030);
        assert_eq!(text, expected);
    }
}
