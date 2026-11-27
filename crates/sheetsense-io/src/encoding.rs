use std::borrow::Cow;
use std::str::FromStr;

use crate::error::IoError;

/// Character encoding detected when decoding raw byte streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetectedEncoding {
    /// Valid UTF-8 without a byte-order mark.
    Utf8,
    /// UTF-8 prefixed with the 3-byte BOM (`0xEF, 0xBB, 0xBF`).
    Utf8Bom,
    /// UTF-16 Little-Endian prefixed with the 2-byte BOM (`0xFF, 0xFE`) or explicitly requested.
    Utf16Le,
    /// UTF-16 Big-Endian prefixed with the 2-byte BOM (`0xFE, 0xFF`) or explicitly requested.
    Utf16Be,
    /// GB18030 fallback encoding (a full superset of GBK and GB2312).
    Gb18030,
}

/// Requested character encoding policy for CSV / TSV byte decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TextEncoding {
    /// Automatic detection: BOM inspection -> strict UTF-8 -> GB18030 fallback.
    #[default]
    Auto,
    /// UTF-8 (strips optional UTF-8 BOM if present).
    Utf8,
    /// UTF-16 Little-Endian (strips optional `FF FE` BOM if present).
    Utf16Le,
    /// UTF-16 Big-Endian (strips optional `FE FF` BOM if present).
    Utf16Be,
    /// GB18030 / GBK / GB2312 Chinese encoding.
    Gb18030,
}

impl FromStr for TextEncoding {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let norm = s.trim().to_ascii_lowercase();
        match norm.as_str() {
            "auto" => Ok(Self::Auto),
            "utf-8" | "utf8" => Ok(Self::Utf8),
            "utf-16le" | "utf16le" | "utf-16" | "utf16" => Ok(Self::Utf16Le),
            "utf-16be" | "utf16be" => Ok(Self::Utf16Be),
            "gb18030" | "gbk" | "gb2312" => Ok(Self::Gb18030),
            _ => Err(format!(
                "unsupported encoding `{s}` (expected auto, utf-8, utf-16le, utf-16be, or gb18030/gbk)"
            )),
        }
    }
}

/// Detailed result of decoding a raw byte buffer, including replacement/truncation diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeOutcome<'a> {
    /// Decoded UTF-8 text (zero-copy borrowed when input is already valid UTF-8).
    pub text: Cow<'a, str>,
    /// Resolved character encoding.
    pub encoding: DetectedEncoding,
    /// `true` if malformed byte sequences or trailing odd UTF-16 bytes required U+FFFD replacement.
    pub had_errors: bool,
}

/// Decodes raw bytes with automatic encoding detection while reporting `had_errors` whenever
/// replacement characters or odd trailing UTF-16 bytes were encountered.
pub fn decode_bytes_checked(bytes: &[u8]) -> DecodeOutcome<'_> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(rest) {
            return DecodeOutcome {
                text: Cow::Borrowed(s),
                encoding: DetectedEncoding::Utf8Bom,
                had_errors: false,
            };
        }
        let (text, had_errors) = encoding_rs::UTF_8.decode_without_bom_handling(rest);
        return DecodeOutcome {
            text,
            encoding: DetectedEncoding::Utf8Bom,
            had_errors,
        };
    }

    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let odd_len = (rest.len() & 1) != 0;
        let (text, had_errors) = encoding_rs::UTF_16LE.decode_without_bom_handling(rest);
        return DecodeOutcome {
            text,
            encoding: DetectedEncoding::Utf16Le,
            had_errors: had_errors || odd_len,
        };
    }

    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let odd_len = (rest.len() & 1) != 0;
        let (text, had_errors) = encoding_rs::UTF_16BE.decode_without_bom_handling(rest);
        return DecodeOutcome {
            text,
            encoding: DetectedEncoding::Utf16Be,
            had_errors: had_errors || odd_len,
        };
    }

    if let Ok(s) = std::str::from_utf8(bytes) {
        return DecodeOutcome {
            text: Cow::Borrowed(s),
            encoding: DetectedEncoding::Utf8,
            had_errors: false,
        };
    }

    let (text, had_errors) = encoding_rs::GB18030.decode_without_bom_handling(bytes);
    DecodeOutcome {
        text,
        encoding: DetectedEncoding::Gb18030,
        had_errors,
    }
}

/// Decodes raw bytes according to `requested` [`TextEncoding`], optionally rejecting malformed
/// byte sequences or truncated UTF-16 code units when `strict` is `true`.
pub fn decode_bytes_with_encoding(
    bytes: &[u8],
    requested: TextEncoding,
    strict: bool,
) -> Result<DecodeOutcome<'_>, IoError> {
    let outcome = match requested {
        TextEncoding::Auto => decode_bytes_checked(bytes),
        TextEncoding::Utf8 => {
            if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
                match std::str::from_utf8(rest) {
                    Ok(s) => DecodeOutcome {
                        text: Cow::Borrowed(s),
                        encoding: DetectedEncoding::Utf8Bom,
                        had_errors: false,
                    },
                    Err(_) => {
                        let (text, _) = encoding_rs::UTF_8.decode_without_bom_handling(rest);
                        DecodeOutcome {
                            text,
                            encoding: DetectedEncoding::Utf8Bom,
                            had_errors: true,
                        }
                    }
                }
            } else {
                match std::str::from_utf8(bytes) {
                    Ok(s) => DecodeOutcome {
                        text: Cow::Borrowed(s),
                        encoding: DetectedEncoding::Utf8,
                        had_errors: false,
                    },
                    Err(_) => {
                        let (text, _) = encoding_rs::UTF_8.decode_without_bom_handling(bytes);
                        DecodeOutcome {
                            text,
                            encoding: DetectedEncoding::Utf8,
                            had_errors: true,
                        }
                    }
                }
            }
        }
        TextEncoding::Utf16Le => {
            let rest = bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(bytes);
            let odd_len = (rest.len() & 1) != 0;
            let (text, had_errors) = encoding_rs::UTF_16LE.decode_without_bom_handling(rest);
            DecodeOutcome {
                text,
                encoding: DetectedEncoding::Utf16Le,
                had_errors: had_errors || odd_len,
            }
        }
        TextEncoding::Utf16Be => {
            let rest = bytes.strip_prefix(&[0xFE, 0xFF]).unwrap_or(bytes);
            let odd_len = (rest.len() & 1) != 0;
            let (text, had_errors) = encoding_rs::UTF_16BE.decode_without_bom_handling(rest);
            DecodeOutcome {
                text,
                encoding: DetectedEncoding::Utf16Be,
                had_errors: had_errors || odd_len,
            }
        }
        TextEncoding::Gb18030 => {
            let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let (text, had_errors) = encoding_rs::GB18030.decode_without_bom_handling(rest);
            DecodeOutcome {
                text,
                encoding: DetectedEncoding::Gb18030,
                had_errors,
            }
        }
    };

    if strict && outcome.had_errors {
        let enc_label = match outcome.encoding {
            DetectedEncoding::Utf8 => "UTF-8",
            DetectedEncoding::Utf8Bom => "UTF-8-BOM",
            DetectedEncoding::Utf16Le => "UTF-16LE",
            DetectedEncoding::Utf16Be => "UTF-16BE",
            DetectedEncoding::Gb18030 => "GB18030",
        };
        return Err(IoError::EncodingError {
            encoding: enc_label.to_string(),
            detail: "input contains invalid or truncated byte sequences".to_string(),
        });
    }

    Ok(outcome)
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
    let out = decode_bytes_checked(bytes);
    (out.text, out.encoding)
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

        // UTF-8 BOM followed by an invalid UTF-8 byte falls back to replacement decoding in permissive mode,
        // and returns `Err` when `strict` is enabled.
        let malformed = [0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b'];
        let checked = decode_bytes_checked(&malformed);
        assert_eq!(checked.encoding, DetectedEncoding::Utf8Bom);
        assert!(checked.had_errors);
        assert!(checked.text.contains('\u{FFFD}'));
        assert!(decode_bytes_with_encoding(&malformed, TextEncoding::Auto, true).is_err());
    }

    #[test]
    fn test_decode_utf16_le_be_and_odd_trailing_byte_strict() {
        let expected = "编号,名称\n1,铁剑\n";
        let mut le_bytes = vec![0xFF, 0xFE];
        for unit in expected.encode_utf16() {
            le_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let (text, enc) = decode_bytes(&le_bytes);
        assert_eq!(enc, DetectedEncoding::Utf16Le);
        assert_eq!(text, expected);

        // Odd trailing byte on UTF-16LE marks `had_errors = true` and fails in `strict` mode!
        let mut odd_le = le_bytes.clone();
        odd_le.push(0x61);
        let odd_out = decode_bytes_checked(&odd_le);
        assert!(odd_out.had_errors);
        assert!(decode_bytes_with_encoding(&odd_le, TextEncoding::Auto, true).is_err());

        let mut be_bytes = vec![0xFE, 0xFF];
        for unit in expected.encode_utf16() {
            be_bytes.extend_from_slice(&unit.to_be_bytes());
        }
        let (text_be, enc_be) = decode_bytes(&be_bytes);
        assert_eq!(enc_be, DetectedEncoding::Utf16Be);
        assert_eq!(text_be, expected);
    }

    #[test]
    fn test_decode_gb18030_gbk_chinese_text_and_explicit_utf8_rejection() {
        let expected = "编号,名称,备注\n1,铁剑,锋利\n";
        let encoded = encoding_rs::GB18030.encode(expected).0;
        assert!(std::str::from_utf8(&encoded).is_err());

        let (text, enc) = decode_bytes(&encoded);
        assert_eq!(enc, DetectedEncoding::Gb18030);
        assert_eq!(text, expected);

        // Explicit UTF-8 + strict rejects GBK bytes cleanly.
        assert!(decode_bytes_with_encoding(&encoded, TextEncoding::Utf8, true).is_err());
        // Explicit GB18030 + strict succeeds cleanly.
        let gb_strict = decode_bytes_with_encoding(&encoded, TextEncoding::Gb18030, true)
            .expect("valid GBK under strict GB18030");
        assert_eq!(gb_strict.text, expected);
        assert!(!gb_strict.had_errors);
    }
}
