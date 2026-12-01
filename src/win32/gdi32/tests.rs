use super::*;
use crate::win32::testing::TestEnv;

/// A `BITMAPINFO` for a top-down DIB, with an optional colour table.
fn bitmap_info(env: &mut TestEnv, width: i32, height: i32, bpp: u16, palette: &[u32]) -> u32 {
    let mut b: Vec<u8> = Vec::new();
    for v in [40u32, width as u32, height as u32] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&bpp.to_le_bytes());
    for v in [0u32, 0, 0, 0, palette.len() as u32, 0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for c in palette {
        b.extend_from_slice(&c.to_le_bytes());
    }
    let at = env.alloc(b.len() as u32);
    env.mem().write_bytes(at, &b).unwrap();
    at
}

/// A DIB section selected into a new memory DC: (dc, bitmap, bits).
fn dib_dc(env: &mut TestEnv, width: i32, height: i32, bpp: u16) -> (u32, u32, u32) {
    let bmi = bitmap_info(env, width, -height, bpp, &[]);
    let out = env.alloc(4);
    let bitmap = env.call("gdi32", "CreateDIBSection", &[0, bmi, 0, out, 0, 0]);
    assert_ne!(bitmap, 0);
    let dc = env.call("gdi32", "CreateCompatibleDC", &[0]);
    env.call("gdi32", "SelectObject", &[dc, bitmap]);
    (dc, bitmap, env.u32_at(out))
}

fn pixel32(env: &TestEnv, bits: u32, width: i32, x: i32, y: i32) -> u32 {
    env.u32_at(bits + 4 * (y * width + x) as u32) & 0xFF_FFFF
}

#[test]
fn fills_pixels_and_blits_on_dib_sections() {
    let mut env = TestEnv::new();
    let (dc, _, bits) = dib_dc(&mut env, 8, 8, 32);
    let red = env.call("gdi32", "CreateSolidBrush", &[0x0000_00FF]);
    let old = env.call("gdi32", "SelectObject", &[dc, red]);
    assert_eq!(old, stock_object_handle(0));
    assert_eq!(env.call("gdi32", "PatBlt", &[dc, 2, 2, 4, 3, 0x00F0_0021]), 1);
    assert_eq!(pixel32(&env, bits, 8, 2, 2), 0xFF_0000);
    assert_eq!(pixel32(&env, bits, 8, 5, 4), 0xFF_0000);
    assert_eq!(pixel32(&env, bits, 8, 6, 4), 0);
    assert_eq!(pixel32(&env, bits, 8, 2, 5), 0);
    assert_eq!(env.call("gdi32", "GetPixel", &[dc, 3, 3]), 0x0000_00FF);
    assert_eq!(env.call("gdi32", "GetPixel", &[dc, 30, 3]), u32::MAX);
    env.call("gdi32", "SetPixel", &[dc, 0, 0, 0x00FF_0000]);
    assert_eq!(pixel32(&env, bits, 8, 0, 0), 0x00_00FF);
    // A selected brush cannot be deleted; stock objects always "can".
    assert_eq!(env.call("gdi32", "DeleteObject", &[red]), 0);
    env.call("gdi32", "SelectObject", &[dc, old]);
    assert_eq!(env.call("gdi32", "DeleteObject", &[red]), 1);
    assert_eq!(env.call("gdi32", "DeleteObject", &[stock_object_handle(4)]), 1);

    // SRCCOPY and SRCINVERT between DIB sections, and a 2x stretch.
    let (dst, _, dst_bits) = dib_dc(&mut env, 16, 16, 32);
    assert_eq!(env.call("gdi32", "BitBlt", &[dst, 1, 1, 8, 8, dc, 0, 0, 0x00CC_0020]), 1);
    assert_eq!(pixel32(&env, dst_bits, 16, 3, 3), 0xFF_0000);
    assert_eq!(pixel32(&env, dst_bits, 16, 1, 1), 0x00_00FF);
    env.call("gdi32", "BitBlt", &[dst, 1, 1, 8, 8, dc, 0, 0, 0x0066_0046]);
    assert_eq!(pixel32(&env, dst_bits, 16, 3, 3), 0);
    env.call("gdi32", "StretchBlt", &[dst, 0, 0, 16, 16, dc, 0, 0, 8, 8, 0x00CC_0020]);
    assert_eq!(pixel32(&env, dst_bits, 16, 0, 0), 0x00_00FF);
    assert_eq!(pixel32(&env, dst_bits, 16, 1, 1), 0x00_00FF);
    assert_eq!(pixel32(&env, dst_bits, 16, 4, 4), 0xFF_0000);
    assert_eq!(pixel32(&env, dst_bits, 16, 12, 12), 0);
    // A bitmap selected in one DC cannot be selected into another.
    let (_, bitmap, _) = dib_dc(&mut env, 2, 2, 32);
    assert_eq!(env.call("gdi32", "SelectObject", &[dst, bitmap]), 0);
}

fn stock_object_handle(i: u32) -> u32 {
    STOCK_BASE + 4 * i
}

#[test]
fn sixteen_bit_and_palette_bitmaps() {
    let mut env = TestEnv::new();
    let (dc16, _, bits16) = dib_dc(&mut env, 4, 2, 16);
    let green = env.call("gdi32", "CreateSolidBrush", &[0x0000_FF00]);
    env.call("gdi32", "SelectObject", &[dc16, green]);
    env.call("gdi32", "PatBlt", &[dc16, 0, 0, 4, 2, 0x00F0_0021]);
    assert_eq!(env.mem().read_u16(bits16).unwrap(), 0x03E0, "RGB555 green");
    // An 8-bit DIB with a palette, converted into a 32-bit bitmap.
    let bmi = bitmap_info(&mut env, 2, -1, 8, &[0x00_0000, 0x00FF_8000]);
    let bits = env.alloc(4);
    env.mem().write_bytes(bits, &[1, 0, 0, 0]).unwrap();
    let ddb = env.call("gdi32", "CreateDIBitmap", &[0, bmi, 4, bits, bmi, 0]);
    assert_ne!(ddb, 0);
    let dc = env.call("gdi32", "CreateCompatibleDC", &[0]);
    env.call("gdi32", "SelectObject", &[dc, ddb]);
    assert_eq!(env.call("gdi32", "GetPixel", &[dc, 0, 0]), 0x0000_80FF);
    assert_eq!(env.call("gdi32", "GetPixel", &[dc, 1, 0]), 0);
    // GetDIBits: first the header, then 24-bit rows bottom-up.
    let info = bitmap_info(&mut env, 0, 0, 0, &[]);
    assert_eq!(env.call("gdi32", "GetDIBits", &[dc, ddb, 0, 1, 0, info, 0]), 1);
    assert_eq!((env.u32_at(info + 4), env.u32_at(info + 8)), (2, 1));
    let out_info = bitmap_info(&mut env, 2, 1, 24, &[]);
    let out = env.alloc(8);
    assert_eq!(env.call("gdi32", "GetDIBits", &[dc, ddb, 0, 1, out, out_info, 0]), 1);
    assert_eq!(env.mem().read_bytes(out, 6).unwrap(), vec![0x00, 0x80, 0xFF, 0, 0, 0]);
    // GetObject on a DIB section reports the DIBSECTION.
    let (_, section, section_bits) = dib_dc(&mut env, 3, 5, 24);
    let obj = env.alloc(84);
    assert_eq!(env.call("gdi32", "GetObjectA", &[section, 84, obj]), 84);
    assert_eq!((env.u32_at(obj + 4), env.u32_at(obj + 8), env.u32_at(obj + 12)), (3, 5, 12));
    assert_eq!(env.mem().read_u16(obj + 18).unwrap(), 24);
    assert_eq!(env.u32_at(obj + 20), section_bits);
    assert_eq!(env.call("gdi32", "GetObjectA", &[section, 0, 0]), 24);
    assert_eq!(env.call("gdi32", "GetObjectA", &[stock_object_handle(0), 12, obj]), 12);
    assert_eq!(env.u32_at(obj + 4), 0x00FF_FFFF);
}

#[test]
fn lines_rectangles_text_and_device_caps() {
    let mut env = TestEnv::new();
    let (dc, _, bits) = dib_dc(&mut env, 10, 10, 32);
    let pen = env.call("gdi32", "CreatePen", &[0, 1, 0x0000_FF00]);
    env.call("gdi32", "SelectObject", &[dc, pen]);
    env.call("gdi32", "MoveToEx", &[dc, 0, 0, 0]);
    env.call("gdi32", "LineTo", &[dc, 5, 0]);
    assert_eq!(pixel32(&env, bits, 10, 4, 0), 0x00_FF00);
    assert_eq!(pixel32(&env, bits, 10, 5, 0), 0, "the end point is not drawn");
    let old = env.alloc(8);
    env.call("gdi32", "MoveToEx", &[dc, 1, 1, old]);
    assert_eq!(env.u32_at(old), 5);
    env.call("gdi32", "SelectObject", &[dc, stock_object_handle(0)]);
    env.call("gdi32", "Rectangle", &[dc, 2, 2, 8, 8]);
    assert_eq!(pixel32(&env, bits, 10, 2, 2), 0x00_FF00);
    assert_eq!(pixel32(&env, bits, 10, 4, 4), 0xFF_FFFF);
    let text = env.cstr("Hello");
    let size = env.alloc(8);
    env.call("gdi32", "GetTextExtentPoint32A", &[dc, text, 5, size]);
    assert!(env.u32_at(size) > 0 && env.u32_at(size + 4) > 0);
    let gui = stock_object_handle(17);
    env.call("gdi32", "SelectObject", &[dc, gui]);
    env.call("gdi32", "GetTextExtentPoint32A", &[dc, text, 5, size]);
    assert_eq!(env.u32_at(size + 4), 11);
    assert_eq!(env.call("gdi32", "SetBkMode", &[dc, 1]), 2);
    assert_eq!(env.call("gdi32", "SetTextColor", &[dc, 0x123456]), 0);
    assert_eq!(env.call("gdi32", "SetBkColor", &[dc, 0]), 0xFF_FFFF);
    assert_eq!(env.call("gdi32", "SetStretchBltMode", &[dc, 3]), 1);
    assert_eq!(env.call("gdi32", "GetDeviceCaps", &[dc, 12]), 32);
    assert_eq!(env.call("gdi32", "GetDeviceCaps", &[dc, 88]), 96);
    assert_ne!(env.call("gdi32", "GetDeviceCaps", &[dc, 38]) & 1, 0);
    // The gamma ramp is kept for the renderer, never applied to the display.
    let ramp = env.alloc(1536);
    assert_eq!(env.call("gdi32", "GetDeviceGammaRamp", &[dc, ramp]), 1);
    assert_eq!(env.mem().read_u16(ramp + 2 * 255).unwrap(), 0xFFFF);
    env.mem().write_u16(ramp + 2, 0x1234).unwrap();
    assert_eq!(env.call("gdi32", "SetDeviceGammaRamp", &[dc, ramp]), 1);
    assert_eq!(crate::host::surface::gamma_ramp().red[1], 0x1234);
    crate::host::surface::set_gamma_ramp(crate::host::surface::GammaRamp::identity());
    assert_eq!(env.call("gdi32", "DeleteDC", &[dc]), 1);
}

#[test]
fn window_dcs_draw_on_the_window_surface() {
    let mut env = TestEnv::new();
    let class = env.cstr("Static");
    let title = env.cstr("");
    let hwnd = env.call(
        "user32",
        "CreateWindowExA",
        &[0, class, title, user32::WS_POPUP | user32::WS_VISIBLE, 0, 0, 20, 10, 0, 0, 0, 0],
    );
    assert_ne!(hwnd, 0);
    let child = env.call(
        "user32",
        "CreateWindowExA",
        &[0, class, title, user32::WS_CHILD | user32::WS_VISIBLE, 10, 5, 5, 5, hwnd, 1, 0, 0],
    );
    let hdc = env.call("user32", "GetDC", &[child]);
    let rect = env.alloc(16);
    Rect::new(0, 0, 100, 100).write(env.mem(), rect).unwrap();
    env.call("user32", "FillRect", &[hdc, rect, user32::misc::COLOR_WINDOW + 1]);
    assert_eq!(env.call("user32", "ReleaseDC", &[child, hdc]), 1);
    let g = env.process.ui.gdi.lock().unwrap();
    let s = &g.surfaces[&hwnd];
    assert_eq!((s.width, s.height), (20, 10));
    let px = |x: i32, y: i32| s.pixels[(y * 20 + x) as usize];
    assert_eq!(px(10, 5), 0xFF_FFFF, "COLOR_WINDOW inside the child");
    assert_eq!(px(9, 5), 0, "clipped to the child");
    assert_eq!(px(15, 5), 0, "clipped to the child");
}
