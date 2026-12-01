//! Character sets: the ANSI code page (Windows-1252), UTF-16 and UTF-8.

/// The ANSI and OEM code page the runtime reports.
pub const ANSI_CODE_PAGE: u32 = 1252;
pub const OEM_CODE_PAGE: u32 = 437;
pub const CP_ACP: u32 = 0;
pub const CP_OEMCP: u32 = 1;
pub const CP_MACCP: u32 = 2;
pub const CP_THREAD_ACP: u32 = 3;
pub const CP_UTF7: u32 = 65000;
pub const CP_UTF8: u32 = 65001;

/// Unicode values of Windows-1252 bytes 0x80..=0x9F (0 where undefined;
/// Windows maps those to the same C1 control code point).
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

pub fn cp1252_to_unicode(byte: u8) -> u16 {
    match byte {
        0x80..=0x9F => CP1252_HIGH[(byte - 0x80) as usize],
        _ => u16::from(byte),
    }
}

pub fn unicode_to_cp1252(unit: u16) -> Option<u8> {
    match unit {
        0..=0x7F | 0xA0..=0xFF => Some(unit as u8),
        _ => CP1252_HIGH.iter().position(|&u| u == unit).map(|i| 0x80 + i as u8),
    }
}

/// Whether `code_page` is one the runtime converts.
pub fn is_supported_code_page(code_page: u32) -> bool {
    matches!(code_page, CP_ACP | CP_OEMCP | CP_THREAD_ACP | ANSI_CODE_PAGE | OEM_CODE_PAGE | CP_UTF8 | 20127 | 28591)
}

/// Decodes bytes in `code_page` to UTF-16. The OEM code page is treated as
/// the ANSI one: the game only passes ASCII through it.
pub fn decode(code_page: u32, bytes: &[u8]) -> Vec<u16> {
    match code_page {
        CP_UTF8 => String::from_utf8_lossy(bytes).encode_utf16().collect(),
        28591 => bytes.iter().map(|&b| u16::from(b)).collect(),
        _ => bytes.iter().map(|&b| cp1252_to_unicode(b)).collect(),
    }
}

/// Encodes UTF-16 to `code_page`; returns the bytes and whether a default
/// character had to be used.
pub fn encode(code_page: u32, units: &[u16], default: u8) -> (Vec<u8>, bool) {
    match code_page {
        CP_UTF8 => (String::from_utf16_lossy(units).into_bytes(), false),
        _ => {
            let mut used_default = false;
            let bytes = units
                .iter()
                .map(|&u| {
                    let mapped = if code_page == 28591 { (u <= 0xFF).then_some(u as u8) } else { unicode_to_cp1252(u) };
                    mapped.unwrap_or_else(|| {
                        used_default = true;
                        default
                    })
                })
                .collect();
            (bytes, used_default)
        }
    }
}

/// ANSI bytes to a host string.
pub fn ansi_to_string(bytes: &[u8]) -> String {
    String::from_utf16_lossy(&decode(CP_ACP, bytes))
}

/// Host string to ANSI bytes, with `?` for unmappable characters.
pub fn string_to_ansi(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().collect();
    encode(CP_ACP, &units, b'?').0
}

pub fn wide_to_string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

pub fn string_to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub const C1_UPPER: u16 = 0x0001;
pub const C1_LOWER: u16 = 0x0002;
pub const C1_DIGIT: u16 = 0x0004;
pub const C1_SPACE: u16 = 0x0008;
pub const C1_PUNCT: u16 = 0x0010;
pub const C1_CNTRL: u16 = 0x0020;
pub const C1_BLANK: u16 = 0x0040;
pub const C1_XDIGIT: u16 = 0x0080;
pub const C1_ALPHA: u16 = 0x0100;
pub const C1_DEFINED: u16 = 0x0200;

/// `CT_CTYPE1` classification of one UTF-16 unit.
pub fn ctype1(unit: u16) -> u16 {
    let Some(c) = char::from_u32(u32::from(unit)) else { return 0 };
    let mut t = 0;
    if c.is_uppercase() {
        t |= C1_UPPER;
    }
    if c.is_lowercase() {
        t |= C1_LOWER;
    }
    if c.is_ascii_digit() {
        t |= C1_DIGIT;
    }
    if c.is_whitespace() {
        t |= C1_SPACE;
    }
    if c == ' ' || c == '\t' || c == '\u{a0}' {
        t |= C1_BLANK;
    }
    if c.is_control() {
        t |= C1_CNTRL;
    }
    if c.is_ascii_hexdigit() {
        t |= C1_XDIGIT;
    }
    if c.is_alphabetic() {
        t |= C1_ALPHA;
    }
    if !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control() && unit != 0 {
        t |= C1_PUNCT;
    }
    if unit != 0xFFFF {
        t |= C1_DEFINED;
    }
    t
}

/// Single-unit case mapping (characters whose mapping expands are kept).
pub fn to_upper_unit(unit: u16) -> u16 {
    map_unit(unit, |c| c.to_uppercase())
}

pub fn to_lower_unit(unit: u16) -> u16 {
    map_unit(unit, |c| c.to_lowercase())
}

fn map_unit<I: Iterator<Item = char>>(unit: u16, f: impl Fn(char) -> I) -> u16 {
    let Some(c) = char::from_u32(u32::from(unit)) else { return unit };
    let mut mapped = f(c);
    match (mapped.next(), mapped.next()) {
        (Some(m), None) if (m as u32) <= 0xFFFF => m as u16,
        _ => unit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp1252_round_trip() {
        for b in 0..=255u8 {
            let u = cp1252_to_unicode(b);
            assert_eq!(unicode_to_cp1252(u), Some(b), "byte {b:#x}");
        }
        assert_eq!(cp1252_to_unicode(0x80), 0x20AC);
        assert_eq!(string_to_ansi("caf\u{e9} \u{20ac}\u{4e2d}"), b"caf\xe9 \x80?");
        assert_eq!(ansi_to_string(b"\xe9t\xe9"), "\u{e9}t\u{e9}");
    }

    #[test]
    fn classification() {
        assert_eq!(ctype1(u16::from(b'A')) & (C1_UPPER | C1_ALPHA | C1_XDIGIT), C1_UPPER | C1_ALPHA | C1_XDIGIT);
        assert_ne!(ctype1(u16::from(b' ')) & C1_BLANK, 0);
        assert_ne!(ctype1(u16::from(b'!')) & C1_PUNCT, 0);
        assert_eq!(to_upper_unit(0xE9), 0xC9);
        assert_eq!(to_lower_unit(u16::from(b'Q')), u16::from(b'q'));
    }
}
