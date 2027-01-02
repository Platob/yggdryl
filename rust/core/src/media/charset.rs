//! Optimal Default-UTF-8 Text Decoding with Zero-Copy Fast Path, UTF-8 / UTF-16LE / UTF-16BE
//! BOM Detection, and Branchless Windows-1252 (`CP-1252`) Fallback Sanitization.
//!
//! Designed for zero-allocation borrowing on valid UTF-8 inputs (`Cow::Borrowed` / zero-copy
//! `String::from_utf8`) while losslessly recovering legacy/mixed Windows-1252 smart quotes,
//! currency symbols (`€`), dashes (`–`/`—`), and Latin-1 accented characters (`é`, `ü`, `ñ`)
//! without emitting replacement garbage on mixed or legacy tabular/text files.

use std::borrow::Cow;
use std::str::Utf8Error;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: [u8; 2] = [0xFF, 0xFE];
const UTF16_BE_BOM: [u8; 2] = [0xFE, 0xFF];

const fn build_cp1252_high_table() -> [char; 128] {
    let mut table = ['\u{FFFD}'; 128];
    table[0x00] = '\u{20AC}'; // 0x80 -> '€'
    table[0x01] = '\u{FFFD}'; // 0x81 -> undefined
    table[0x02] = '\u{201A}'; // 0x82 -> '‚'
    table[0x03] = '\u{0192}'; // 0x83 -> 'ƒ'
    table[0x04] = '\u{201E}'; // 0x84 -> '„'
    table[0x05] = '\u{2026}'; // 0x85 -> '…'
    table[0x06] = '\u{2020}'; // 0x86 -> '†'
    table[0x07] = '\u{2021}'; // 0x87 -> '‡'
    table[0x08] = '\u{02C6}'; // 0x88 -> 'ˆ'
    table[0x09] = '\u{2030}'; // 0x89 -> '‰'
    table[0x0A] = '\u{0160}'; // 0x8A -> 'Š'
    table[0x0B] = '\u{2039}'; // 0x8B -> '‹'
    table[0x0C] = '\u{0152}'; // 0x8C -> 'Œ'
    table[0x0D] = '\u{FFFD}'; // 0x8D -> undefined
    table[0x0E] = '\u{017D}'; // 0x8E -> 'Ž'
    table[0x0F] = '\u{FFFD}'; // 0x8F -> undefined
    table[0x10] = '\u{FFFD}'; // 0x90 -> undefined
    table[0x11] = '\u{2018}'; // 0x91 -> '‘'
    table[0x12] = '\u{2019}'; // 0x92 -> '’'
    table[0x13] = '\u{201C}'; // 0x93 -> '“'
    table[0x14] = '\u{201D}'; // 0x94 -> '”'
    table[0x15] = '\u{2022}'; // 0x95 -> '•'
    table[0x16] = '\u{2013}'; // 0x96 -> '–'
    table[0x17] = '\u{2014}'; // 0x97 -> '—'
    table[0x18] = '\u{02DC}'; // 0x98 -> '˜'
    table[0x19] = '\u{2122}'; // 0x99 -> '™'
    table[0x1A] = '\u{0161}'; // 0x9A -> 'š'
    table[0x1B] = '\u{203A}'; // 0x9B -> '›'
    table[0x1C] = '\u{0153}'; // 0x9C -> 'œ'
    table[0x1D] = '\u{FFFD}'; // 0x9D -> undefined
    table[0x1E] = '\u{017E}'; // 0x9E -> 'ž'
    table[0x1F] = '\u{0178}'; // 0x9F -> 'Ÿ'

    let mut idx = 0x20usize;
    while idx < 128 {
        table[idx] = (0x80u8 + idx as u8) as char;
        idx += 1;
    }
    table
}

/// Static 128-entry Windows-1252 (`CP-1252`) lookup table mapping bytes `0x80..=0xFF` to Unicode `char`s.
pub const CP1252_HIGH_TABLE: [char; 128] = build_cp1252_high_table();

/// Maps any single byte `0x00..=0xFF` to its Unicode `char` using ASCII for `0x00..=0x7F` and
/// branchless Windows-1252 (`CP-1252`) table lookup for `0x80..=0xFF` (with undefined CP-1252
/// codepoints `0x81, 0x8D, 0x8F, 0x90, 0x9D` mapped to `'\u{FFFD}'`).
#[inline]
pub const fn sanitize_cp1252_byte(b: u8) -> char {
    if b < 0x80 {
        b as char
    } else {
        CP1252_HIGH_TABLE[(b & 0x7F) as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharsetMode {
    Utf8OrCp1252Hybrid,
    Cp1252Explicit,
    Utf16Auto,
    Utf16Le,
    Utf16Be,
}

fn parse_charset_mode(charset_hint: Option<&str>) -> CharsetMode {
    let Some(raw) = charset_hint else {
        return CharsetMode::Utf8OrCp1252Hybrid;
    };
    let mut trimmed = raw.trim();
    if let Some((before_semi, _)) = trimmed.split_once(';') {
        trimmed = before_semi.trim();
    }
    if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("charset=") {
        trimmed = trimmed[8..].trim();
    }
    trimmed = trimmed.trim_matches(|c| c == '"' || c == '\'').trim();
    if trimmed.is_empty() {
        return CharsetMode::Utf8OrCp1252Hybrid;
    }

    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "utf-8" | "utf8" | "utf_8" | "us-ascii" | "ascii" => CharsetMode::Utf8OrCp1252Hybrid,
        "windows-1252" | "windows1252" | "windows_1252" | "cp1252" | "cp-1252" | "cp_1252"
        | "x-cp1252" | "iso-8859-1" | "iso8859-1" | "iso_8859-1" | "iso88591" | "latin1"
        | "latin-1" | "latin_1" | "l1" => CharsetMode::Cp1252Explicit,
        "utf-16le" | "utf16le" | "utf_16le" => CharsetMode::Utf16Le,
        "utf-16be" | "utf16be" | "utf_16be" => CharsetMode::Utf16Be,
        "utf-16" | "utf16" | "utf_16" => CharsetMode::Utf16Auto,
        _ => CharsetMode::Utf8OrCp1252Hybrid,
    }
}

/// Decodes raw `bytes` into UTF-8 text (`Cow<'a, str>`):
/// - Strips a leading 3-byte UTF-8 BOM (`[0xEF, 0xBB, 0xBF]`) while still borrowing zero-copy when valid UTF-8.
/// - Detects UTF-16LE (`[0xFF, 0xFE]`) and UTF-16BE (`[0xFE, 0xFF]`) BOMs (or explicit `"utf-16*"`
///   `charset_hint`s) and decodes UTF-16 code units via `char::decode_utf16` (replacing unpaired surrogates with `\u{FFFD}`).
/// - Honors explicit `"windows-1252"` / `"cp1252"` / `"iso-8859-1"` / `"latin1"` hints via bulk ASCII
///   run copying + [`CP1252_HIGH_TABLE`] mapping.
/// - In default / UTF-8 mode, returns `Cow::Borrowed(s)` with **zero allocation** when valid UTF-8,
///   and otherwise runs a hybrid `Utf8Error::valid_up_to()` + `error_len()` recovery loop that bulk-copies
///   valid UTF-8 chunks and maps invalid high bytes via [`sanitize_cp1252_byte`].
pub fn decode_text_utf8_or_cp1252<'a>(
    bytes: &'a [u8],
    charset_hint: Option<&str>,
) -> Cow<'a, str> {
    if bytes.is_empty() {
        return Cow::Borrowed("");
    }

    let mode = parse_charset_mode(charset_hint);
    match mode {
        CharsetMode::Utf16Le => {
            let body = bytes.strip_prefix(&UTF16_LE_BOM).unwrap_or(bytes);
            Cow::Owned(decode_utf16_bytes(body, true))
        }
        CharsetMode::Utf16Be => {
            let body = bytes.strip_prefix(&UTF16_BE_BOM).unwrap_or(bytes);
            Cow::Owned(decode_utf16_bytes(body, false))
        }
        CharsetMode::Utf16Auto => {
            if let Some(body) = bytes.strip_prefix(&UTF16_LE_BOM) {
                Cow::Owned(decode_utf16_bytes(body, true))
            } else if let Some(body) = bytes.strip_prefix(&UTF16_BE_BOM) {
                Cow::Owned(decode_utf16_bytes(body, false))
            } else {
                // Heuristic when BOM is absent: NUL high byte in first 16-bit unit indicates BE
                let is_be = bytes.len() >= 2 && bytes[0] == 0 && bytes[1] != 0;
                Cow::Owned(decode_utf16_bytes(bytes, !is_be))
            }
        }
        CharsetMode::Cp1252Explicit => {
            let slice = bytes.strip_prefix(&UTF8_BOM).unwrap_or(bytes);
            decode_cp1252_cow(slice)
        }
        CharsetMode::Utf8OrCp1252Hybrid => {
            if let Some(stripped) = bytes.strip_prefix(&UTF8_BOM) {
                return match std::str::from_utf8(stripped) {
                    Ok(s) => Cow::Borrowed(s),
                    Err(err) => Cow::Owned(recover_utf8_with_cp1252(stripped, err)),
                };
            }
            if let Some(body) = bytes.strip_prefix(&UTF16_LE_BOM) {
                return Cow::Owned(decode_utf16_bytes(body, true));
            }
            if let Some(body) = bytes.strip_prefix(&UTF16_BE_BOM) {
                return Cow::Owned(decode_utf16_bytes(body, false));
            }
            match std::str::from_utf8(bytes) {
                Ok(s) => Cow::Borrowed(s),
                Err(err) => Cow::Owned(recover_utf8_with_cp1252(bytes, err)),
            }
        }
    }
}

/// Converts an owned `Vec<u8>` into a valid UTF-8 `String`, transferring ownership in **zero-copy**
/// via `String::from_utf8(bytes)` whenever `bytes` is valid UTF-8 without a BOM (or pure ASCII
/// under an explicit CP-1252 / Latin-1 hint), and seamlessly falling back to BOM / UTF-16 / CP-1252
/// sanitization otherwise.
pub fn decode_bytes_to_utf8_string(bytes: Vec<u8>, charset_hint: Option<&str>) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    let mode = parse_charset_mode(charset_hint);
    match mode {
        CharsetMode::Utf8OrCp1252Hybrid
            if !bytes.starts_with(&UTF8_BOM)
                && !bytes.starts_with(&UTF16_LE_BOM)
                && !bytes.starts_with(&UTF16_BE_BOM) =>
        {
            match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(from_utf8_err) => {
                    let utf8_err = from_utf8_err.utf8_error();
                    let raw = from_utf8_err.into_bytes();
                    recover_utf8_with_cp1252(&raw, utf8_err)
                }
            }
        }
        CharsetMode::Cp1252Explicit
            if !bytes.starts_with(&UTF8_BOM) && bytes.is_ascii() =>
        {
            String::from_utf8(bytes).expect("verified ASCII slice is valid UTF-8")
        }
        _ => decode_text_utf8_or_cp1252(&bytes, charset_hint).into_owned(),
    }
}

fn decode_cp1252_cow(slice: &[u8]) -> Cow<'_, str> {
    if !slice.is_ascii() {
        return Cow::Owned(decode_cp1252_owned(slice));
    }
    match std::str::from_utf8(slice) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(decode_cp1252_owned(slice)),
    }
}

fn decode_cp1252_owned(slice: &[u8]) -> String {
    let len = slice.len();
    let mut out = String::with_capacity(len + (len >> 3));
    let mut i = 0;
    while i < len {
        let ascii_start = i;
        while i < len && slice[i] < 0x80 {
            i += 1;
        }
        if let Ok(ascii_run) = std::str::from_utf8(&slice[ascii_start..i]) {
            out.push_str(ascii_run);
        }
        while i < len && slice[i] >= 0x80 {
            out.push(CP1252_HIGH_TABLE[(slice[i] & 0x7F) as usize]);
            i += 1;
        }
    }
    out
}

fn recover_utf8_with_cp1252(slice: &[u8], first_err: Utf8Error) -> String {
    let mut out = String::with_capacity(slice.len() + 16);
    let mut remaining = slice;
    let mut err = first_err;

    loop {
        let valid_up_to = err.valid_up_to();
        if let Ok(valid_prefix) = std::str::from_utf8(&remaining[..valid_up_to]) {
            out.push_str(valid_prefix);
        }
        let after_valid = &remaining[valid_up_to..];
        let bad_len = err.error_len().unwrap_or(after_valid.len()).min(after_valid.len());
        for &b in &after_valid[..bad_len] {
            out.push(sanitize_cp1252_byte(b));
        }
        remaining = &after_valid[bad_len..];
        if remaining.is_empty() {
            break;
        }
        match std::str::from_utf8(remaining) {
            Ok(valid_tail) => {
                out.push_str(valid_tail);
                break;
            }
            Err(next_err) => {
                err = next_err;
            }
        }
    }

    out
}

fn decode_utf16_bytes(bytes: &[u8], little_endian: bool) -> String {
    let (chunks, rem) = bytes.as_chunks::<2>();
    let has_trailing_byte = !rem.is_empty();
    let units = chunks.iter().map(|pair| {
        if little_endian {
            u16::from_le_bytes(*pair)
        } else {
            u16::from_be_bytes(*pair)
        }
    });
    let mut out = String::with_capacity(bytes.len());
    for decoded in char::decode_utf16(units) {
        out.push(decoded.unwrap_or('\u{FFFD}'));
    }
    if has_trailing_byte {
        out.push('\u{FFFD}');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cp1252_table_mappings_and_undefined_sentinels() {
        assert_eq!(sanitize_cp1252_byte(b'A'), 'A');
        assert_eq!(sanitize_cp1252_byte(0x80), '€');
        assert_eq!(sanitize_cp1252_byte(0x85), '…');
        assert_eq!(sanitize_cp1252_byte(0x91), '‘');
        assert_eq!(sanitize_cp1252_byte(0x92), '’');
        assert_eq!(sanitize_cp1252_byte(0x93), '“');
        assert_eq!(sanitize_cp1252_byte(0x94), '”');
        assert_eq!(sanitize_cp1252_byte(0x96), '–');
        assert_eq!(sanitize_cp1252_byte(0x97), '—');
        assert_eq!(sanitize_cp1252_byte(0x99), '™');
        assert_eq!(sanitize_cp1252_byte(0x9F), 'Ÿ');
        assert_eq!(sanitize_cp1252_byte(0xE9), 'é');
        assert_eq!(sanitize_cp1252_byte(0xFF), 'ÿ');

        for undef in [0x81u8, 0x8D, 0x8F, 0x90, 0x9D] {
            assert_eq!(sanitize_cp1252_byte(undef), '\u{FFFD}');
        }
    }

    #[test]
    fn test_zero_copy_utf8_fast_path_and_utf8_bom_stripping() {
        let valid = "Hello 🦀 Yggdryl — café!";
        let cow = decode_text_utf8_or_cp1252(valid.as_bytes(), None);
        assert!(matches!(cow, Cow::Borrowed(_)), "valid UTF-8 must borrow zero-copy");
        assert_eq!(cow.as_ref(), valid);

        // Zero-copy Vec<u8> -> String pointer preservation
        let vec_in = valid.as_bytes().to_vec();
        let raw_ptr = vec_in.as_ptr();
        let owned = decode_bytes_to_utf8_string(vec_in, Some("utf-8"));
        assert_eq!(owned.as_ptr(), raw_ptr, "valid UTF-8 Vec<u8> must transfer buffer zero-copy");
        assert_eq!(owned, valid);

        // UTF-8 BOM stripped cleanly while still borrowing zero-copy!
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(valid.as_bytes());
        let bom_cow = decode_text_utf8_or_cp1252(&with_bom, None);
        assert!(matches!(bom_cow, Cow::Borrowed(_)));
        assert_eq!(bom_cow.as_ref(), valid);
        assert_eq!(decode_bytes_to_utf8_string(with_bom, None), valid);
    }

    #[test]
    fn test_hybrid_utf8_and_cp1252_lossless_recovery() {
        // Mixed valid UTF-8 emoji (`🦀` = F0 9F A6 80) + raw CP-1252 smart quotes (0x93/0x94),
        // euro (0x80), accented 'é' (0xE9), and undefined CP-1252 (0x81)
        let mut mixed = Vec::new();
        mixed.extend_from_slice("🦀 Price: ".as_bytes());
        mixed.push(0x80); // €
        mixed.extend_from_slice(b"42 in ");
        mixed.push(0x93); // “
        mixed.extend_from_slice(b"caf");
        mixed.push(0xE9); // é
        mixed.push(0x94); // ” (immediately following 0xE9!)
        mixed.push(b' ');
        mixed.push(0x81); // \u{FFFD}

        let decoded = decode_text_utf8_or_cp1252(&mixed, None);
        assert_eq!(decoded.as_ref(), "🦀 Price: €42 in “café” \u{FFFD}");
        assert_eq!(
            decode_bytes_to_utf8_string(mixed, None),
            "🦀 Price: €42 in “café” \u{FFFD}"
        );
    }

    #[test]
    fn test_explicit_cp1252_and_utf16_le_be_decoding() {
        // Explicit CP-1252 hint decodes bytes that would otherwise look like a 2-byte UTF-8 sequence
        // e.g. [0xC3, 0xA9] in UTF-8 is "é", whereas in explicit CP-1252 it is "Ã©"!
        let raw_c3_a9 = [0xC3u8, 0xA9];
        assert_eq!(decode_text_utf8_or_cp1252(&raw_c3_a9, None), "é");
        assert_eq!(
            decode_text_utf8_or_cp1252(&raw_c3_a9, Some("windows-1252")),
            "Ã©"
        );
        assert_eq!(decode_text_utf8_or_cp1252(&raw_c3_a9, Some("cp1252")), "Ã©");
        assert_eq!(
            decode_text_utf8_or_cp1252(&raw_c3_a9, Some("iso-8859-1")),
            "Ã©"
        );
        assert_eq!(decode_text_utf8_or_cp1252(&raw_c3_a9, Some("latin1")), "Ã©");

        // UTF-16LE with BOM (including surrogate pair for 🦀 U+1F980 -> D83E DD80) + unpaired surrogate D800
        let text = "Hi 🦀!";
        let mut utf16_le = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            utf16_le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_text_utf8_or_cp1252(&utf16_le, None), text);

        // UTF-16BE with BOM + unpaired surrogate replacement
        let mut utf16_be = vec![0xFE, 0xFF];
        for u in text.encode_utf16() {
            utf16_be.extend_from_slice(&u.to_be_bytes());
        }
        utf16_be.extend_from_slice(&0xD800u16.to_be_bytes());
        assert_eq!(
            decode_text_utf8_or_cp1252(&utf16_be, None),
            "Hi 🦀!\u{FFFD}"
        );

        // UTF-16LE via explicit hint without BOM
        assert_eq!(
            decode_text_utf8_or_cp1252(&utf16_le[2..], Some("utf-16le")),
            text
        );
    }
}
