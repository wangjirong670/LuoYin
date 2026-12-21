use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use thiserror::Error;

/// Decoded source file text along with the detected encoding label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText {
    pub text: String,
    pub encoding: &'static str,
}

/// Errors produced when decoding raw source file bytes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DecodeError {
    #[error("检测到 UTF-32 {endian} BOM，只读源解码不支持 UTF-32，请转换为 UTF-8 或 UTF-16")]
    UnsupportedUtf32 { endian: &'static str },

    #[error("检测到 UTF-16 {endian} BOM，但 BOM 后字节数为奇数 ({byte_len})，文件可能已截断")]
    OddUtf16ByteCount {
        endian: &'static str,
        byte_len: usize,
    },

    #[error("UTF-16 {endian} 解码失败：包含非法代理对或损坏字节序列")]
    InvalidUtf16 { endian: &'static str },

    #[error("检测到 UTF-8 BOM，但后续字节不是合法 UTF-8")]
    InvalidUtf8AfterBom,

    #[error("源文件疑似二进制或包含未声明编码的 NUL 字节，无法按文本解码")]
    BinaryOrNulBytes,

    #[error("无法将源文件按推测编码 {guessed_encoding} 无损解码为文本")]
    Undecodable { guessed_encoding: String },
}

/// Decode raw on-disk bytes into UTF-8 `String` without mutating disk files.
///
/// Order of precedence:
/// 1. UTF-8 BOM (`EF BB BF`) -> strict UTF-8 after stripping BOM.
/// 2. UTF-32 LE/BE BOM (`FF FE 00 00` / `00 00 FE FF`) -> explicit error (checked before UTF-16).
/// 3. UTF-16 LE/BE BOM (`FF FE` / `FE FF`) -> require even byte count after BOM.
/// 4. Fast-path strict UTF-8.
/// 5. Reject raw NUL bytes (binary guard).
/// 6. Non-UTF-8 fallback via `chardetng::EncodingDetector` + `encoding_rs` (with GB18030 fallback).
pub fn decode_source_bytes(bytes: &[u8]) -> Result<DecodedText, DecodeError> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let s = std::str::from_utf8(rest).map_err(|_| DecodeError::InvalidUtf8AfterBom)?;
        return Ok(DecodedText {
            text: s.to_string(),
            encoding: "UTF-8-BOM",
        });
    }

    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Err(DecodeError::UnsupportedUtf32 { endian: "LE" });
    }
    if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(DecodeError::UnsupportedUtf32 { endian: "BE" });
    }

    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, UTF_16LE, "LE", "UTF-16LE");
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, UTF_16BE, "BE", "UTF-16BE");
    }

    if let Ok(s) = std::str::from_utf8(bytes) {
        return Ok(DecodedText {
            text: s.to_string(),
            encoding: "UTF-8",
        });
    }

    if bytes.contains(&0) {
        return Err(DecodeError::BinaryOrNulBytes);
    }

    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let encoding = detector.guess(None, true);

    if let Some(decoded) = encoding.decode_without_bom_handling_and_without_replacement(bytes) {
        return Ok(DecodedText {
            text: decoded.into_owned(),
            encoding: encoding.name(),
        });
    }

    if encoding != encoding_rs::GB18030
        && let Some(decoded) =
            encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(bytes)
    {
        return Ok(DecodedText {
            text: decoded.into_owned(),
            encoding: encoding_rs::GB18030.name(),
        });
    }

    Err(DecodeError::Undecodable {
        guessed_encoding: encoding.name().to_string(),
    })
}

fn decode_utf16(
    rest: &[u8],
    encoding: &'static Encoding,
    endian: &'static str,
    label: &'static str,
) -> Result<DecodedText, DecodeError> {
    if !rest.len().is_multiple_of(2) {
        return Err(DecodeError::OddUtf16ByteCount {
            endian,
            byte_len: rest.len(),
        });
    }

    let decoded = encoding
        .decode_without_bom_handling_and_without_replacement(rest)
        .ok_or(DecodeError::InvalidUtf16 { endian })?;

    Ok(DecodedText {
        text: decoded.into_owned(),
        encoding: label,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_bom_utf16_gbk_and_rejects_utf32_or_binary() {
        let with_bom = [0xEF, 0xBB, 0xBF, b'h', b'i'];
        let d = decode_source_bytes(&with_bom).unwrap();
        assert_eq!(d.text, "hi");
        assert_eq!(d.encoding, "UTF-8-BOM");

        assert!(matches!(
            decode_source_bytes(&[0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00]),
            Err(DecodeError::UnsupportedUtf32 { endian: "LE" })
        ));
        assert!(matches!(
            decode_source_bytes(&[0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, 0x41]),
            Err(DecodeError::UnsupportedUtf32 { endian: "BE" })
        ));

        let utf16le = [0xFF, 0xFE, b'O', 0x00, b'K', 0x00];
        let u16 = decode_source_bytes(&utf16le).unwrap();
        assert_eq!(u16.text, "OK");
        assert_eq!(u16.encoding, "UTF-16LE");
        assert!(matches!(
            decode_source_bytes(&[0xFF, 0xFE, b'O']),
            Err(DecodeError::OddUtf16ByteCount { .. })
        ));

        let (gbk_bytes, _, _) = encoding_rs::GBK.encode("审计记录第1条");
        let gbk = decode_source_bytes(&gbk_bytes).unwrap();
        assert_eq!(gbk.text, "审计记录第1条");

        assert!(matches!(
            decode_source_bytes(&[0xFF, 0x00, 0xAA]),
            Err(DecodeError::BinaryOrNulBytes)
        ));
    }
}
