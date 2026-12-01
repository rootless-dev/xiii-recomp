use super::*;
use crate::d3d8::resources::BufferKind;

#[test]
fn clear_fills_the_target_and_respects_rects_and_viewport() {
    let h = Harness::new(16, 8, true);
    h.clear(0x0011_2233);
    assert!(h.rgb().iter().all(|&p| p == 0x11_2233));
    // A rectangle clear, clipped to the viewport.
    h.dev.set_viewport(Viewport { x: 2, y: 2, width: 10, height: 4, min_z: 0.0, max_z: 1.0 });
    assert_eq!(h.dev.clear(&[Rect::new(0, 0, 4, 4)], CLEAR_TARGET, 0xffff_0000, 1.0, 0), D3D_OK);
    let px = h.rgb();
    for y in 0..8 {
        for x in 0..16 {
            let inside = (2..4).contains(&x) && (2..4).contains(&y);
            assert_eq!(px[y * 16 + x], if inside { 0xff_0000 } else { 0x11_2233 }, "({x},{y})");
        }
    }
    // Depth-only clears need a depth buffer.
    let no_depth = Harness::new(4, 4, false);
    assert_eq!(no_depth.dev.clear(&[], CLEAR_ZBUFFER, 0, 1.0, 0), D3DERR_INVALIDCALL);
}

#[test]
fn pretransformed_triangle_covers_pixel_centres_exactly() {
    let h = Harness::new(8, 8, false);
    h.clear(0);
    h.plain();
    h.dev.set_vertex_shader(FVF_RHW_COLOR);
    // A right triangle with edges through pixel corners: (0,0), (8,0), (0,8)
    // in pixel-edge coordinates. D3D covers pixel (x, y) when its centre
    // lies inside; centres exactly on the hypotenuse (x + y = 7) belong to
    // the triangle only under the top-left rule, which excludes this
    // bottom-right edge.
    let v = rhw_colored(&[(-0.5, -0.5, 0.5, 0xff00ff00), (7.5, -0.5, 0.5, 0xff00ff00), (-0.5, 7.5, 0.5, 0xff00ff00)]);
    assert_eq!(h.dev.draw_primitive_up(PT_TRIANGLELIST, 1, &v, 20), D3D_OK);
    let px = h.rgb();
    for y in 0..8u32 {
        for x in 0..8u32 {
            let expected = if x + y < 7 { 0x00ff00 } else { 0 };
            assert_eq!(px[(y * 8 + x) as usize], expected, "({x},{y})");
        }
    }
    // Vertices at integer coordinates are pixel centres: a quad from
    // (1,1) to (3,3) covers exactly the 2x2 pixels 1..3 (top-left rule).
    h.clear(0);
    let q = rhw_colored(&[(1.0, 1.0, 0.5, 0xffff0000), (3.0, 1.0, 0.5, 0xffff0000), (1.0, 3.0, 0.5, 0xffff0000), (3.0, 3.0, 0.5, 0xffff0000)]);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &q, 20);
    let px = h.rgb();
    for y in 0..8u32 {
        for x in 0..8u32 {
            let inside = (1..3).contains(&x) && (1..3).contains(&y);
            assert_eq!(px[(y * 8 + x) as usize], if inside { 0xff0000 } else { 0 }, "({x},{y})");
        }
    }
}

#[test]
fn transformed_geometry_uses_world_view_projection_and_viewport() {
    let h = Harness::new(16, 16, true);
    h.dev.clear(&[], CLEAR_TARGET | CLEAR_ZBUFFER, 0, 1.0, 0);
    h.plain();
    h.dev.set_render_state(rs::ZENABLE, 1);
    h.dev.set_vertex_shader(fvf::XYZ | fvf::DIFFUSE);
    // Orthographic projection of [-8,8]^2 with a translation in World.
    let mut proj = IDENTITY;
    proj[0] = 1.0 / 8.0;
    proj[5] = 1.0 / 8.0;
    proj[10] = 0.5;
    proj[14] = 0.5;
    let mut world = IDENTITY;
    world[12] = 4.0;
    h.dev.set_transform(TS_PROJECTION, &proj);
    h.dev.set_transform(TS_WORLD, &world);
    let tri = |z: f32, c: u32| {
        Verts::default().fs(&[-8.0, 8.0, z]).u(c).fs(&[0.0, 8.0, z]).u(c).fs(&[-8.0, -8.0, z]).u(c).fs(&[0.0, -8.0, z]).u(c).0
    };
    // Far quad then a nearer one: the nearer wins; then a farther one fails
    // the depth test.
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &tri(0.5, 0xff0000ff), 16);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &tri(-0.5, 0xff00ff00), 16);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &tri(0.9, 0xffff0000), 16);
    let px = h.rgb();
    // World x in [-4, 4] maps to pixels 4..12.
    for x in 0..16usize {
        let expected = if (4..12).contains(&x) { 0x00ff00 } else { 0 };
        assert_eq!(px[8 * 16 + x], expected, "x={x}");
    }
}

fn draw_textured(h: &Harness, tex: &Arc<Image>, w: f32, hgt: f32, s: (f32, f32, f32, f32)) {
    h.plain();
    h.dev.set_texture(0, Some(tex.clone()));
    h.dev.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
    h.dev.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
    h.dev.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
    h.dev.set_texture_stage_state(0, tss::ALPHAARG1, ta::TEXTURE);
    h.dev.set_vertex_shader(FVF_RHW_COLOR_TEX1);
    let q = textured_quad(0.0, 0.0, w, hgt, 0xffffffff, s.0, s.1, s.2, s.3);
    assert_eq!(h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &q, 28), D3D_OK);
}

/// Fills one level of a texture with raw bytes in its locked layout.
fn fill(h: &Harness, tex: &Arc<Image>, rows: &[&[u8]]) {
    let (ptr, pitch) = tex.lock(0, 0, None, 0).unwrap();
    for (i, row) in rows.iter().enumerate() {
        h.env.mem().write_bytes(ptr + i as u32 * pitch, row).unwrap();
    }
    tex.unlock(0, 0).unwrap();
}

#[test]
fn every_texture_format_samples_its_texels() {
    let h = Harness::new(2, 2, false);
    // 2x2 textures: expected ARGB of texels (0,0), (1,0), (0,1), (1,1).
    type Case = (u32, Vec<Vec<u8>>, [u32; 4]);
    let w16 = |v: [u16; 2]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let w32 = |v: [u32; 2]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let cases: Vec<Case> = vec![
        (fmt::A8R8G8B8, vec![w32([0x80ff0000, 0xff00ff00]), w32([0xff0000ff, 0x40ffffff])], [0x80ff0000, 0xff00ff00, 0xff0000ff, 0x40ffffff]),
        (fmt::X8R8G8B8, vec![w32([0x00ff0000, 0x0000ff00]), w32([0x000000ff, 0x00808080])], [0xffff0000, 0xff00ff00, 0xff0000ff, 0xff808080]),
        (fmt::R5G6B5, vec![w16([0xf800, 0x07e0]), w16([0x001f, 0xffff])], [0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffffff]),
        (fmt::A1R5G5B5, vec![w16([0xfc00, 0x03e0]), w16([0x801f, 0xffff])], [0xffff0000, 0x0000ff00, 0xff0000ff, 0xffffffff]),
        (fmt::A4R4G4B4, vec![w16([0xff00, 0x80f0]), w16([0x400f, 0xffff])], [0xffff0000, 0x8800ff00, 0x440000ff, 0xffffffff]),
        (fmt::L8, vec![vec![0x00, 0x40], vec![0x80, 0xff]], [0xff000000, 0xff404040, 0xff808080, 0xffffffff]),
        (fmt::A8, vec![vec![0x00, 0x40], vec![0x80, 0xff]], [0x00000000, 0x40000000, 0x80000000, 0xff000000]),
        (fmt::A8L8, vec![vec![0x10, 0x20, 0x30, 0x40], vec![0x50, 0x60, 0x70, 0x80]], [0x20101010, 0x40303030, 0x60505050, 0x80707070]),
    ];
    for (format, rows, expected) in cases {
        let tex = h.dev.create_image(ImageKind::Texture, 2, 2, 1, 0, format, POOL_MANAGED).unwrap();
        let slices: Vec<&[u8]> = rows.iter().map(|r| r.as_slice()).collect();
        fill(&h, &tex, &slices);
        h.dev.set_render_state(rs::ALPHABLENDENABLE, 0);
        // Render the alpha channel too: the A8R8G8B8 back buffer keeps it.
        let ha = Harness::with_format(2, 2, false, fmt::A8R8G8B8);
        let tex2 = ha.dev.create_image(ImageKind::Texture, 2, 2, 1, 0, format, POOL_MANAGED).unwrap();
        fill(&ha, &tex2, &slices);
        draw_textured(&ha, &tex2, 2.0, 2.0, (0.0, 0.0, 1.0, 1.0));
        let px = ha.pixels();
        for i in 0..4 {
            assert_near(px[i], expected[i], 2);
        }
        let _ = tex;
    }
}

#[test]
fn dxt_textures_decode_on_the_gpu() {
    let h = Harness::with_format(4, 4, false, fmt::A8R8G8B8);
    // DXT1 block: color0 = red (0xf800), color1 = blue (0x001f), indices:
    // row 0 all 0 (red), row 1 all 1 (blue), row 2 all 2 (2/3 red + 1/3
    // blue), row 3 all 3 (1/3 red + 2/3 blue).
    let dxt1 = [0x00, 0xf8, 0x1f, 0x00, 0x00, 0x55, 0xaa, 0xff];
    let tex = h.dev.create_image(ImageKind::Texture, 4, 4, 1, 0, fmt::DXT1, POOL_MANAGED).unwrap();
    fill(&h, &tex, &[&dxt1]);
    draw_textured(&h, &tex, 4.0, 4.0, (0.0, 0.0, 1.0, 1.0));
    let px = h.pixels();
    assert_near(px[0], 0xffff0000, 2);
    assert_near(px[4], 0xff0000ff, 2);
    assert_near(px[8], 0xffaa0055, 3);
    assert_near(px[12], 0xff5500aa, 3);
    // DXT3: explicit 4-bit alpha (0x8 everywhere) and an all-white colour
    // block; DXT5: alpha endpoints 255/0 with index 1 (alpha 0) everywhere.
    let mut dxt3 = vec![0x88u8; 8];
    dxt3.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]);
    let tex3 = h.dev.create_image(ImageKind::Texture, 4, 4, 1, 0, fmt::DXT3, POOL_MANAGED).unwrap();
    fill(&h, &tex3, &[&dxt3]);
    draw_textured(&h, &tex3, 4.0, 4.0, (0.0, 0.0, 1.0, 1.0));
    assert_near(h.pixels()[5], 0x88ffffff, 2);
    let dxt5 = [0xff, 0x00, 0x49, 0x92, 0x24, 0x49, 0x92, 0x24, 0xe0, 0x07, 0xe0, 0x07, 0, 0, 0, 0];
    let tex5 = h.dev.create_image(ImageKind::Texture, 4, 4, 1, 0, fmt::DXT5, POOL_MANAGED).unwrap();
    fill(&h, &tex5, &[&dxt5]);
    draw_textured(&h, &tex5, 4.0, 4.0, (0.0, 0.0, 1.0, 1.0));
    assert_near(h.pixels()[5], 0x0000ff00, 2);
}

#[test]
fn filters_and_address_modes() {
    let h = Harness::new(8, 1, false);
    let tex = h.texture_argb(2, 1, &[0xff000000, 0xffffffff]);
    // Point sampling of 2 texels stretched over 4 pixels, repeated twice
    // with WRAP, then mirrored and clamped.
    let check = |addr: u32, expected: [u32; 8]| {
        h.dev.set_texture_stage_state(0, tss::ADDRESSU, addr);
        draw_textured(&h, &tex, 8.0, 1.0, (0.0, 0.0, 2.0, 1.0));
        let px = h.rgb();
        assert_eq!(px, expected.to_vec(), "address mode {addr}");
    };
    let (b, w) = (0, 0xffffff);
    check(TADDRESS_WRAP, [b, b, w, w, b, b, w, w]);
    check(TADDRESS_MIRROR, [b, b, w, w, w, w, b, b]);
    check(TADDRESS_CLAMP, [b, b, w, w, w, w, w, w]);
    // Linear filtering blends neighbouring texels: one texel per two pixels
    // puts the pixel centres a quarter texel from the texel centres.
    h.dev.set_texture_stage_state(0, tss::ADDRESSU, TADDRESS_CLAMP);
    h.dev.set_texture_stage_state(0, tss::MAGFILTER, TEXF_LINEAR);
    h.dev.set_texture_stage_state(0, tss::MINFILTER, TEXF_LINEAR);
    draw_textured(&h, &tex, 4.0, 1.0, (0.0, 0.0, 1.0, 1.0));
    let px = h.rgb();
    assert_near(px[0], 0x000000, 1);
    assert_near(px[1], 0x404040, 2);
    assert_near(px[2], 0xbfbfbf, 2);
    assert_near(px[3], 0xffffff, 1);
}

fn blend_factor(f: u32, src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    let one = [1.0; 4];
    match f {
        blend::ZERO => [0.0; 4],
        blend::ONE => one,
        blend::SRCCOLOR => src,
        blend::INVSRCCOLOR => src.map(|v| 1.0 - v),
        blend::SRCALPHA => [src[3]; 4],
        blend::INVSRCALPHA => [1.0 - src[3]; 4],
        blend::DESTALPHA => [dst[3]; 4],
        blend::INVDESTALPHA => [1.0 - dst[3]; 4],
        blend::DESTCOLOR => dst,
        blend::INVDESTCOLOR => dst.map(|v| 1.0 - v),
        blend::SRCALPHASAT => {
            let s = src[3].min(1.0 - dst[3]);
            [s, s, s, 1.0]
        }
        _ => unreachable!(),
    }
}

fn to_floats(c: u32) -> [f32; 4] {
    color_to_floats(c)
}

fn from_floats(c: [f32; 4]) -> u32 {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    b(c[3]) << 24 | b(c[0]) << 16 | b(c[1]) << 8 | b(c[2])
}

#[test]
fn every_blend_factor_pair_and_blend_op() {
    let h = Harness::with_format(1, 1, false, fmt::A8R8G8B8);
    let dst = 0x8040a0c0u32;
    let src = 0x60c08020u32;
    let factors = blend::ZERO..=blend::SRCALPHASAT;
    for s in factors.clone() {
        for d in factors.clone() {
            h.clear(dst);
            h.plain();
            h.dev.set_vertex_shader(FVF_RHW_COLOR);
            h.dev.set_render_state(rs::ALPHABLENDENABLE, 1);
            h.dev.set_render_state(rs::SRCBLEND, s);
            h.dev.set_render_state(rs::DESTBLEND, d);
            h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 1.0, 1.0, src), 20);
            let (sf, df) = (to_floats(src), to_floats(dst));
            let fs = blend_factor(s, sf, df);
            let fd = blend_factor(d, sf, df);
            let mut out = [0f32; 4];
            for i in 0..4 {
                // D3D applies the alpha flavour of colour factors to alpha.
                let (a_s, a_d) = if i == 3 {
                    (alpha_of(s, sf, df), alpha_of(d, sf, df))
                } else {
                    (fs[i], fd[i])
                };
                out[i] = sf[i] * a_s + df[i] * a_d;
            }
            assert_near(h.pixels()[0], from_floats(out), 2);
        }
    }
    // BOTHSRCALPHA and the blend operations.
    let cases: [(u32, fn(f32, f32, f32) -> f32); 5] = [
        (BLENDOP_ADD, |s: f32, d: f32, a: f32| s * a + d * (1.0 - a)),
        (BLENDOP_SUBTRACT, |s: f32, d: f32, a: f32| s * a - d * (1.0 - a)),
        (BLENDOP_REVSUBTRACT, |s: f32, d: f32, a: f32| d * (1.0 - a) - s * a),
        (BLENDOP_MIN, |s: f32, d: f32, _a: f32| s.min(d)),
        (BLENDOP_MAX, |s: f32, d: f32, _a: f32| s.max(d)),
    ];
    for (op, f) in cases {
        h.clear(dst);
        h.dev.set_render_state(rs::SRCBLEND, blend::BOTHSRCALPHA);
        h.dev.set_render_state(rs::BLENDOP, op);
        h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 1.0, 1.0, src), 20);
        let (sf, df) = (to_floats(src), to_floats(dst));
        let out = [f(sf[0], df[0], sf[3]), f(sf[1], df[1], sf[3]), f(sf[2], df[2], sf[3]), 0.0];
        let got = h.pixels()[0];
        assert_near(got & 0xffffff, from_floats(out) & 0xffffff, 2);
    }
}

fn alpha_of(f: u32, s: [f32; 4], d: [f32; 4]) -> f32 {
    match f {
        blend::SRCCOLOR => s[3],
        blend::INVSRCCOLOR => 1.0 - s[3],
        blend::DESTCOLOR => d[3],
        blend::INVDESTCOLOR => 1.0 - d[3],
        blend::SRCALPHASAT => 1.0,
        other => blend_factor(other, s, d)[3],
    }
}

#[test]
fn alpha_test_functions() {
    let h = Harness::new(4, 1, false);
    let alphas = [0x00u32, 0x7f, 0x80, 0xff];
    let expect = |func: u32, a: u32| match func {
        CMP_NEVER => false,
        CMP_LESS => a < 0x80,
        CMP_EQUAL => a == 0x80,
        CMP_LESSEQUAL => a <= 0x80,
        CMP_GREATER => a > 0x80,
        CMP_NOTEQUAL => a != 0x80,
        CMP_GREATEREQUAL => a >= 0x80,
        _ => true,
    };
    for func in CMP_NEVER..=CMP_ALWAYS {
        h.clear(0);
        h.plain();
        h.dev.set_vertex_shader(FVF_RHW_COLOR);
        h.dev.set_render_state(rs::ALPHATESTENABLE, 1);
        h.dev.set_render_state(rs::ALPHAREF, 0x80);
        h.dev.set_render_state(rs::ALPHAFUNC, func);
        for (x, a) in alphas.iter().enumerate() {
            let q = quad(x as f32, 0.0, x as f32 + 1.0, 1.0, a << 24 | 0xffffff);
            h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &q, 20);
        }
        let px = h.rgb();
        for (x, a) in alphas.iter().enumerate() {
            assert_eq!(px[x] != 0, expect(func, *a), "func {func} alpha {a:#x}");
        }
    }
}

#[test]
fn depth_functions_and_stencil_operations() {
    let h = Harness::new(1, 1, true);
    for func in CMP_NEVER..=CMP_ALWAYS {
        h.dev.clear(&[], CLEAR_TARGET | CLEAR_ZBUFFER, 0, 0.5, 0);
        h.plain();
        h.dev.set_vertex_shader(FVF_RHW_COLOR);
        h.dev.set_render_state(rs::ZENABLE, 1);
        h.dev.set_render_state(rs::ZFUNC, func);
        for (z, c) in [(0.25f32, 0xff0000ffu32), (0.5, 0xff00ff00), (0.75, 0xffff0000)] {
            h.dev.set_render_state(rs::ZWRITEENABLE, 0);
            let q = rhw_colored(&[(-0.5, -0.5, z, c), (0.5, -0.5, z, c), (-0.5, 0.5, z, c), (0.5, 0.5, z, c)]);
            h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &q, 20);
        }
        // The last quad passing the test against the cleared 0.5 wins.
        let expected = match func {
            CMP_NEVER => 0,
            CMP_LESS => 0x0000ff,
            CMP_EQUAL => 0x00ff00,
            CMP_LESSEQUAL => 0x00ff00,
            CMP_GREATER | CMP_NOTEQUAL | CMP_GREATEREQUAL | CMP_ALWAYS => 0xff0000,
            _ => unreachable!(),
        };
        assert_eq!(h.rgb()[0], expected, "zfunc {func}");
    }
    // Stencil: write 3 with REPLACE, increment, then draw only where == 4.
    let h = Harness::new(2, 1, true);
    h.dev.clear(&[], CLEAR_TARGET | CLEAR_ZBUFFER | CLEAR_STENCIL, 0, 1.0, 1);
    h.plain();
    h.dev.set_vertex_shader(FVF_RHW_COLOR);
    h.dev.set_render_state(rs::STENCILENABLE, 1);
    h.dev.set_render_state(rs::STENCILFUNC, CMP_ALWAYS);
    h.dev.set_render_state(rs::STENCILPASS, STENCILOP_REPLACE);
    h.dev.set_render_state(rs::STENCILREF, 3);
    h.dev.set_render_state(rs::COLORWRITEENABLE, 0);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 1.0, 1.0, 0xffffffff), 20);
    h.dev.set_render_state(rs::STENCILPASS, STENCILOP_INCR);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 2.0, 1.0, 0xffffffff), 20);
    h.dev.set_render_state(rs::COLORWRITEENABLE, 0xf);
    h.dev.set_render_state(rs::STENCILPASS, STENCILOP_KEEP);
    h.dev.set_render_state(rs::STENCILFUNC, CMP_EQUAL);
    h.dev.set_render_state(rs::STENCILREF, 4);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 2.0, 1.0, 0xffffffff), 20);
    assert_eq!(h.rgb(), vec![0xffffff, 0]);
    // Clearing the stencil to 2 and testing NOTEQUAL 2 draws nothing.
    h.dev.clear(&[], CLEAR_TARGET | CLEAR_STENCIL, 0, 1.0, 2);
    h.dev.set_render_state(rs::STENCILFUNC, CMP_NOTEQUAL);
    h.dev.set_render_state(rs::STENCILREF, 2);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 2.0, 1.0, 0xffffffff), 20);
    assert_eq!(h.rgb(), vec![0, 0]);
}

/// Orthographic projection mapping eye z in [0, 100] to depth [0, 1] and
/// [-1, 1] in x/y to the viewport, with w = eye z (perspective-like w for
/// fog) when `perspective`.
fn fog_projection(perspective: bool) -> Matrix {
    if perspective {
        // Standard D3D perspective with near 1, far 100 and 90 degrees.
        let (n, f) = (1.0f32, 100.0f32);
        [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, f / (f - n), 1.0, 0.0, 0.0, -n * f / (f - n), 0.0]
    } else {
        let mut m = IDENTITY;
        m[10] = 0.01;
        m
    }
}

#[test]
fn vertex_and_table_fog() {
    for table in [false, true] {
        let h = Harness::new(4, 4, false);
        h.clear(0);
        h.plain();
        h.dev.set_vertex_shader(fvf::XYZ | fvf::DIFFUSE);
        h.dev.set_transform(TS_PROJECTION, &fog_projection(true));
        h.dev.set_render_state(rs::FOGENABLE, 1);
        h.dev.set_render_state(rs::FOGCOLOR, 0x0000ff);
        h.dev.set_render_state(rs::FOGSTART, 10f32.to_bits());
        h.dev.set_render_state(rs::FOGEND, 30f32.to_bits());
        if table {
            h.dev.set_render_state(rs::FOGTABLEMODE, FOG_LINEAR);
        } else {
            h.dev.set_render_state(rs::FOGVERTEXMODE, FOG_LINEAR);
        }
        // A quad at eye depth 20 filling the view: fog factor 0.5.
        let z = 20.0;
        let v = Verts::default()
            .fs(&[-z, z, z])
            .u(0xffff0000)
            .fs(&[z, z, z])
            .u(0xffff0000)
            .fs(&[-z, -z, z])
            .u(0xffff0000)
            .fs(&[z, -z, z])
            .u(0xffff0000)
            .0;
        assert_eq!(h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v, 16), D3D_OK);
        assert_near(h.rgb()[5], 0x800080, 2);
        // Exponential table fog: density 0.05 at distance 20 -> exp(-1).
        if table {
            h.dev.set_render_state(rs::FOGTABLEMODE, FOG_EXP);
            h.dev.set_render_state(rs::FOGDENSITY, 0.05f32.to_bits());
            h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v, 16);
            let f = (-1.0f32).exp();
            let expected = from_floats([f, 0.0, 1.0 - f, 1.0]) & 0xffffff;
            assert_near(h.rgb()[5], expected, 2);
        }
    }
}

/// Draws one pixel through a single texture stage with the given op and
/// arguments; the texture is `tex_color`, diffuse is `diffuse`, specular
/// is `specular` and the texture factor `tfactor`.
fn stage_result(h: &Harness, setup: &dyn Fn(&Device)) -> u32 {
    h.clear(0);
    h.plain();
    let tex = h.texture_argb(1, 1, &[0x80c08040]);
    h.dev.set_texture(0, Some(tex.clone()));
    h.dev.set_texture(1, Some(tex));
    h.dev.set_render_state(rs::TEXTUREFACTOR, 0x40204080);
    h.dev.set_vertex_shader(fvf::XYZRHW | fvf::DIFFUSE | fvf::SPECULAR | 0x100);
    for s in 0..2 {
        h.dev.set_texture_stage_state(s, tss::COLOROP, top::DISABLE);
        h.dev.set_texture_stage_state(s, tss::ALPHAOP, top::DISABLE);
    }
    setup(&h.dev);
    let v = Verts::default();
    let mut v = v;
    for (x, y) in [(-0.5f32, -0.5f32), (0.5, -0.5), (-0.5, 0.5), (0.5, 0.5)] {
        v = v.fs(&[x, y, 0.5, 1.0]).u(0xc0804020).u(0x30102030).fs(&[0.5, 0.5]);
    }
    assert_eq!(h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v.0, 32), D3D_OK);
    h.pixels()[0]
}

#[test]
fn texture_stage_operations_match_d3d_formulas() {
    let h = Harness::with_format(1, 1, false, fmt::A8R8G8B8);
    let tex = to_floats(0x80c08040);
    let dif = to_floats(0xc0804020);
    let tf = to_floats(0x40204080);
    let spec = to_floats(0x30102030);
    let sat = |v: [f32; 4]| v.map(|x| x.clamp(0.0, 1.0));
    let per = |a: [f32; 4], b: [f32; 4], f: &dyn Fn(f32, f32) -> f32| [f(a[0], b[0]), f(a[1], b[1]), f(a[2], b[2]), f(a[3], b[3])];
    let ops: Vec<(u32, [f32; 4])> = vec![
        (top::SELECTARG1, tex),
        (top::SELECTARG2, dif),
        (top::MODULATE, per(tex, dif, &|a, b| a * b)),
        (top::MODULATE2X, per(tex, dif, &|a, b| a * b * 2.0)),
        (top::MODULATE4X, per(tex, dif, &|a, b| a * b * 4.0)),
        (top::ADD, per(tex, dif, &|a, b| a + b)),
        (top::ADDSIGNED, per(tex, dif, &|a, b| a + b - 0.5)),
        (top::ADDSIGNED2X, per(tex, dif, &|a, b| (a + b - 0.5) * 2.0)),
        (top::SUBTRACT, per(tex, dif, &|a, b| a - b)),
        (top::ADDSMOOTH, per(tex, dif, &|a, b| a + b - a * b)),
        (top::BLENDDIFFUSEALPHA, per(tex, dif, &|a, b| a * dif[3] + b * (1.0 - dif[3]))),
        (top::BLENDTEXTUREALPHA, per(tex, dif, &|a, b| a * tex[3] + b * (1.0 - tex[3]))),
        (top::BLENDFACTORALPHA, per(tex, dif, &|a, b| a * tf[3] + b * (1.0 - tf[3]))),
        (top::BLENDTEXTUREALPHAPM, per(tex, dif, &|a, b| a + b * (1.0 - tex[3]))),
        (top::BLENDCURRENTALPHA, per(tex, dif, &|a, b| a * dif[3] + b * (1.0 - dif[3]))),
        (top::MODULATEALPHA_ADDCOLOR, per(tex, dif, &|a, b| a + tex[3] * b)),
        (top::MODULATECOLOR_ADDALPHA, per(tex, dif, &|a, b| a * b + tex[3])),
        (top::MODULATEINVALPHA_ADDCOLOR, per(tex, dif, &|a, b| (1.0 - tex[3]) * b + a)),
        (top::MODULATEINVCOLOR_ADDALPHA, per(tex, dif, &|a, b| (1.0 - a) * b + tex[3])),
    ];
    for (op, expected) in ops {
        let got = stage_result(&h, &|d| {
            d.set_texture_stage_state(0, tss::COLOROP, op);
            d.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
            d.set_texture_stage_state(0, tss::COLORARG2, ta::DIFFUSE);
            d.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
            d.set_texture_stage_state(0, tss::ALPHAARG1, ta::DIFFUSE);
        });
        let e = sat(expected);
        assert_near(got & 0xffffff, from_floats(e) & 0xffffff, 2);
        assert_eq!(got >> 24, 0xc0, "op {op} alpha");
    }
    // DOTPRODUCT3 replicates to alpha.
    let got = stage_result(&h, &|d| {
        d.set_texture_stage_state(0, tss::COLOROP, top::DOTPRODUCT3);
        d.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
        d.set_texture_stage_state(0, tss::COLORARG2, ta::DIFFUSE);
        d.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::ALPHAARG1, ta::TEXTURE);
    });
    let dp = (4.0 * ((tex[0] - 0.5) * (dif[0] - 0.5) + (tex[1] - 0.5) * (dif[1] - 0.5) + (tex[2] - 0.5) * (dif[2] - 0.5))).clamp(0.0, 1.0);
    assert_near(got, from_floats([dp; 4]), 2);
    // MULTIPLYADD and LERP use ARG0; texture factor, specular, complement
    // and alpha replicate arguments; a second stage reads CURRENT and TEMP.
    let got = stage_result(&h, &|d| {
        d.set_texture_stage_state(0, tss::COLOROP, top::MULTIPLYADD);
        d.set_texture_stage_state(0, tss::COLORARG0, ta::SPECULAR);
        d.set_texture_stage_state(0, tss::COLORARG1, ta::TFACTOR);
        d.set_texture_stage_state(0, tss::COLORARG2, ta::DIFFUSE | ta::COMPLEMENT);
        d.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::ALPHAARG1, ta::TFACTOR);
    });
    let e = sat([spec[0] + tf[0] * (1.0 - dif[0]), spec[1] + tf[1] * (1.0 - dif[1]), spec[2] + tf[2] * (1.0 - dif[2]), tf[3]]);
    assert_near(got, from_floats(e), 2);
    let got = stage_result(&h, &|d| {
        d.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE | ta::ALPHAREPLICATE);
        d.set_texture_stage_state(0, tss::RESULTARG, ta::TEMP);
        d.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::ALPHAARG1, ta::TEXTURE);
        d.set_texture_stage_state(1, tss::COLOROP, top::LERP);
        d.set_texture_stage_state(1, tss::COLORARG0, ta::TEMP);
        d.set_texture_stage_state(1, tss::COLORARG1, ta::TFACTOR);
        d.set_texture_stage_state(1, tss::COLORARG2, ta::CURRENT);
        d.set_texture_stage_state(1, tss::ALPHAOP, top::SELECTARG1);
        d.set_texture_stage_state(1, tss::ALPHAARG1, ta::CURRENT);
    });
    d_reset(&h);
    let a = tex[3];
    let e = [a * tf[0] + (1.0 - a) * dif[0], a * tf[1] + (1.0 - a) * dif[1], a * tf[2] + (1.0 - a) * dif[2], dif[3]];
    assert_near(got, from_floats(e), 2);
}

fn d_reset(h: &Harness) {
    h.dev.set_texture_stage_state(0, tss::RESULTARG, ta::CURRENT);
}

#[test]
fn specular_add_and_bump_env_map() {
    let h = Harness::with_format(2, 1, false, fmt::A8R8G8B8);
    let got = stage_result(&h, &|d| {
        d.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::COLORARG1, ta::DIFFUSE);
        d.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::ALPHAARG1, ta::DIFFUSE);
        d.set_render_state(rs::SPECULARENABLE, 1);
    });
    h.dev.set_render_state(rs::SPECULARENABLE, 0);
    assert_near(got, 0xc0906050, 2);

    // Stage 0 is a V8U8 bump map with (du, dv) = (+0.5, 0) everywhere;
    // stage 1 samples a 2x1 black/white texture: the bump moves stage 1's
    // coordinate half a texture to the right.
    let bump = h.dev.create_image(ImageKind::Texture, 1, 1, 1, 0, fmt::V8U8, POOL_MANAGED).unwrap();
    fill(&h, &bump, &[&[64, 0]]);
    let env = h.texture_argb(2, 1, &[0xff000000, 0xffffffff]);
    h.clear(0);
    h.plain();
    h.dev.set_texture(0, Some(bump));
    h.dev.set_texture(1, Some(env));
    h.dev.set_texture_stage_state(0, tss::COLOROP, top::BUMPENVMAP);
    h.dev.set_texture_stage_state(0, tss::BUMPENVMAT00, 1f32.to_bits());
    h.dev.set_texture_stage_state(0, tss::BUMPENVMAT11, 1f32.to_bits());
    h.dev.set_texture_stage_state(1, tss::COLOROP, top::SELECTARG1);
    h.dev.set_texture_stage_state(1, tss::COLORARG1, ta::TEXTURE);
    h.dev.set_texture_stage_state(1, tss::ADDRESSU, TADDRESS_CLAMP);
    h.dev.set_texture_stage_state(1, tss::TEXCOORDINDEX, 0);
    h.dev.set_vertex_shader(FVF_RHW_COLOR_TEX1);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &textured_quad(0.0, 0.0, 2.0, 1.0, 0xffffffff, 0.0, 0.0, 1.0, 1.0), 28);
    assert_eq!(h.rgb(), vec![0xffffff, 0xffffff]);
}

/// Draws a lit quad in the z = 10 plane spanning [-1,1]^2 with normal
/// (0,0,-1) facing the camera, under an identity view and a perspective
/// projection; returns the centre pixel.
fn lit_quad(h: &Harness, light: Light, material: Material, ambient: u32) -> u32 {
    h.clear(0);
    h.dev.set_render_state(rs::LIGHTING, 1);
    h.dev.set_render_state(rs::CULLMODE, CULL_NONE);
    h.dev.set_render_state(rs::AMBIENT, ambient);
    h.dev.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
    h.dev.set_texture_stage_state(0, tss::COLORARG1, ta::DIFFUSE);
    h.dev.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
    h.dev.set_texture_stage_state(0, tss::ALPHAARG1, ta::DIFFUSE);
    h.dev.set_transform(TS_PROJECTION, &fog_projection(true));
    h.dev.set_light(0, light);
    h.dev.light_enable(0, true);
    h.dev.set_material(material);
    h.dev.set_vertex_shader(fvf::XYZ | fvf::NORMAL);
    let mut v = Verts::default();
    for (x, y) in [(-10.0f32, 10.0f32), (10.0, 10.0), (-10.0, -10.0), (10.0, -10.0)] {
        v = v.fs(&[x, y, 10.0, 0.0, 0.0, -1.0]);
    }
    assert_eq!(h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v.0, 24), D3D_OK);
    h.rgb()[(h.height / 2 * h.width + h.width / 2) as usize]
}

#[test]
fn lighting_with_each_light_type() {
    let h = Harness::new(4, 4, false);
    let material = Material {
        diffuse: ColorValue::rgba(1.0, 0.5, 0.25, 1.0),
        ambient: ColorValue::rgba(0.2, 0.2, 0.2, 1.0),
        ..Default::default()
    };
    // Directional light hitting the quad at 60 degrees: N.L = 0.5.
    let dir = Light {
        kind: LIGHT_DIRECTIONAL,
        diffuse: ColorValue::rgba(1.0, 1.0, 1.0, 1.0),
        direction: [0.0, -(3f32.sqrt()) / 2.0, 0.5],
        ..Default::default()
    };
    let got = lit_quad(&h, dir, material, 0xff808080);
    let amb = 0.2 * 128.0 / 255.0;
    let expected = from_floats([amb + 0.5, amb + 0.25, amb + 0.125, 1.0]) & 0xffffff;
    assert_near(got, expected, 2);
    // Point light straight in front of the quad: every vertex is at the
    // same distance sqrt(200 + 100) and sees the same N.L.
    let point = Light {
        kind: LIGHT_POINT,
        diffuse: ColorValue::rgba(1.0, 1.0, 1.0, 1.0),
        position: [0.0, 0.0, 0.0],
        range: 100.0,
        attenuation0: 0.5,
        attenuation1: 0.0,
        attenuation2: 0.0,
        ..Default::default()
    };
    let d = (300f32).sqrt();
    let ndl = 10.0 / d;
    let got = lit_quad(&h, point, material, 0);
    assert_near(got, from_floats([2.0 * ndl, ndl, 0.5 * ndl, 1.0]) & 0xffffff, 2);
    // Out of range: black.
    let got = lit_quad(&h, Light { range: 5.0, ..point }, material, 0);
    assert_eq!(got, 0);
    // Spot light at the camera pointing at the quad: the corners are at
    // 54.7 degrees from the axis, inside the outer cone (phi = 150 deg) and
    // outside the inner cone (theta = 10 deg) with falloff 1.
    let spot = Light {
        kind: LIGHT_SPOT,
        direction: [0.0, 0.0, 1.0],
        theta: 10f32.to_radians(),
        phi: 150f32.to_radians(),
        falloff: 1.0,
        attenuation0: 1.0,
        ..point
    };
    let rho = 10.0 / d;
    let (ct, cp) = ((5f32).to_radians().cos(), (75f32).to_radians().cos());
    let s = (rho - cp) / (ct - cp);
    let got = lit_quad(&h, spot, material, 0);
    assert_near(got, from_floats([ndl * s, 0.5 * ndl * s, 0.25 * ndl * s, 1.0]) & 0xffffff, 2);
}

#[test]
fn texture_coordinate_generation_and_transforms() {
    // A 2x2 texture whose quadrants are distinguishable.
    let h = Harness::new(2, 2, false);
    let tex = h.texture_argb(2, 2, &[0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffffff]);
    let draw = |tci: u32, transform: Option<Matrix>, normal: [f32; 3], z: f32| {
        h.clear(0);
        h.plain();
        h.dev.set_texture(0, Some(tex.clone()));
        h.dev.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
        h.dev.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
        h.dev.set_texture_stage_state(0, tss::ADDRESSU, TADDRESS_CLAMP);
        h.dev.set_texture_stage_state(0, tss::ADDRESSV, TADDRESS_CLAMP);
        h.dev.set_texture_stage_state(0, tss::TEXCOORDINDEX, tci);
        match transform {
            Some(m) => {
                h.dev.set_transform(TS_TEXTURE0, &m);
                h.dev.set_texture_stage_state(0, tss::TEXTURETRANSFORMFLAGS, 2);
            }
            None => {
                h.dev.set_texture_stage_state(0, tss::TEXTURETRANSFORMFLAGS, 0);
            }
        }
        h.dev.set_vertex_shader(fvf::XYZ | fvf::NORMAL | 0x100);
        let mut v = Verts::default();
        for (x, y) in [(-1.0f32, 1.0f32), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)] {
            v = v.fs(&[x, y, z]).fs(&normal).fs(&[0.25, 0.25]);
        }
        h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v.0, 32);
        h.rgb()
    };
    // Pass-through coordinates (0.25, 0.25): the red texel everywhere.
    assert!(draw(0, None, [0.0, 0.0, -1.0], 0.5).iter().all(|&p| p == 0xff0000));
    // A texture matrix translating by (0.5, 0) through the third row (the
    // D3D convention for 2D coordinates): the green texel.
    let mut m = IDENTITY;
    m[8] = 0.5;
    assert!(draw(0, Some(m), [0.0, 0.0, -1.0], 0.5).iter().all(|&p| p == 0x00ff00));
    // Camera-space normal (0.75, 0.75, 0) used as (u, v): the white texel.
    assert!(draw(TCI_CAMERASPACENORMAL, None, [0.75, 0.75, 0.0], 0.5).iter().all(|&p| p == 0xffffff));
    // Camera-space position, scaled by 0.25 and offset by 0.5: the screen
    // quadrants map to the texture quadrants, flipped vertically because
    // camera y points up.
    let mut m = IDENTITY;
    m[0] = 0.25;
    m[5] = -0.25;
    m[12] = 0.5;
    m[13] = 0.5;
    assert_eq!(draw(TCI_CAMERASPACEPOSITION, Some(m), [0.0, 0.0, -1.0], 0.5), vec![0xff0000, 0x00ff00, 0x0000ff, 0xffffff]);
    // Reflection of the view direction of a corner, (+-1,+-1,1)/sqrt(3),
    // off the normal (0,0,-1) is (+-1,+-1,-1)/sqrt(3): z = -0.577 at every
    // corner, and u = v = -z selects the white texel. Off the normal
    // (1,0,0) it is (-+1,+-1,1)/sqrt(3): u = v = -0.577 clamps to red.
    let mut m = [0.0; 16];
    m[8] = -1.0;
    m[9] = -1.0;
    m[15] = 1.0;
    let px = draw(TCI_CAMERASPACEREFLECTIONVECTOR, Some(m), [1.0, 0.0, 0.0], 1.0);
    assert!(px.iter().all(|&p| p == 0xff0000), "{px:x?}");
    let px = draw(TCI_CAMERASPACEREFLECTIONVECTOR, Some(m), [0.0, 0.0, -1.0], 1.0);
    assert!(px.iter().all(|&p| p == 0xffffff), "{px:x?}");
}

#[test]
fn primitive_types_including_fans_and_points() {
    let h = Harness::new(8, 8, false);
    let count = |px: &[u32]| px.iter().filter(|&&p| p != 0).count();
    let draw = |pt: u32, prims: u32, pts: &[(f32, f32)]| {
        h.clear(0);
        h.plain();
        h.dev.set_vertex_shader(FVF_RHW_COLOR);
        let v: Vec<(f32, f32, f32, u32)> = pts.iter().map(|&(x, y)| (x, y, 0.5, 0xffffffff)).collect();
        assert_eq!(h.dev.draw_primitive_up(pt, prims, &rhw_colored(&v), 20), D3D_OK);
        h.rgb()
    };
    let px = draw(PT_POINTLIST, 3, &[(1.0, 1.0), (5.0, 2.0), (3.0, 6.0)]);
    assert_eq!(count(&px), 3);
    assert_ne!(px[8 + 1], 0);
    assert_ne!(px[2 * 8 + 5], 0);
    let px = draw(PT_LINELIST, 1, &[(0.0, 3.0), (8.0, 3.0)]);
    assert_eq!(count(&px), 8);
    assert!((0..8).all(|x| px[3 * 8 + x] != 0));
    let px = draw(PT_LINESTRIP, 2, &[(0.0, 0.0), (0.0, 8.0), (8.0, 8.0)]);
    assert!(count(&px) >= 8);
    // A fan of 4 triangles around the centre covers the whole target, like
    // the equivalent triangle list.
    let fan = [(3.5, 3.5), (-0.5, -0.5), (7.5, -0.5), (7.5, 7.5), (-0.5, 7.5), (-0.5, -0.5)];
    assert_eq!(count(&draw(PT_TRIANGLEFAN, 4, &fan)), 64);
    let strip = [(-0.5, -0.5), (7.5, -0.5), (-0.5, 7.5), (7.5, 7.5)];
    assert_eq!(count(&draw(PT_TRIANGLESTRIP, 2, &strip)), 64);
    // Indexed fan through user pointers.
    h.clear(0);
    let verts = rhw_colored(&[(-0.5, -0.5, 0.5, !0), (7.5, -0.5, 0.5, !0), (7.5, 7.5, 0.5, !0), (-0.5, 7.5, 0.5, !0)]);
    let idx: Vec<u8> = [0u16, 1, 2, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
    h.dev.draw_indexed_primitive_up(PT_TRIANGLEFAN, 0, 4, 2, &idx, fmt::INDEX16, &verts, 20);
    assert_eq!(count(&h.rgb()), 64);
    // Point sprites cover POINTSIZE pixels with texture coordinates.
    h.clear(0);
    h.dev.set_render_state(rs::POINTSPRITEENABLE, 1);
    h.dev.set_render_state(rs::POINTSIZE, 4f32.to_bits());
    let tex = h.texture_argb(2, 2, &[0xffff0000, 0xff00ff00, 0xff0000ff, 0xffffffff]);
    h.dev.set_texture(0, Some(tex));
    h.dev.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
    h.dev.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
    h.dev.draw_primitive_up(PT_POINTLIST, 1, &rhw_colored(&[(3.5, 3.5, 0.5, !0)]), 20);
    let px = h.rgb();
    assert_eq!(count(&px), 16);
    assert_eq!(px[2 * 8 + 2], 0xff0000);
    assert_eq!(px[5 * 8 + 5], 0xffffff);
}

#[test]
fn dynamic_buffers_with_discard_and_nooverwrite() {
    let h = Harness::new(4, 1, false);
    h.clear(0);
    h.plain();
    let stride = 20;
    let vb = h.dev.create_buffer(BufferKind::Vertex, stride * 8, USAGE_DYNAMIC | USAGE_WRITEONLY, FVF_RHW_COLOR, POOL_DEFAULT).unwrap();
    let ib = h.dev.create_buffer(BufferKind::Index, 12 * 2, USAGE_DYNAMIC | USAGE_WRITEONLY, fmt::INDEX16, POOL_DEFAULT).unwrap();
    h.dev.set_vertex_shader(FVF_RHW_COLOR);
    h.dev.set_stream_source(0, Some(vb.clone()), stride);
    // First quad with DISCARD, drawn; then the second appended with
    // NOOVERWRITE and drawn; then a DISCARD that overwrites the first quad's
    // memory must not change what was already drawn.
    let mem = h.env.mem();
    let p = vb.lock(0, stride * 4, LOCK_DISCARD).unwrap();
    mem.write_bytes(p, &quad(0.0, 0.0, 1.0, 1.0, 0xffff0000)).unwrap();
    vb.unlock().unwrap();
    assert_eq!(h.dev.draw_primitive(PT_TRIANGLESTRIP, 0, 2), D3D_OK);
    let p = vb.lock(stride * 4, stride * 4, LOCK_NOOVERWRITE).unwrap();
    mem.write_bytes(p, &quad(1.0, 0.0, 2.0, 1.0, 0xff00ff00)).unwrap();
    vb.unlock().unwrap();
    assert_eq!(h.dev.draw_primitive(PT_TRIANGLESTRIP, 4, 2), D3D_OK);
    let p = vb.lock(0, 0, LOCK_DISCARD).unwrap();
    mem.write_bytes(p, &quad(2.0, 0.0, 3.0, 1.0, 0xff0000ff)).unwrap();
    vb.unlock().unwrap();
    // Indexed draw of the new quad as a list with a base vertex offset.
    let p = ib.lock(0, 0, LOCK_DISCARD).unwrap();
    let idx: Vec<u8> = [0u16, 1, 2, 2, 1, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
    mem.write_bytes(p + 2, &idx).unwrap();
    ib.unlock().unwrap();
    h.dev.set_indices(Some(ib.clone()), 0);
    assert_eq!(h.dev.draw_indexed_primitive(PT_TRIANGLELIST, 0, 4, 1, 2), D3D_OK);
    assert_eq!(h.rgb(), vec![0xff0000, 0x00ff00, 0x0000ff, 0]);
    // A static buffer re-uploads after a later lock.
    let sb = h.dev.create_buffer(BufferKind::Vertex, stride * 4, 0, FVF_RHW_COLOR, POOL_MANAGED).unwrap();
    let p = sb.lock(0, 0, 0).unwrap();
    mem.write_bytes(p, &quad(3.0, 0.0, 4.0, 1.0, 0xffffffff)).unwrap();
    sb.unlock().unwrap();
    h.dev.set_stream_source(0, Some(sb.clone()), stride);
    h.dev.draw_primitive(PT_TRIANGLESTRIP, 0, 2);
    let p = sb.lock(0, 0, 0).unwrap();
    mem.write_bytes(p, &quad(0.0, 0.0, 1.0, 1.0, 0xff808080)).unwrap();
    sb.unlock().unwrap();
    h.dev.draw_primitive(PT_TRIANGLESTRIP, 0, 2);
    assert_eq!(h.rgb(), vec![0x808080, 0x00ff00, 0x0000ff, 0xffffff]);
}

#[test]
fn render_to_texture_and_back_buffer_lock() {
    let h = Harness::new(4, 4, true);
    let rt = h.dev.create_image(ImageKind::Texture, 2, 2, 1, USAGE_RENDERTARGET, fmt::R5G6B5, POOL_DEFAULT).unwrap();
    let back = h.dev.render_target();
    let depth = h.dev.depth_stencil();
    // Render into the texture: left column red, right column blue.
    assert_eq!(h.dev.set_render_target(Some(SurfaceRef::whole(rt.clone())), None), D3D_OK);
    assert_eq!(h.dev.viewport().width, 2);
    h.clear(0xff0000ff);
    h.plain();
    h.dev.set_vertex_shader(FVF_RHW_COLOR);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 1.0, 2.0, 0xffff0000), 20);
    // Locking the render target reads the GPU result into the R5G6B5 layout.
    let (ptr, pitch) = rt.lock(0, 0, None, LOCK_READONLY).unwrap();
    assert_eq!(h.env.mem().read_u16(ptr).unwrap(), 0xf800);
    assert_eq!(h.env.mem().read_u16(ptr + 2).unwrap(), 0x001f);
    assert_eq!(h.env.mem().read_u16(ptr + pitch + 2).unwrap(), 0x001f);
    rt.unlock(0, 0).unwrap();
    // Then sample it on the back buffer.
    assert_eq!(h.dev.set_render_target(Some(back), depth), D3D_OK);
    h.dev.clear(&[], CLEAR_TARGET | CLEAR_ZBUFFER, 0, 1.0, 0);
    draw_textured(&h, &rt, 4.0, 4.0, (0.0, 0.0, 1.0, 1.0));
    let px = h.rgb();
    assert_eq!(px[0], 0xff0000);
    assert_eq!(px[3], 0x0000ff);
    assert_eq!(px[15], 0x0000ff);
    // Back buffer lock (screenshots): X8R8G8B8 bytes B, G, R, X.
    let bb = h.dev.back_buffer();
    h.dev.finish();
    let (ptr, _) = bb.lock(0, 0, None, LOCK_READONLY).unwrap();
    assert_eq!(h.env.mem().read_u32(ptr).unwrap() & 0xffffff, 0xff0000);
    bb.unlock(0, 0).unwrap();
}

/// A render target without alpha samples as opaque even when it was never
/// cleared (the game's comic insets render into an X8R8G8B8 texture that
/// only gets depth clears, then blend it over the screen by its alpha).
#[test]
fn render_targets_without_alpha_sample_opaque() {
    let h = Harness::new(2, 2, true);
    let back = h.dev.render_target();
    let depth = h.dev.depth_stencil();
    let rt = h.dev.create_image(ImageKind::Texture, 2, 2, 1, USAGE_RENDERTARGET, fmt::X8R8G8B8, POOL_DEFAULT).unwrap();
    assert_eq!(h.dev.set_render_target(Some(SurfaceRef::whole(rt.clone())), None), D3D_OK);
    h.plain();
    h.dev.set_vertex_shader(FVF_RHW_COLOR);
    h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &quad(0.0, 0.0, 2.0, 2.0, 0x00ff0000), 20);
    assert_eq!(h.dev.set_render_target(Some(back), depth), D3D_OK);
    h.clear(0xff0000ff);
    h.dev.set_render_state(rs::ALPHABLENDENABLE, 1);
    h.dev.set_render_state(rs::SRCBLEND, blend::SRCALPHA);
    h.dev.set_render_state(rs::DESTBLEND, blend::INVSRCALPHA);
    draw_textured(&h, &rt, 2.0, 2.0, (0.0, 0.0, 1.0, 1.0));
    h.dev.set_render_state(rs::ALPHABLENDENABLE, 0);
    assert_eq!(h.rgb(), vec![0xff0000; 4]);
}

/// As in Direct3D 8 (and Wine's tests of it): a viewport must fit in the
/// current render target, whatever the back buffer size.
#[test]
fn viewport_must_fit_the_current_render_target() {
    let h = Harness::new(8, 6, true);
    let full = Viewport { x: 0, y: 0, width: 8, height: 6, min_z: 0.0, max_z: 1.0 };
    assert_eq!(h.dev.set_viewport(full), D3D_OK);
    assert_eq!(h.dev.set_viewport(Viewport { x: 1, ..full }), D3DERR_INVALIDCALL);
    let back = h.dev.render_target();
    let depth = h.dev.depth_stencil();
    let rt = h.dev.create_image(ImageKind::Texture, 4, 4, 1, USAGE_RENDERTARGET, fmt::A8R8G8B8, POOL_DEFAULT).unwrap();
    assert_eq!(h.dev.set_render_target(Some(SurfaceRef::whole(rt)), None), D3D_OK);
    assert_eq!(h.dev.set_viewport(full), D3DERR_INVALIDCALL);
    assert_eq!(h.dev.viewport().width, 4, "the rejected viewport is not kept");
    assert_eq!(h.dev.set_render_target(Some(back), depth), D3D_OK);
    assert_eq!(h.dev.set_viewport(full), D3D_OK);
}

#[test]
fn cube_maps_sample_the_face_of_the_direction() {
    let h = Harness::new(1, 1, false);
    let cube = h.dev.create_image(ImageKind::Cube, 1, 1, 1, 0, fmt::X8R8G8B8, POOL_MANAGED).unwrap();
    let colors = [0xff0000u32, 0x00ff00, 0x0000ff, 0xffff00, 0x00ffff, 0xff00ff];
    for (face, c) in colors.iter().enumerate() {
        let (ptr, _) = cube.lock(face as u32, 0, None, 0).unwrap();
        h.env.mem().write_u32(ptr, *c).unwrap();
        cube.unlock(face as u32, 0).unwrap();
    }
    for (face, dir) in [[1.0f32, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]].iter().enumerate() {
        h.clear(0);
        h.plain();
        h.dev.set_texture(0, Some(cube.clone()));
        h.dev.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
        h.dev.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
        h.dev.set_vertex_shader(fvf::XYZRHW | 0x100 | 1 << 16);
        let mut v = Verts::default();
        for (x, y) in [(-0.5f32, -0.5f32), (0.5, -0.5), (-0.5, 0.5), (0.5, 0.5)] {
            v = v.fs(&[x, y, 0.5, 1.0]).fs(dir);
        }
        h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v.0, 28);
        assert_eq!(h.rgb()[0], colors[face], "face {face}");
    }
}

#[test]
fn vertex_shader_outline_like_the_game() {
    // The game's outline shader (vs.1.0): extrude the position along the
    // normal by c4.w, transform by c0..c3, colour from c4.
    let h = Harness::new(8, 8, false);
    h.clear(0);
    h.plain();
    const TEMP: u32 = 0;
    const INPUT: u32 = 1 << 28;
    const CONST: u32 = 2 << 28;
    const RAST: u32 = 4 << 28;
    const ATTR: u32 = 5 << 28;
    let dst = |t: u32, n: u32, mask: u32| 0x8000_0000 | t | mask << 16 | n;
    let src = |t: u32, n: u32, sw: u32| 0x8000_0000 | t | sw << 16 | n;
    let xyzw = 0xe4;
    let (x, y, z, w) = (0x00, 0x55, 0xaa, 0xff);
    let code = vec![
        0xfffe_0100,
        1, dst(TEMP, 1, 0xf), src(INPUT, 1, xyzw), // mov r1, v1
        8, dst(TEMP, 1, 0x8), src(TEMP, 1, xyzw), src(TEMP, 1, xyzw), // dp3 r1.w, r1.xyz, r1.xyz
        7, dst(TEMP, 0, 0x1), src(TEMP, 1, w), // rsq r0.x, r1.w
        5, dst(TEMP, 1, 0xf), src(TEMP, 1, xyzw), src(TEMP, 0, x), // mul r1, r1, r0.x
        4, dst(TEMP, 0, 0x7), src(TEMP, 1, xyzw), src(CONST, 4, w), src(INPUT, 0, xyzw), // mad r0.xyz, r1.xyz, c4.www, v0.xyz
        5, dst(TEMP, 1, 0xf), src(TEMP, 0, x), src(CONST, 0, xyzw), // mul r1, r0.xxxx, c0
        4, dst(TEMP, 1, 0xf), src(TEMP, 0, y), src(CONST, 1, xyzw), src(TEMP, 1, xyzw), // mad r1, r0.yyyy, c1, r1
        4, dst(TEMP, 1, 0xf), src(TEMP, 0, z), src(CONST, 2, xyzw), src(TEMP, 1, xyzw), // mad r1, r0.zzzz, c2, r1
        4, dst(TEMP, 1, 0xf), src(INPUT, 0, w), src(CONST, 3, xyzw), src(TEMP, 1, xyzw), // mad r1, v0.wwww, c3, r1
        1, dst(RAST, 0, 0xf), src(TEMP, 1, xyzw), // mov oPos, r1
        1, dst(RAST, 1, 0x1), src(TEMP, 1, w), // mov oFog.x, r1.w
        1, dst(ATTR, 0, 0xf), src(CONST, 4, xyzw), // mov oD0, c4
        0x0000_ffff,
    ];
    // v0 = position (float3), v1 = normal (float3) from stream 0.
    let decl = [0x2000_0000, 0x4000_0000 | 2 << 16, 0x4000_0000 | 2 << 16 | 1, 0xffff_ffff];
    let handle = h.dev.create_vertex_shader(&decl, Some(&code)).unwrap();
    assert_eq!(handle & 1, 1);
    assert_eq!(h.dev.set_vertex_shader(handle), D3D_OK);
    // c0..c3 are matrix rows scaling x/y by 1/4 and placing z at 0.5;
    // c4 is the colour with the extrusion distance in w.
    let extrude = 2.0 * 2f32.sqrt();
    let consts = [[0.25, 0.0, 0.0, 0.0], [0.0, 0.25, 0.0, 0.0], [0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.5, 1.0], [1.0, 0.5, 0.0, extrude]];
    h.dev.set_vertex_shader_constants(0, &consts);
    // A quad of half-size 1 with diagonal normals: extruded by 2*sqrt(2)
    // along them its corners reach (+-3, +-3), i.e. NDC +-0.75, i.e. the
    // D3D screen square [1, 7): pixels 1..=6.
    let mut v = Verts::default();
    for (x, y) in [(-1.0f32, 1.0f32), (1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)] {
        v = v.fs(&[x, y, 0.0]).fs(&[x, y, 0.0]);
    }
    assert_eq!(h.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &v.0, 24), D3D_OK);
    let px = h.rgb();
    for py in 0..8usize {
        for pxx in 0..8usize {
            let inside = (1..7).contains(&pxx) && (1..7).contains(&py);
            if inside {
                assert_near(px[py * 8 + pxx], 0xff8000, 1);
            } else {
                assert_eq!(px[py * 8 + pxx], 0, "({pxx},{py})");
            }
        }
    }
}

#[test]
fn fixed_function_declaration_with_two_streams() {
    // Like D3DDrv's FShaderDeclaration shaders: no function, a position
    // and colour in stream 0, texture coordinates in stream 1, indexed
    // static buffers and a base vertex index.
    let h = Harness::new(4, 4, false);
    h.clear(0);
    h.plain();
    let decl = [
        0x2000_0000,              // STREAM(0)
        0x4000_0000 | 2 << 16,    // v0: FLOAT3 position
        0x4000_0000 | 4 << 16 | 5, // v5: D3DCOLOR diffuse
        0x2000_0001,              // STREAM(1)
        0x4000_0000 | 1 << 16 | 7, // v7: FLOAT2 texture coordinate 0
        0xffff_ffff,
    ];
    let handle = h.dev.create_vertex_shader(&decl, None).unwrap();
    assert_eq!(h.dev.set_vertex_shader(handle), D3D_OK);
    let mut proj = IDENTITY;
    proj[0] = 0.5;
    proj[5] = 0.5;
    h.dev.set_transform(TS_PROJECTION, &proj);
    let tex = h.texture_argb(2, 1, &[0xffff0000, 0xff00ff00]);
    h.dev.set_texture(0, Some(tex));
    h.dev.set_texture_stage_state(0, tss::COLOROP, top::MODULATE);
    h.dev.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
    h.dev.set_texture_stage_state(0, tss::COLORARG2, ta::DIFFUSE);
    // Two dummy vertices precede the quad: the base vertex index skips them.
    let mut s0 = Verts::default().fs(&[9.0, 9.0, 9.0]).u(0).fs(&[9.0, 9.0, 9.0]).u(0);
    let mut s1 = Verts::default().fs(&[0.0, 0.0, 0.0, 0.0]);
    for (x, y, u) in [(-2.0f32, 2.0f32, 0.0f32), (2.0, 2.0, 1.0), (-2.0, -2.0, 0.0), (2.0, -2.0, 1.0)] {
        s0 = s0.fs(&[x, y, 0.5]).u(0xff808080);
        s1 = s1.fs(&[u, 0.0]);
    }
    let mem = h.env.mem();
    let vb0 = h.dev.create_buffer(BufferKind::Vertex, s0.0.len() as u32, USAGE_WRITEONLY, 0, POOL_MANAGED).unwrap();
    let vb1 = h.dev.create_buffer(BufferKind::Vertex, s1.0.len() as u32, USAGE_WRITEONLY, 0, POOL_MANAGED).unwrap();
    let ib = h.dev.create_buffer(BufferKind::Index, 12, USAGE_WRITEONLY, fmt::INDEX16, POOL_MANAGED).unwrap();
    mem.write_bytes(vb0.lock(0, 0, 0).unwrap(), &s0.0).unwrap();
    vb0.unlock().unwrap();
    mem.write_bytes(vb1.lock(0, 0, 0).unwrap(), &s1.0).unwrap();
    vb1.unlock().unwrap();
    let idx: Vec<u8> = [0u16, 1, 2, 2, 1, 3].iter().flat_map(|i| i.to_le_bytes()).collect();
    mem.write_bytes(ib.lock(0, 0, 0).unwrap(), &idx).unwrap();
    ib.unlock().unwrap();
    h.dev.set_stream_source(0, Some(vb0), 16);
    h.dev.set_stream_source(1, Some(vb1), 8);
    h.dev.set_indices(Some(ib), 2);
    assert_eq!(h.dev.draw_indexed_primitive(PT_TRIANGLELIST, 0, 4, 0, 2), D3D_OK);
    let px = h.rgb();
    assert_near(px[0], 0x800000, 1);
    assert_near(px[1], 0x800000, 1);
    assert_near(px[2], 0x008000, 1);
    assert_near(px[15], 0x008000, 1);
}

#[test]
fn present_draws_into_an_attached_metal_layer() {
    use objc2_core_foundation::CGSize;
    use objc2_quartz_core::CAMetalLayer;
    let gpu = Gpu::shared().unwrap();
    let env = TestEnv::new();
    let hwnd = 0x5150;
    let params = PresentParameters {
        back_buffer_width: 8,
        back_buffer_height: 8,
        back_buffer_format: fmt::X8R8G8B8,
        device_window: hwnd,
        windowed: 1,
        ..Default::default()
    };
    let dev = Device::new(gpu, env.process.clone(), &params, hwnd, 0).unwrap();
    let layer = CAMetalLayer::new();
    layer.setDrawableSize(CGSize { width: 32.0, height: 24.0 });
    assert!(unsafe { crate::d3d8::attach_layer(hwnd, objc2::rc::Retained::as_ptr(&layer) as *mut std::ffi::c_void) });
    assert_eq!(dev.clear(&[], CLEAR_TARGET, 0xff336699, 1.0, 0), D3D_OK);
    let mut ramp = vec![0u16; 768];
    for (i, r) in ramp.iter_mut().enumerate() {
        *r = (65535 - (i % 256) * 257) as u16;
    }
    dev.set_gamma_ramp(&ramp);
    assert_eq!(dev.present(), D3D_OK);
    assert_eq!(dev.present(), D3D_OK);
    crate::d3d8::detach_layer(hwnd);
    dev.finish();
    assert_eq!(dev.stats().0, 2);
    // The back buffer itself is not affected by the gamma ramp.
    assert_eq!(dev.read_surface(&dev.render_target())[0] & 0xffffff, 0x336699);
}
