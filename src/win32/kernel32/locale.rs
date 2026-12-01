//! Code pages, character classification, case mapping and locale data.
//!
//! The process runs in the en-US locale (LCID 0x409) with the Windows-1252
//! ANSI code page. String comparison orders by case-folded UTF-16 units,
//! which matches Windows for the ASCII and Latin-1 text the game uses, but
//! is not a full linguistic sort; `LCMAP_SORTKEY` is not supported.

use super::time::{SystemTime, local_time};
use super::{Enc, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FLAGS, ERROR_INVALID_PARAMETER};
use crate::mem::Fault;
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::table::HostTable;
use crate::win32::text::{self, ANSI_CODE_PAGE, CP_UTF8, OEM_CODE_PAGE};

pub const LOCALE_EN_US: u32 = 0x409;
const CT_CTYPE1: u32 = 1;
const LCMAP_LOWERCASE: u32 = 0x100;
const LCMAP_UPPERCASE: u32 = 0x200;
const LCMAP_SORTKEY: u32 = 0x400;
const NORM_IGNORECASE: u32 = 1;
const LOCALE_NOUSEROVERRIDE: u32 = 0x8000_0000;
const LOCALE_RETURN_NUMBER: u32 = 0x2000_0000;
const TIME_NOMINUTESORSECONDS: u32 = 1;
const TIME_NOSECONDS: u32 = 2;
const TIME_NOTIMEMARKER: u32 = 4;
const TIME_FORCE24HOURFORMAT: u32 = 8;
const DATE_LONGDATE: u32 = 2;

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "GetACP", stdcall!(get_acp));
    t.add(k, "GetOEMCP", stdcall!(get_oemcp));
    t.add(k, "GetConsoleCP", stdcall!(get_oemcp));
    t.add(k, "GetConsoleOutputCP", stdcall!(get_oemcp));
    t.add(k, "GetCPInfo", stdcall!(get_cp_info));
    t.add(k, "IsValidCodePage", stdcall!(is_valid_code_page));
    t.add(k, "MultiByteToWideChar", stdcall!(multi_byte_to_wide_char));
    t.add(k, "WideCharToMultiByte", stdcall!(wide_char_to_multi_byte));
    t.add(k, "GetStringTypeA", stdcall!(get_string_type_a));
    t.add(k, "GetStringTypeW", stdcall!(get_string_type_w));
    t.add(k, "LCMapStringA", stdcall!(lc_map_string_a));
    t.add(k, "LCMapStringW", stdcall!(lc_map_string_w));
    t.add(k, "GetLocaleInfoA", stdcall!(get_locale_info_a));
    t.add(k, "GetLocaleInfoW", stdcall!(get_locale_info_w));
    t.add(k, "GetUserDefaultLCID", stdcall!(default_lcid));
    t.add(k, "GetSystemDefaultLCID", stdcall!(default_lcid));
    t.add(k, "GetThreadLocale", stdcall!(default_lcid));
    t.add(k, "GetUserDefaultLangID", stdcall!(default_lcid));
    t.add(k, "GetSystemDefaultLangID", stdcall!(default_lcid));
    t.add(k, "IsValidLocale", stdcall!(is_valid_locale));
    t.add(k, "CompareStringA", stdcall!(compare_string_a));
    t.add(k, "CompareStringW", stdcall!(compare_string_w));
    t.add(k, "IsDBCSLeadByteEx", stdcall!(is_dbcs_lead_byte_ex));
    t.add(k, "IsDBCSLeadByte", stdcall!(is_dbcs_lead_byte));
    t.add(k, "GetTimeFormatA", stdcall!(get_time_format_a));
    t.add(k, "GetDateFormatA", stdcall!(get_date_format_a));
}

fn get_acp(_ctx: &mut Ctx) -> u32 {
    ANSI_CODE_PAGE
}

fn get_oemcp(_ctx: &mut Ctx) -> u32 {
    OEM_CODE_PAGE
}

fn resolve_cp(code_page: u32) -> u32 {
    match code_page {
        text::CP_ACP | text::CP_THREAD_ACP => ANSI_CODE_PAGE,
        text::CP_OEMCP => OEM_CODE_PAGE,
        other => other,
    }
}

/// Fills a `CPINFO` (18 bytes).
fn get_cp_info(ctx: &mut Ctx, code_page: u32, info: u32) -> Result<bool, Fault> {
    if !text::is_supported_code_page(code_page) {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, false));
    }
    let max: u32 = if resolve_cp(code_page) == CP_UTF8 { 4 } else { 1 };
    let mut bytes = vec![0u8; 18];
    bytes[..4].copy_from_slice(&max.to_le_bytes());
    bytes[4] = b'?';
    ctx.mem().write_bytes(info, &bytes)?;
    Ok(true)
}

fn is_valid_code_page(_ctx: &mut Ctx, code_page: u32) -> bool {
    code_page != 0 && text::is_supported_code_page(code_page)
}

/// Reads a counted or NUL-terminated (`len == -1`, terminator included)
/// byte string.
fn read_bytes_counted(ctx: &Ctx, ptr: u32, len: i32) -> Result<Vec<u8>, Fault> {
    if len < 0 {
        let mut bytes = ctx.mem().read_cstr(ptr)?;
        bytes.push(0);
        Ok(bytes)
    } else {
        ctx.mem().read_bytes(ptr, len as u32)
    }
}

fn read_units_counted(ctx: &Ctx, ptr: u32, len: i32) -> Result<Vec<u16>, Fault> {
    if len < 0 {
        let mut units = ctx.mem().read_wstr(ptr)?;
        units.push(0);
        Ok(units)
    } else {
        (0..len as u32).map(|i| ctx.mem().read_u16(ptr + i * 2)).collect()
    }
}

fn write_units(ctx: &Ctx, ptr: u32, units: &[u16]) -> Result<(), Fault> {
    let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    ctx.mem().write_bytes(ptr, &bytes)
}

fn multi_byte_to_wide_char(
    ctx: &mut Ctx,
    code_page: u32,
    _flags: u32,
    src: u32,
    src_len: i32,
    dst: u32,
    dst_len: i32,
) -> Result<u32, Fault> {
    if !text::is_supported_code_page(code_page) || src == 0 || src_len == 0 || dst_len < 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let bytes = read_bytes_counted(ctx, src, src_len)?;
    let units = text::decode(resolve_cp(code_page), &bytes);
    if dst_len == 0 {
        return Ok(units.len() as u32);
    }
    if units.len() > dst_len as usize {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    write_units(ctx, dst, &units)?;
    Ok(units.len() as u32)
}

#[allow(clippy::too_many_arguments)]
fn wide_char_to_multi_byte(
    ctx: &mut Ctx,
    code_page: u32,
    _flags: u32,
    src: u32,
    src_len: i32,
    dst: u32,
    dst_len: i32,
    default_char: u32,
    used_default: u32,
) -> Result<u32, Fault> {
    if !text::is_supported_code_page(code_page) || src == 0 || src_len == 0 || dst_len < 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let code_page = resolve_cp(code_page);
    if code_page == CP_UTF8 && (default_char != 0 || used_default != 0) {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let units = read_units_counted(ctx, src, src_len)?;
    let default = if default_char != 0 { ctx.mem().read_u8(default_char)? } else { b'?' };
    let (bytes, defaulted) = text::encode(code_page, &units, default);
    if used_default != 0 {
        ctx.mem().write_u32(used_default, u32::from(defaulted))?;
    }
    if dst_len == 0 {
        return Ok(bytes.len() as u32);
    }
    if bytes.len() > dst_len as usize {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    ctx.mem().write_bytes(dst, &bytes)?;
    Ok(bytes.len() as u32)
}

fn classify(ctx: &mut Ctx, kind: u32, units: &[u16], out: u32) -> Result<bool, Fault> {
    let types: Vec<u16> = units.iter().map(|&u| if kind == CT_CTYPE1 { text::ctype1(u) } else { 0 }).collect();
    write_units(ctx, out, &types)?;
    Ok(true)
}

fn get_string_type_a(ctx: &mut Ctx, _lcid: u32, kind: u32, src: u32, len: i32, out: u32) -> Result<bool, Fault> {
    let bytes = read_bytes_counted(ctx, src, len)?;
    let units = text::decode(ANSI_CODE_PAGE, &bytes);
    classify(ctx, kind, &units, out)
}

fn get_string_type_w(ctx: &mut Ctx, kind: u32, src: u32, len: i32, out: u32) -> Result<bool, Fault> {
    let units = read_units_counted(ctx, src, len)?;
    classify(ctx, kind, &units, out)
}

fn map_case(flags: u32, units: &[u16]) -> Option<Vec<u16>> {
    if flags & LCMAP_SORTKEY != 0 {
        return None;
    }
    Some(match flags & (LCMAP_LOWERCASE | LCMAP_UPPERCASE) {
        LCMAP_LOWERCASE => units.iter().map(|&u| text::to_lower_unit(u)).collect(),
        LCMAP_UPPERCASE => units.iter().map(|&u| text::to_upper_unit(u)).collect(),
        _ => units.to_vec(),
    })
}

fn lc_map_string_a(
    ctx: &mut Ctx,
    _lcid: u32,
    flags: u32,
    src: u32,
    src_len: i32,
    dst: u32,
    dst_len: i32,
) -> Result<u32, Fault> {
    let bytes = read_bytes_counted(ctx, src, src_len)?;
    let Some(mapped) = map_case(flags, &text::decode(ANSI_CODE_PAGE, &bytes)) else {
        return Ok(ctx.fail(ERROR_INVALID_FLAGS, 0));
    };
    let (out, _) = text::encode(ANSI_CODE_PAGE, &mapped, b'?');
    if dst_len == 0 {
        return Ok(out.len() as u32);
    }
    if out.len() > dst_len as usize {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    ctx.mem().write_bytes(dst, &out)?;
    Ok(out.len() as u32)
}

fn lc_map_string_w(
    ctx: &mut Ctx,
    _lcid: u32,
    flags: u32,
    src: u32,
    src_len: i32,
    dst: u32,
    dst_len: i32,
) -> Result<u32, Fault> {
    let units = read_units_counted(ctx, src, src_len)?;
    let Some(mapped) = map_case(flags, &units) else { return Ok(ctx.fail(ERROR_INVALID_FLAGS, 0)) };
    if dst_len == 0 {
        return Ok(mapped.len() as u32);
    }
    if mapped.len() > dst_len as usize {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    write_units(ctx, dst, &mapped)?;
    Ok(mapped.len() as u32)
}

const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
    "November", "December",
];

/// en-US locale data by `LCTYPE`.
fn locale_info(lctype: u32) -> Option<String> {
    let fixed = match lctype {
        0x01 => "0409",
        0x02 => "English (United States)",
        0x03 => "ENU",
        0x04 => "English",
        0x05 => "1",
        0x06 => "United States",
        0x07 => "USA",
        0x0B => "437",
        0x0C => ",",
        0x0D => "1",
        0x0E => ".",
        0x0F => ",",
        0x10 => "3;0",
        0x11 => "2",
        0x14 => "$",
        0x15 => "USD",
        0x16 => ".",
        0x17 => ",",
        0x18 => "3;0",
        0x19 => "2",
        0x1A => "2",
        0x1B => "0",
        0x1C => "0",
        0x1D => "/",
        0x1E => ":",
        0x1F => "M/d/yyyy",
        0x20 => "dddd, MMMM dd, yyyy",
        0x21 => "0",
        0x22 => "0",
        0x23 => "0",
        0x24 => "0",
        0x25 => "0",
        0x26 => "0",
        0x28 => "AM",
        0x29 => "PM",
        0x59 => "en",
        0x5A => "US",
        0x1001 => "English",
        0x1002 => "United States",
        0x1003 => "h:mm:ss tt",
        0x1004 => "1252",
        0x1009 => "1",
        0x100C => "0",
        0x1011 => "10000",
        _ => {
            return match lctype {
                0x2A..=0x30 => Some(DAYS[(lctype - 0x2A) as usize].to_string()),
                0x31..=0x37 => Some(DAYS[(lctype - 0x31) as usize][..3].to_string()),
                0x38..=0x43 => Some(MONTHS[(lctype - 0x38) as usize].to_string()),
                0x44..=0x4F => Some(MONTHS[(lctype - 0x44) as usize][..3].to_string()),
                _ => None,
            };
        }
    };
    Some(fixed.to_string())
}

fn get_locale_info(ctx: &mut Ctx, lcid: u32, lctype: u32, buf: u32, len: i32, enc: Enc) -> Result<u32, Fault> {
    let lcid = if matches!(lcid, 0x400 | 0x800 | 0) { LOCALE_EN_US } else { lcid };
    let return_number = lctype & LOCALE_RETURN_NUMBER != 0;
    let lctype = lctype & !(LOCALE_NOUSEROVERRIDE | LOCALE_RETURN_NUMBER);
    if lcid & 0x3FF != LOCALE_EN_US & 0x3FF || len < 0 {
        return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
    }
    let Some(value) = locale_info(lctype) else { return Ok(ctx.fail(ERROR_INVALID_FLAGS, 0)) };
    if return_number && enc == Enc::W {
        let Ok(number) = value.parse::<u32>().or_else(|_| u32::from_str_radix(&value, 16)) else {
            return Ok(ctx.fail(ERROR_INVALID_FLAGS, 0));
        };
        if len == 0 {
            return Ok(2);
        }
        if len < 2 {
            return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
        }
        ctx.mem().write_u32(buf, number)?;
        return Ok(2);
    }
    let needed = enc.len(&value) + 1;
    if len == 0 {
        return Ok(needed);
    }
    if needed > len as u32 {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    enc.write(ctx.mem(), buf, &value)?;
    Ok(needed)
}

fn get_locale_info_a(ctx: &mut Ctx, lcid: u32, lctype: u32, buf: u32, len: i32) -> Result<u32, Fault> {
    get_locale_info(ctx, lcid, lctype, buf, len, Enc::A)
}

fn get_locale_info_w(ctx: &mut Ctx, lcid: u32, lctype: u32, buf: u32, len: i32) -> Result<u32, Fault> {
    get_locale_info(ctx, lcid, lctype, buf, len, Enc::W)
}

fn default_lcid(_ctx: &mut Ctx) -> u32 {
    LOCALE_EN_US
}

fn is_valid_locale(_ctx: &mut Ctx, lcid: u32, _flags: u32) -> bool {
    lcid == LOCALE_EN_US
}

fn compare_units(flags: u32, a: &[u16], b: &[u16]) -> u32 {
    let fold = |u: u16| if flags & NORM_IGNORECASE != 0 { text::to_lower_unit(u) } else { u };
    let a: Vec<u16> = a.iter().map(|&u| fold(u)).collect();
    let b: Vec<u16> = b.iter().map(|&u| fold(u)).collect();
    match a.cmp(&b) {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    }
}

/// Counted strings for `CompareString`: `-1` means NUL-terminated, and the
/// terminator does not take part in the comparison.
fn compare_operand_a(ctx: &Ctx, ptr: u32, len: i32) -> Result<Vec<u16>, Fault> {
    let mut bytes = read_bytes_counted(ctx, ptr, len)?;
    if len < 0 {
        bytes.pop();
    }
    Ok(text::decode(ANSI_CODE_PAGE, &bytes))
}

fn compare_string_a(ctx: &mut Ctx, _lcid: u32, flags: u32, s1: u32, n1: i32, s2: u32, n2: i32) -> Result<u32, Fault> {
    let a = compare_operand_a(ctx, s1, n1)?;
    let b = compare_operand_a(ctx, s2, n2)?;
    Ok(compare_units(flags, &a, &b))
}

fn compare_string_w(ctx: &mut Ctx, _lcid: u32, flags: u32, s1: u32, n1: i32, s2: u32, n2: i32) -> Result<u32, Fault> {
    let mut a = read_units_counted(ctx, s1, n1)?;
    let mut b = read_units_counted(ctx, s2, n2)?;
    if n1 < 0 {
        a.pop();
    }
    if n2 < 0 {
        b.pop();
    }
    Ok(compare_units(flags, &a, &b))
}

fn is_dbcs_lead_byte_ex(_ctx: &mut Ctx, _code_page: u32, _byte: u32) -> bool {
    false
}

fn is_dbcs_lead_byte(_ctx: &mut Ctx, _byte: u32) -> bool {
    false
}

/// A piece of a date/time picture string.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Literal(String),
    /// A field letter and how many times it is repeated (`yyyy` is 4).
    Field(char, usize),
}

const FIELD_LETTERS: &str = "hHmstdMyg";

/// Splits a picture into fields and literal text (quoted or not).
fn tokenize(picture: &str) -> Vec<Token> {
    let chars: Vec<char> = picture.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            let end = chars[i + 1..].iter().position(|&x| x == '\'').map_or(chars.len(), |p| i + 1 + p);
            tokens.push(Token::Literal(chars[i + 1..end].iter().collect()));
            i = end + 1;
            continue;
        }
        let run = chars[i..].iter().take_while(|&&x| x == c).count();
        if FIELD_LETTERS.contains(c) {
            tokens.push(Token::Field(c, run));
        } else {
            tokens.push(Token::Literal(c.to_string().repeat(run)));
        }
        i += run;
    }
    tokens
}

/// Text of a time field, or `None` when the flags remove it.
fn time_field(c: char, n: usize, t: &SystemTime, flags: u32) -> Option<String> {
    let force24 = flags & TIME_FORCE24HOURFORMAT != 0;
    match c {
        'h' if !force24 => Some(pad(if t.hour % 12 == 0 { 12 } else { t.hour % 12 }, n)),
        'h' | 'H' => Some(pad(t.hour, n)),
        'm' if flags & TIME_NOMINUTESORSECONDS == 0 => Some(pad(t.minute, n)),
        's' if flags & (TIME_NOSECONDS | TIME_NOMINUTESORSECONDS) == 0 => Some(pad(t.second, n)),
        't' if flags & TIME_NOTIMEMARKER == 0 && !force24 => {
            let marker = if t.hour < 12 { "AM" } else { "PM" };
            Some(marker[..n.min(2)].to_string())
        }
        _ => None,
    }
}

fn date_field(c: char, n: usize, t: &SystemTime) -> String {
    let day = DAYS[(t.day_of_week as usize + 6) % 7];
    let month = MONTHS[(t.month.clamp(1, 12) - 1) as usize];
    match (c, n) {
        ('d', 1 | 2) => pad(t.day, n),
        ('d', 3) => day[..3].to_string(),
        ('d', _) => day.to_string(),
        ('M', 1 | 2) => pad(t.month, n),
        ('M', 3) => month[..3].to_string(),
        ('M', _) => month.to_string(),
        ('y', 1) => (t.year % 100).to_string(),
        ('y', 2) => format!("{:02}", t.year % 100),
        ('y', _) => t.year.to_string(),
        _ => "A.D.".to_string(),
    }
}

/// Expands a Windows date/time picture string.
fn format_picture(picture: &str, t: &SystemTime, flags: u32) -> String {
    let mut out = String::new();
    for token in tokenize(picture) {
        let text = match token {
            Token::Literal(text) => Some(text),
            Token::Field(c @ ('d' | 'M' | 'y' | 'g'), n) => Some(date_field(c, n, t)),
            Token::Field(c, n) => time_field(c, n, t, flags),
        };
        match text {
            Some(text) => out.push_str(&text),
            // A removed field takes the separator before it along.
            None => {
                if out.ends_with([':', ' ']) {
                    out.pop();
                }
            }
        }
    }
    out
}

fn pad(value: u16, width: usize) -> String {
    if width >= 2 { format!("{value:02}") } else { value.to_string() }
}

#[allow(clippy::too_many_arguments)]
fn format_date_time(
    ctx: &mut Ctx,
    time: u32,
    format: u32,
    default_picture: &str,
    flags: u32,
    buf: u32,
    len: i32,
) -> Result<u32, Fault> {
    let t = if time != 0 { SystemTime::read(ctx.mem(), time)? } else { local_time() };
    let picture = match Enc::A.read_opt(ctx.mem(), format)? {
        Some(p) => p,
        None => default_picture.to_string(),
    };
    let text = format_picture(&picture, &t, flags);
    let needed = Enc::A.len(&text) + 1;
    if len == 0 {
        return Ok(needed);
    }
    if len < 0 || needed > len as u32 {
        return Ok(ctx.fail(ERROR_INSUFFICIENT_BUFFER, 0));
    }
    Enc::A.write(ctx.mem(), buf, &text)?;
    Ok(needed)
}

#[allow(clippy::too_many_arguments)]
fn get_time_format_a(ctx: &mut Ctx, _lcid: u32, flags: u32, time: u32, format: u32, buf: u32, len: i32) -> Result<u32, Fault> {
    format_date_time(ctx, time, format, "h:mm:ss tt", flags, buf, len)
}

#[allow(clippy::too_many_arguments)]
fn get_date_format_a(ctx: &mut Ctx, _lcid: u32, flags: u32, date: u32, format: u32, buf: u32, len: i32) -> Result<u32, Fault> {
    let picture = if flags & DATE_LONGDATE != 0 { "dddd, MMMM dd, yyyy" } else { "M/d/yyyy" };
    format_date_time(ctx, date, format, picture, 0, buf, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TestEnv;

    #[test]
    fn code_pages() {
        let mut env = TestEnv::new();
        assert_eq!(env.call("kernel32", "GetACP", &[]), 1252);
        let info = env.alloc(18);
        assert_eq!(env.call("kernel32", "GetCPInfo", &[1252, info]), 1);
        assert_eq!(env.u32_at(info), 1);
        assert_eq!(env.mem().read_u8(info + 4).unwrap(), b'?');
        assert_eq!(env.call("kernel32", "GetCPInfo", &[932, info]), 0);
        assert_eq!(env.call("kernel32", "IsValidCodePage", &[1252]), 1);
        assert_eq!(env.call("kernel32", "IsValidCodePage", &[932]), 0);
    }

    #[test]
    fn multibyte_round_trip() {
        let mut env = TestEnv::new();
        let src = env.alloc(16);
        env.mem().write_cstr(src, b"caf\xe9 \x80").unwrap();
        assert_eq!(env.call("kernel32", "MultiByteToWideChar", &[0, 0, src, u32::MAX, 0, 0]), 7);
        let wide = env.alloc(32);
        assert_eq!(env.call("kernel32", "MultiByteToWideChar", &[0, 0, src, u32::MAX, wide, 16]), 7);
        assert_eq!(env.read_wstr(wide), "caf\u{e9} \u{20ac}");
        assert_eq!(env.call("kernel32", "MultiByteToWideChar", &[0, 0, src, 3, wide, 2]), 0);
        assert_eq!(env.last_error(), ERROR_INSUFFICIENT_BUFFER);
        let back = env.alloc(16);
        let used = env.alloc(4);
        assert_eq!(env.call("kernel32", "WideCharToMultiByte", &[0, 0, wide, u32::MAX, back, 16, 0, used]), 7);
        assert_eq!(env.mem().read_cstr(back).unwrap(), b"caf\xe9 \x80");
        assert_eq!(env.u32_at(used), 0);
        let cjk = env.wstr("a\u{4e2d}");
        assert_eq!(env.call("kernel32", "WideCharToMultiByte", &[0, 0, cjk, 2, back, 16, 0, used]), 2);
        assert_eq!(env.mem().read_bytes(back, 2).unwrap(), b"a?");
        assert_eq!(env.u32_at(used), 1);
        assert_eq!(env.call("kernel32", "WideCharToMultiByte", &[65001, 0, cjk, u32::MAX, 0, 0, 0, 0]), 5);
        assert_eq!(env.call("kernel32", "WideCharToMultiByte", &[65001, 0, cjk, u32::MAX, 0, 0, 0, used]), 0);
    }

    #[test]
    fn string_types_and_case_mapping() {
        let mut env = TestEnv::new();
        let src = env.cstr("aZ 9");
        let out = env.alloc(8);
        assert_eq!(env.call("kernel32", "GetStringTypeA", &[0x409, 1, src, 4, out]), 1);
        let types: Vec<u16> = (0..4).map(|i| env.mem().read_u16(out + i * 2).unwrap()).collect();
        assert_ne!(types[0] & text::C1_LOWER, 0);
        assert_ne!(types[1] & text::C1_UPPER, 0);
        assert_ne!(types[2] & text::C1_SPACE, 0);
        assert_ne!(types[3] & text::C1_DIGIT, 0);
        let wsrc = env.wstr("x");
        assert_eq!(env.call("kernel32", "GetStringTypeW", &[1, wsrc, 1, out]), 1);

        let mixed = env.cstr("Hello \u{e9}");
        let dst = env.alloc(16);
        assert_eq!(env.call("kernel32", "LCMapStringA", &[0x409, LCMAP_UPPERCASE, mixed, u32::MAX, dst, 16]), 8);
        assert_eq!(env.read_cstr(dst), "HELLO \u{c9}");
        assert_eq!(env.call("kernel32", "LCMapStringA", &[0x409, LCMAP_LOWERCASE, mixed, 5, 0, 0]), 5);
        let wmixed = env.wstr("ABC");
        assert_eq!(env.call("kernel32", "LCMapStringW", &[0x409, LCMAP_LOWERCASE, wmixed, 3, dst, 8]), 3);
        assert_eq!(env.mem().read_bytes(dst, 6).unwrap(), b"a\0b\0c\0");
        assert_eq!(env.call("kernel32", "LCMapStringW", &[0x409, LCMAP_SORTKEY, wmixed, 3, dst, 8]), 0);
    }

    #[test]
    fn locale_info_and_compare() {
        let mut env = TestEnv::new();
        let buf = env.alloc(64);
        assert_eq!(env.call("kernel32", "GetLocaleInfoA", &[0x409, 0x1004, buf, 64]), 5);
        assert_eq!(env.read_cstr(buf), "1252");
        assert_eq!(env.call("kernel32", "GetLocaleInfoA", &[0x400, 0x1004, 0, 0]), 5);
        assert_eq!(env.call("kernel32", "GetLocaleInfoA", &[0x409, 0x38, buf, 3]), 0);
        assert_eq!(env.call("kernel32", "GetLocaleInfoW", &[0x409, 0x38, buf, 32]), 8);
        assert_eq!(env.read_wstr(buf), "January");
        assert_eq!(env.call("kernel32", "GetLocaleInfoW", &[0x409, 0x1004 | LOCALE_RETURN_NUMBER, buf, 2]), 2);
        assert_eq!(env.u32_at(buf), 1252);
        assert_eq!(env.call("kernel32", "GetUserDefaultLCID", &[]), 0x409);
        let a = env.cstr("abc");
        let b = env.cstr("ABD");
        assert_eq!(env.call("kernel32", "CompareStringA", &[0x409, 0, a, u32::MAX, a, u32::MAX]), 2);
        assert_eq!(env.call("kernel32", "CompareStringA", &[0x409, NORM_IGNORECASE, a, u32::MAX, b, u32::MAX]), 1);
        assert_eq!(env.call("kernel32", "CompareStringA", &[0x409, NORM_IGNORECASE, a, 2, b, 2]), 2);
        let wa = env.wstr("b");
        let wb = env.wstr("a");
        assert_eq!(env.call("kernel32", "CompareStringW", &[0x409, 0, wa, u32::MAX, wb, u32::MAX]), 3);
        assert_eq!(env.call("kernel32", "IsDBCSLeadByteEx", &[1252, 0x81]), 0);
    }

    #[test]
    fn date_and_time_formats() {
        let mut env = TestEnv::new();
        let st = env.alloc(16);
        SystemTime { year: 2003, month: 11, day_of_week: 3, day: 26, hour: 15, minute: 4, second: 5, milliseconds: 0 }
            .write(env.mem(), st)
            .unwrap();
        let buf = env.alloc(64);
        assert_eq!(env.call("kernel32", "GetTimeFormatA", &[0x409, 0, st, 0, buf, 64]), 11);
        assert_eq!(env.read_cstr(buf), "3:04:05 PM");
        let fmt = env.cstr("HH':'mm");
        assert_eq!(env.call("kernel32", "GetTimeFormatA", &[0x409, 0, st, fmt, buf, 64]), 6);
        assert_eq!(env.read_cstr(buf), "15:04");
        assert_eq!(env.call("kernel32", "GetTimeFormatA", &[0x409, TIME_NOSECONDS, st, 0, buf, 64]), 8);
        assert_eq!(env.read_cstr(buf), "3:04 PM");
        assert_eq!(env.call("kernel32", "GetDateFormatA", &[0x409, 0, st, 0, buf, 64]), 11);
        assert_eq!(env.read_cstr(buf), "11/26/2003");
        assert_eq!(env.call("kernel32", "GetDateFormatA", &[0x409, DATE_LONGDATE, st, 0, buf, 64]), 29);
        assert_eq!(env.read_cstr(buf), "Wednesday, November 26, 2003");
        assert_eq!(env.call("kernel32", "GetDateFormatA", &[0x409, 0, 0, 0, buf, 4]), 0);
    }
}
