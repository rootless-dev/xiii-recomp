//! macOS virtual key codes (`kVK_*`) to Windows virtual keys and PC/AT
//! set 1 scan codes, the US keyboard character table used to turn key
//! presses into `WM_CHAR`, and DirectInput `DIK_*` codes.

/// A physical key as Windows sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    /// Virtual key reported in `WM_KEYDOWN` (`VK_SHIFT` for either shift).
    pub vk: u8,
    /// Side-specific virtual key (`VK_LSHIFT`/`VK_RSHIFT`), or `vk`.
    pub side_vk: u8,
    /// Set 1 make code.
    pub scan: u8,
    /// Whether the key has the `E0` prefix (bit 24 of the key `lParam`).
    pub extended: bool,
}

impl Key {
    const fn new(vk: u8, scan: u8) -> Key {
        Key { vk, side_vk: vk, scan, extended: false }
    }

    const fn ext(vk: u8, scan: u8) -> Key {
        Key { vk, side_vk: vk, scan, extended: true }
    }

    const fn sided(vk: u8, side_vk: u8, scan: u8, extended: bool) -> Key {
        Key { vk, side_vk, scan, extended }
    }

    /// DirectInput key code: the scan code, plus 0x80 for extended keys.
    pub fn dik(self) -> u8 {
        if self.extended { self.scan | 0x80 } else { self.scan }
    }
}

pub const VK_BACK: u8 = 0x08;
pub const VK_TAB: u8 = 0x09;
pub const VK_RETURN: u8 = 0x0D;
pub const VK_SHIFT: u8 = 0x10;
pub const VK_CONTROL: u8 = 0x11;
pub const VK_MENU: u8 = 0x12;
pub const VK_PAUSE: u8 = 0x13;
pub const VK_CAPITAL: u8 = 0x14;
pub const VK_ESCAPE: u8 = 0x1B;
pub const VK_SPACE: u8 = 0x20;
pub const VK_PRIOR: u8 = 0x21;
pub const VK_NEXT: u8 = 0x22;
pub const VK_END: u8 = 0x23;
pub const VK_HOME: u8 = 0x24;
pub const VK_LEFT: u8 = 0x25;
pub const VK_UP: u8 = 0x26;
pub const VK_RIGHT: u8 = 0x27;
pub const VK_DOWN: u8 = 0x28;
pub const VK_INSERT: u8 = 0x2D;
pub const VK_DELETE: u8 = 0x2E;
pub const VK_LWIN: u8 = 0x5B;
pub const VK_RWIN: u8 = 0x5C;
pub const VK_NUMPAD0: u8 = 0x60;
pub const VK_MULTIPLY: u8 = 0x6A;
pub const VK_ADD: u8 = 0x6B;
pub const VK_SUBTRACT: u8 = 0x6D;
pub const VK_DECIMAL: u8 = 0x6E;
pub const VK_DIVIDE: u8 = 0x6F;
pub const VK_F1: u8 = 0x70;
pub const VK_F10: u8 = 0x79;
pub const VK_NUMLOCK: u8 = 0x90;
pub const VK_SCROLL: u8 = 0x91;
pub const VK_LSHIFT: u8 = 0xA0;
pub const VK_RSHIFT: u8 = 0xA1;
pub const VK_LCONTROL: u8 = 0xA2;
pub const VK_RCONTROL: u8 = 0xA3;
pub const VK_LMENU: u8 = 0xA4;
pub const VK_RMENU: u8 = 0xA5;
pub const VK_LBUTTON: u8 = 0x01;
pub const VK_RBUTTON: u8 = 0x02;
pub const VK_MBUTTON: u8 = 0x04;
pub const VK_XBUTTON1: u8 = 0x05;
pub const VK_XBUTTON2: u8 = 0x06;

/// The key for a macOS virtual key code, if it has a PC equivalent.
pub fn from_mac(code: u16) -> Option<Key> {
    Some(match code {
        0x00 => Key::new(b'A', 0x1E),
        0x01 => Key::new(b'S', 0x1F),
        0x02 => Key::new(b'D', 0x20),
        0x03 => Key::new(b'F', 0x21),
        0x04 => Key::new(b'H', 0x23),
        0x05 => Key::new(b'G', 0x22),
        0x06 => Key::new(b'Z', 0x2C),
        0x07 => Key::new(b'X', 0x2D),
        0x08 => Key::new(b'C', 0x2E),
        0x09 => Key::new(b'V', 0x2F),
        0x0A => Key::new(0xE2, 0x56),
        0x0B => Key::new(b'B', 0x30),
        0x0C => Key::new(b'Q', 0x10),
        0x0D => Key::new(b'W', 0x11),
        0x0E => Key::new(b'E', 0x12),
        0x0F => Key::new(b'R', 0x13),
        0x10 => Key::new(b'Y', 0x15),
        0x11 => Key::new(b'T', 0x14),
        0x12 => Key::new(b'1', 0x02),
        0x13 => Key::new(b'2', 0x03),
        0x14 => Key::new(b'3', 0x04),
        0x15 => Key::new(b'4', 0x05),
        0x16 => Key::new(b'6', 0x07),
        0x17 => Key::new(b'5', 0x06),
        0x18 => Key::new(0xBB, 0x0D),
        0x19 => Key::new(b'9', 0x0A),
        0x1A => Key::new(b'7', 0x08),
        0x1B => Key::new(0xBD, 0x0C),
        0x1C => Key::new(b'8', 0x09),
        0x1D => Key::new(b'0', 0x0B),
        0x1E => Key::new(0xDD, 0x1B),
        0x1F => Key::new(b'O', 0x18),
        0x20 => Key::new(b'U', 0x16),
        0x21 => Key::new(0xDB, 0x1A),
        0x22 => Key::new(b'I', 0x17),
        0x23 => Key::new(b'P', 0x19),
        0x24 => Key::new(VK_RETURN, 0x1C),
        0x25 => Key::new(b'L', 0x26),
        0x26 => Key::new(b'J', 0x24),
        0x27 => Key::new(0xDE, 0x28),
        0x28 => Key::new(b'K', 0x25),
        0x29 => Key::new(0xBA, 0x27),
        0x2A => Key::new(0xDC, 0x2B),
        0x2B => Key::new(0xBC, 0x33),
        0x2C => Key::new(0xBF, 0x35),
        0x2D => Key::new(b'N', 0x31),
        0x2E => Key::new(b'M', 0x32),
        0x2F => Key::new(0xBE, 0x34),
        0x30 => Key::new(VK_TAB, 0x0F),
        0x31 => Key::new(VK_SPACE, 0x39),
        0x32 => Key::new(0xC0, 0x29),
        0x33 => Key::new(VK_BACK, 0x0E),
        0x35 => Key::new(VK_ESCAPE, 0x01),
        0x36 => Key::ext(VK_RWIN, 0x5C),
        0x37 => Key::ext(VK_LWIN, 0x5B),
        0x38 => Key::sided(VK_SHIFT, VK_LSHIFT, 0x2A, false),
        0x39 => Key::new(VK_CAPITAL, 0x3A),
        0x3A => Key::sided(VK_MENU, VK_LMENU, 0x38, false),
        0x3B => Key::sided(VK_CONTROL, VK_LCONTROL, 0x1D, false),
        0x3C => Key::sided(VK_SHIFT, VK_RSHIFT, 0x36, false),
        0x3D => Key::sided(VK_MENU, VK_RMENU, 0x38, true),
        0x3E => Key::sided(VK_CONTROL, VK_RCONTROL, 0x1D, true),
        0x40 => Key::new(0x80, 0x68),
        0x41 => Key::new(VK_DECIMAL, 0x53),
        0x43 => Key::new(VK_MULTIPLY, 0x37),
        0x45 => Key::new(VK_ADD, 0x4E),
        0x47 => Key::new(VK_NUMLOCK, 0x45),
        0x4B => Key::ext(VK_DIVIDE, 0x35),
        0x4C => Key::ext(VK_RETURN, 0x1C),
        0x4E => Key::new(VK_SUBTRACT, 0x4A),
        0x4F => Key::new(0x81, 0x69),
        0x50 => Key::new(0x82, 0x6A),
        0x51 => Key::new(0x92, 0x59),
        0x52 => Key::new(VK_NUMPAD0, 0x52),
        0x53 => Key::new(VK_NUMPAD0 + 1, 0x4F),
        0x54 => Key::new(VK_NUMPAD0 + 2, 0x50),
        0x55 => Key::new(VK_NUMPAD0 + 3, 0x51),
        0x56 => Key::new(VK_NUMPAD0 + 4, 0x4B),
        0x57 => Key::new(VK_NUMPAD0 + 5, 0x4C),
        0x58 => Key::new(VK_NUMPAD0 + 6, 0x4D),
        0x59 => Key::new(VK_NUMPAD0 + 7, 0x47),
        0x5A => Key::new(0x83, 0x6B),
        0x5B => Key::new(VK_NUMPAD0 + 8, 0x48),
        0x5C => Key::new(VK_NUMPAD0 + 9, 0x49),
        0x60 => Key::new(VK_F1 + 4, 0x3F),
        0x61 => Key::new(VK_F1 + 5, 0x40),
        0x62 => Key::new(VK_F1 + 6, 0x41),
        0x63 => Key::new(VK_F1 + 2, 0x3D),
        0x64 => Key::new(VK_F1 + 7, 0x42),
        0x65 => Key::new(VK_F1 + 8, 0x43),
        0x67 => Key::new(VK_F1 + 10, 0x57),
        0x69 => Key::new(VK_F1 + 12, 0x64),
        0x6A => Key::new(VK_F1 + 15, 0x67),
        0x6B => Key::new(VK_F1 + 13, 0x65),
        0x6D => Key::new(VK_F10, 0x44),
        0x6F => Key::new(VK_F1 + 11, 0x58),
        0x71 => Key::new(VK_F1 + 14, 0x66),
        0x72 => Key::ext(VK_INSERT, 0x52),
        0x73 => Key::ext(VK_HOME, 0x47),
        0x74 => Key::ext(VK_PRIOR, 0x49),
        0x75 => Key::ext(VK_DELETE, 0x53),
        0x76 => Key::new(VK_F1 + 3, 0x3E),
        0x77 => Key::ext(VK_END, 0x4F),
        0x78 => Key::new(VK_F1 + 1, 0x3C),
        0x79 => Key::ext(VK_NEXT, 0x51),
        0x7A => Key::new(VK_F1, 0x3B),
        0x7B => Key::ext(VK_LEFT, 0x4B),
        0x7C => Key::ext(VK_RIGHT, 0x4D),
        0x7D => Key::ext(VK_DOWN, 0x50),
        0x7E => Key::ext(VK_UP, 0x48),
        _ => return None,
    })
}

/// Every key of the table, for reverse lookups.
fn all_keys() -> impl Iterator<Item = Key> {
    (0u16..0x80).filter_map(from_mac)
}

/// Scan code of a virtual key (`MapVirtualKey(MAPVK_VK_TO_VSC)`); generic
/// and side-specific virtual keys are both accepted.
pub fn vk_to_scan(vk: u8) -> Option<Key> {
    let key = match vk {
        VK_SHIFT => Some(from_mac(0x38).unwrap()),
        VK_CONTROL => Some(from_mac(0x3B).unwrap()),
        VK_MENU => Some(from_mac(0x3A).unwrap()),
        VK_PAUSE => Some(Key::new(VK_PAUSE, 0x45)),
        VK_SCROLL => Some(Key::new(VK_SCROLL, 0x46)),
        _ => None,
    };
    key.or_else(|| all_keys().find(|k| k.side_vk == vk || (k.vk == vk && !k.extended && k.vk != VK_RETURN)))
        .or_else(|| all_keys().find(|k| k.vk == vk))
}

/// Virtual key of a scan code (`MAPVK_VSC_TO_VK`), non-extended first.
pub fn scan_to_vk(scan: u8, extended: bool) -> Option<Key> {
    all_keys()
        .find(|k| k.scan == scan && k.extended == extended)
        .or_else(|| all_keys().find(|k| k.scan == scan))
}

/// Character a key produces on a US layout, as `ToAscii` computes it.
/// `shift`/`caps`/`ctrl` are the modifier states.
pub fn us_char(vk: u8, shift: bool, caps: bool, ctrl: bool) -> Option<u8> {
    if ctrl {
        return match vk {
            b'A'..=b'Z' => Some(vk - b'A' + 1),
            0xDB => Some(0x1B),
            0xDC => Some(0x1C),
            0xDD => Some(0x1D),
            VK_BACK => Some(0x7F),
            VK_RETURN => Some(0x0A),
            VK_ESCAPE => Some(0x1B),
            VK_SPACE => Some(b' '),
            _ => None,
        };
    }
    let pair = |plain: u8, shifted: u8| Some(if shift { shifted } else { plain });
    match vk {
        b'A'..=b'Z' => Some(if shift != caps { vk } else { vk + 32 }),
        b'0'..=b'9' => {
            if shift {
                Some(b")!@#$%^&*("[usize::from(vk - b'0')])
            } else {
                Some(vk)
            }
        }
        VK_NUMPAD0..=0x69 => Some(b'0' + vk - VK_NUMPAD0),
        VK_MULTIPLY => Some(b'*'),
        VK_ADD => Some(b'+'),
        VK_SUBTRACT => Some(b'-'),
        VK_DECIMAL => Some(b'.'),
        VK_DIVIDE => Some(b'/'),
        VK_SPACE => Some(b' '),
        VK_RETURN => Some(b'\r'),
        VK_BACK => Some(0x08),
        VK_TAB => Some(b'\t'),
        VK_ESCAPE => Some(0x1B),
        0xBA => pair(b';', b':'),
        0xBB => pair(b'=', b'+'),
        0xBC => pair(b',', b'<'),
        0xBD => pair(b'-', b'_'),
        0xBE => pair(b'.', b'>'),
        0xBF => pair(b'/', b'?'),
        0xC0 => pair(b'`', b'~'),
        0xDB => pair(b'[', b'{'),
        0xDC => pair(b'\\', b'|'),
        0xDD => pair(b']', b'}'),
        0xDE => pair(b'\'', b'"'),
        0xE2 => pair(b'\\', b'|'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_codes_map_to_pc_keys() {
        let w = from_mac(0x0D).unwrap();
        assert_eq!((w.vk, w.scan, w.extended, w.dik()), (b'W', 0x11, false, 0x11));
        let up = from_mac(0x7E).unwrap();
        assert_eq!((up.vk, up.scan, up.dik()), (VK_UP, 0x48, 0xC8));
        let rshift = from_mac(0x3C).unwrap();
        assert_eq!((rshift.vk, rshift.side_vk, rshift.dik()), (VK_SHIFT, VK_RSHIFT, 0x36));
        let ropt = from_mac(0x3D).unwrap();
        assert_eq!((ropt.vk, ropt.side_vk, ropt.dik()), (VK_MENU, VK_RMENU, 0xB8));
        let kp_enter = from_mac(0x4C).unwrap();
        assert_eq!(kp_enter.dik(), 0x9C);
        assert!(from_mac(0x3F).is_none(), "the fn key has no PC equivalent");
        // Every mapped key has a distinct (scan, extended) pair except the
        // macOS keys that share a PC key.
        let mut seen = std::collections::HashSet::new();
        for key in all_keys() {
            assert!(seen.insert((key.scan, key.extended, key.side_vk)), "{key:?} mapped twice");
        }
    }

    #[test]
    fn virtual_key_and_scan_code_round_trip() {
        assert_eq!(vk_to_scan(b'A').unwrap().scan, 0x1E);
        assert_eq!(vk_to_scan(VK_SHIFT).unwrap().scan, 0x2A);
        assert_eq!(vk_to_scan(VK_RSHIFT).unwrap().scan, 0x36);
        assert_eq!(vk_to_scan(VK_RETURN).unwrap().scan, 0x1C);
        assert!(!vk_to_scan(VK_RETURN).unwrap().extended);
        assert_eq!(scan_to_vk(0x48, true).unwrap().vk, VK_UP);
        assert_eq!(scan_to_vk(0x48, false).unwrap().vk, VK_NUMPAD0 + 8);
        assert_eq!(scan_to_vk(0x01, false).unwrap().vk, VK_ESCAPE);
    }

    #[test]
    fn us_layout_characters() {
        assert_eq!(us_char(b'A', false, false, false), Some(b'a'));
        assert_eq!(us_char(b'A', true, false, false), Some(b'A'));
        assert_eq!(us_char(b'A', true, true, false), Some(b'a'));
        assert_eq!(us_char(b'1', true, false, false), Some(b'!'));
        assert_eq!(us_char(0xBD, true, false, false), Some(b'_'));
        assert_eq!(us_char(b'C', false, false, true), Some(3));
        assert_eq!(us_char(VK_LEFT, false, false, false), None);
        assert_eq!(us_char(VK_RETURN, false, false, false), Some(b'\r'));
    }
}
