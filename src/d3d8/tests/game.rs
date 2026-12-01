//! Game-data test: decode a texture from the game's `.utx` packages, draw
//! it through the device and save the result as a PNG for inspection.
//! Runs only when `XIII_GAME_DIR` points at the extracted game.

use super::utex::Package;
use super::*;

/// `ETextureFormat` values of UE2 and the D3D format they upload as.
fn d3d_format(texf: u8) -> Option<u32> {
    match texf {
        3 => Some(fmt::DXT1),
        5 => Some(fmt::A8R8G8B8),
        7 => Some(fmt::DXT3),
        8 => Some(fmt::DXT5),
        9 => Some(fmt::L8),
        _ => None,
    }
}

fn save_png(path: &std::path::Path, w: u32, h: u32, argb: &[u32]) {
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    let rgba: Vec<u8> = argb.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8, 0xff]).collect();
    writer.write_image_data(&rgba).unwrap();
}

#[test]
fn game_texture_renders_through_the_device() {
    let Some(game) = std::env::var_os("XIII_GAME_DIR") else {
        eprintln!("XIII_GAME_DIR not set; skipping");
        return;
    };
    let dir = std::path::Path::new(&game).join("TexturesPC");
    let package_name = std::env::var("XIII_TEXTURE_PACKAGE").unwrap_or_else(|_| "MenuDemo.utx".into());
    let pkg = Package::parse(std::fs::read(dir.join(&package_name)).expect("texture package")).expect("package header");
    let mut summary = Vec::new();
    let mut chosen = None;
    for export in &pkg.exports {
        if pkg.class_name(export) != "Texture" || export.size == 0 {
            continue;
        }
        match pkg.texture(export) {
            Ok(t) => {
                let top = t.mips.first().map(|m| (m.width, m.height)).unwrap_or((0, 0));
                summary.push(format!("{} format {} {}x{} mips {}", t.name, t.format, top.0, top.1, t.mips.len()));
                let wanted = std::env::var("XIII_TEXTURE_NAME").ok();
                let good = d3d_format(t.format).is_some() && top.0 >= 64 && top.1 >= 64;
                if chosen.is_none() && good && wanted.as_deref().is_none_or(|n| n == t.name) {
                    chosen = Some(t);
                }
            }
            Err(e) => summary.push(format!("{}: {e}", export.name)),
        }
    }
    eprintln!("{package_name} (version {}): {} textures\n  {}", pkg.version, summary.len(), summary.join("\n  "));
    let tex = chosen.expect("a texture in a supported format");
    let format = d3d_format(tex.format).unwrap();
    let (w, h) = (tex.mips[0].width, tex.mips[0].height);

    let harness = Harness::new(w, h, false);
    let image = harness.dev.create_image(ImageKind::Texture, w, h, tex.mips.len() as u32, 0, format, POOL_MANAGED).unwrap();
    for (level, mip) in tex.mips.iter().enumerate().take(image.levels as usize) {
        let (ptr, pitch) = image.lock(0, level as u32, None, 0).unwrap();
        let info = image.info;
        let row = info.pitch(mip.width) as usize;
        let rows = info.rows(mip.height) as usize;
        assert!(mip.data.len() >= row * rows, "mip {level} holds {} bytes, expected {}", mip.data.len(), row * rows);
        for r in 0..rows {
            harness.env.mem().write_bytes(ptr + r as u32 * pitch, &mip.data[r * row..(r + 1) * row]).unwrap();
        }
        image.unlock(0, level as u32).unwrap();
    }
    harness.clear(0xff00ff);
    harness.plain();
    harness.dev.set_texture(0, Some(image));
    harness.dev.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
    harness.dev.set_texture_stage_state(0, tss::COLORARG1, ta::TEXTURE);
    harness.dev.set_vertex_shader(FVF_RHW_COLOR_TEX1);
    let q = textured_quad(0.0, 0.0, w as f32, h as f32, 0xffffffff, 0.0, 0.0, 1.0, 1.0);
    assert_eq!(harness.dev.draw_primitive_up(PT_TRIANGLESTRIP, 2, &q, 28), D3D_OK);
    let px = harness.pixels();
    let path = std::env::temp_dir().join(format!("xiii-d3d8-{}.png", tex.name));
    save_png(&path, w, h, &px);
    eprintln!("rendered {} ({}x{}, ETextureFormat {}) to {}", tex.name, w, h, tex.format, path.display());
    // The texture covers the target: no clear colour is left, and the image
    // is not a single flat colour.
    assert!(px.iter().all(|&p| p & 0xffffff != 0xff00ff));
    let first = px[0] & 0xffffff;
    assert!(px.iter().any(|&p| p & 0xffffff != first));
}
