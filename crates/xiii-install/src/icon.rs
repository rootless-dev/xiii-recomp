//! App icons: the game's own icon, taken from the game folder at install
//! time, or a generated placeholder; written as an `.icns` file.
//!
//! The game's icon comes from an `.ico` file the store put next to the
//! game (GOG's `goggame-<id>.ico`) or from the icon resources of
//! `XIII.exe`. Of all the images found, the largest is scaled to every
//! size the `.icns` file holds: down with an area average, up by repeating
//! pixels, which keeps a small icon crisp instead of blurring it.

use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use icns::{IconFamily, IconType, PixelFormat};
use xiii_game::pe::{Image, RT_GROUP_ICON, RT_ICON, ResourceId};

/// A square or rectangular RGBA image, 8 bits per channel, rows top first,
/// alpha not premultiplied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Rgba {
    pub fn new(width: u32, height: u32) -> Self {
        Rgba { width, height, pixels: vec![0; (width * height * 4) as usize] }
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        self.pixels[i..i + 4].try_into().unwrap()
    }

    fn set(&mut self, x: u32, y: u32, rgba: [u8; 4]) {
        let i = ((y * self.width + x) * 4) as usize;
        self.pixels[i..i + 4].copy_from_slice(&rgba);
    }
}

/// One image of an icon file, with the colour depth it was stored with.
#[derive(Clone, Debug)]
pub struct IconImage {
    pub image: Rgba,
    pub bits_per_pixel: u16,
}

/// The images of an `.ico` file.
pub fn read_ico(bytes: &[u8]) -> Result<Vec<IconImage>> {
    let dir = ico::IconDir::read(Cursor::new(bytes)).context("reading the icon file")?;
    let mut images = Vec::new();
    for entry in dir.entries() {
        let Ok(decoded) = entry.decode() else { continue };
        images.push(IconImage {
            image: Rgba { width: decoded.width(), height: decoded.height(), pixels: decoded.into_rgba_data() },
            bits_per_pixel: entry.bits_per_pixel(),
        });
    }
    Ok(images)
}

/// The images of every icon group in an executable's resources.
pub fn read_pe_icons(image: &Image) -> Result<Vec<IconImage>> {
    let resources = image.resources()?;
    let icon_data = |id: u16| {
        resources.iter().find(|r| r.kind == ResourceId::Id(RT_ICON) && r.name == ResourceId::Id(id)).map(|r| &r.data)
    };
    let mut images = Vec::new();
    for group in resources.iter().filter(|r| r.kind == ResourceId::Id(RT_GROUP_ICON)) {
        let ico = ico_from_group(&group.data, icon_data)?;
        images.extend(read_ico(&ico)?);
    }
    Ok(images)
}

/// Rebuilds an `.ico` file from an icon group resource (`GRPICONDIR`,
/// whose entries name `RT_ICON` resources) and the icon resources.
fn ico_from_group<'a>(group: &[u8], icon_data: impl Fn(u16) -> Option<&'a Vec<u8>>) -> Result<Vec<u8>> {
    ensure!(group.len() >= 6, "icon group too short");
    let count = u16::from_le_bytes([group[4], group[5]]) as usize;
    ensure!(group.len() >= 6 + count * 14, "icon group truncated");
    let mut entries = Vec::new();
    for i in 0..count {
        let e = &group[6 + i * 14..6 + (i + 1) * 14];
        let id = u16::from_le_bytes([e[12], e[13]]);
        if let Some(data) = icon_data(id) {
            entries.push((&e[..12], data));
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + entries.len() * 16;
    for (header, data) in &entries {
        out.extend_from_slice(&header[..8]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += data.len();
    }
    for (_, data) in entries {
        out.extend_from_slice(data);
    }
    Ok(out)
}

/// The best image among `images`: the largest, then the deepest colours.
pub fn best(images: Vec<IconImage>) -> Option<Rgba> {
    images
        .into_iter()
        .max_by_key(|i| (i.image.width.min(i.image.height), i.bits_per_pixel))
        .map(|i| i.image)
}

/// Whether a file next to the game is the store's icon of the game (not,
/// say, the store's own logo).
fn is_game_ico(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".ico") && (name.starts_with("goggame-") || name.starts_with("xiii"))
}

/// The game's icon: the best image of the store's icon file in `root`, or
/// else of the executable's icon resources.
pub fn game_icon(root: &Path, exe: &Path) -> Option<Rgba> {
    let mut images = Vec::new();
    if let Ok(dir) = std::fs::read_dir(root) {
        for entry in dir.flatten() {
            if is_game_ico(&entry.file_name().to_string_lossy())
                && let Ok(bytes) = std::fs::read(entry.path())
            {
                images.extend(read_ico(&bytes).unwrap_or_default());
            }
        }
    }
    if images.is_empty()
        && let Ok(bytes) = std::fs::read(exe)
        && let Ok(image) = Image::parse("XIII.exe", &bytes)
    {
        images.extend(read_pe_icons(&image).unwrap_or_default());
    }
    best(images)
}

/// Scales a square image to `size` x `size` (a non-square one is centred
/// on a transparent square first).
pub fn resize(source: &Rgba, size: u32) -> Rgba {
    let source = squared(source);
    let n = source.width;
    let mut out = Rgba::new(size, size);
    if size >= n {
        for y in 0..size {
            for x in 0..size {
                out.set(x, y, source.pixel(x * n / size, y * n / size));
            }
        }
        return out;
    }
    // Area average over the source pixels each target pixel covers, with
    // colours weighted by alpha so transparent pixels do not darken edges.
    for y in 0..size {
        let (y0, y1) = (y * n / size, ((y + 1) * n).div_ceil(size));
        for x in 0..size {
            let (x0, x1) = (x * n / size, ((x + 1) * n).div_ceil(size));
            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = source.pixel(sx, sy);
                    let a = p[3] as u64;
                    sum[0] += p[0] as u64 * a;
                    sum[1] += p[1] as u64 * a;
                    sum[2] += p[2] as u64 * a;
                    sum[3] += a;
                    count += 1;
                }
            }
            let alpha = sum[3];
            let color = |c: u64| if alpha == 0 { 0 } else { (c / alpha) as u8 };
            out.set(x, y, [color(sum[0]), color(sum[1]), color(sum[2]), (alpha / count.max(1)) as u8]);
        }
    }
    out
}

fn squared(source: &Rgba) -> Rgba {
    if source.width == source.height {
        return source.clone();
    }
    let n = source.width.max(source.height);
    let mut out = Rgba::new(n, n);
    let (dx, dy) = ((n - source.width) / 2, (n - source.height) / 2);
    for y in 0..source.height {
        for x in 0..source.width {
            out.set(x + dx, y + dy, source.pixel(x, y));
        }
    }
    out
}

/// The icon types an `.icns` file gets, from 16 to 512 points.
const ICNS_TYPES: &[IconType] = &[
    IconType::RGBA32_16x16,
    IconType::RGBA32_16x16_2x,
    IconType::RGBA32_32x32,
    IconType::RGBA32_32x32_2x,
    IconType::RGBA32_128x128,
    IconType::RGBA32_128x128_2x,
    IconType::RGBA32_256x256,
    IconType::RGBA32_256x256_2x,
    IconType::RGBA32_512x512,
];

/// An `.icns` file with every size drawn by `render(pixels)`.
pub fn icns_with(render: impl Fn(u32) -> Rgba) -> Result<Vec<u8>> {
    let mut family = IconFamily::new();
    for &kind in ICNS_TYPES {
        let size = kind.pixel_width();
        let image = render(size);
        ensure!(image.width == size && image.height == size, "icon drawn at the wrong size");
        let image = icns::Image::from_data(PixelFormat::RGBA, size, size, image.pixels)?;
        family.add_icon_with_type(&image, kind)?;
    }
    let mut out = Vec::new();
    family.write(&mut out)?;
    Ok(out)
}

/// An `.icns` file made from `source`, scaled to every size.
pub fn icns_from(source: &Rgba) -> Result<Vec<u8>> {
    if source.width == 0 || source.height == 0 {
        bail!("empty icon image");
    }
    icns_with(|size| resize(source, size))
}

/// Colours of a generated placeholder icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placeholder {
    /// The game: "XIII" on red.
    Game,
    /// The installer: "XIII" and an arrow on blue.
    Installer,
}

/// A generated icon: the Roman numeral XIII on a rounded square, drawn at
/// `size` pixels with anti-aliased strokes.
pub fn placeholder(kind: Placeholder, size: u32) -> Rgba {
    let (top, bottom) = match kind {
        Placeholder::Game => ([0x9c, 0x1f, 0x1f], [0x4a, 0x0c, 0x0c]),
        Placeholder::Installer => ([0x2f, 0x6b, 0xa8], [0x15, 0x32, 0x52]),
    };
    let lift = if kind == Placeholder::Installer { 0.06 } else { 0.0 };
    // Strokes in unit coordinates: the X, then three I.
    let mut strokes: Vec<((f32, f32), (f32, f32))> = vec![
        ((0.22, 0.35 - lift), (0.40, 0.65 - lift)),
        ((0.40, 0.35 - lift), (0.22, 0.65 - lift)),
        ((0.52, 0.35 - lift), (0.52, 0.65 - lift)),
        ((0.64, 0.35 - lift), (0.64, 0.65 - lift)),
        ((0.76, 0.35 - lift), (0.76, 0.65 - lift)),
    ];
    if kind == Placeholder::Installer {
        strokes.push(((0.40, 0.70), (0.50, 0.78)));
        strokes.push(((0.50, 0.78), (0.60, 0.70)));
    }
    let s = size as f32;
    // The rounded square fills the Finder's icon grid: 10% margins.
    let (inset, radius, half_width) = (0.1 * s, 0.18 * s, 0.035 * s);
    let mut out = Rgba::new(size, size);
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let shape = rounded_square_coverage(px, py, inset, s - inset, radius);
            if shape <= 0.0 {
                continue;
            }
            let t = ((py - inset) / (s - 2.0 * inset)).clamp(0.0, 1.0);
            let mut color = [0f32; 3];
            for c in 0..3 {
                color[c] = top[c] as f32 * (1.0 - t) + bottom[c] as f32 * t;
            }
            let ink = strokes
                .iter()
                .map(|&((ax, ay), (bx, by))| {
                    let d = segment_distance(px, py, (ax * s, ay * s), (bx * s, by * s));
                    (half_width - d + 0.5).clamp(0.0, 1.0)
                })
                .fold(0f32, f32::max);
            for c in &mut color {
                *c = *c * (1.0 - ink) + 0xf4 as f32 * ink;
            }
            out.set(x, y, [color[0] as u8, color[1] as u8, color[2] as u8, (shape * 255.0) as u8]);
        }
    }
    out
}

/// How much of the pixel at (`x`, `y`) lies in the square from `lo` to `hi`
/// with corners rounded by `radius`.
fn rounded_square_coverage(x: f32, y: f32, lo: f32, hi: f32, radius: f32) -> f32 {
    let cx = x.clamp(lo + radius, hi - radius);
    let cy = y.clamp(lo + radius, hi - radius);
    let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
    (radius - d + 0.5).clamp(0.0, 1.0)
}

fn segment_distance(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx * dx + dy * dy;
    let t = if len == 0.0 { 0.0 } else { (((px - a.0) * dx + (py - a.1) * dy) / len).clamp(0.0, 1.0) };
    let (qx, qy) = (a.0 + t * dx, a.1 + t * dy);
    ((px - qx).powi(2) + (py - qy).powi(2)).sqrt()
}

/// The icon of a game bundle: the game's own when one can be read from the
/// game folder, the generated placeholder otherwise. Returns the `.icns`
/// bytes and whether the game's own icon was used.
pub fn game_icns(root: &Path, exe: &Path) -> Result<(Vec<u8>, bool)> {
    match game_icon(root, exe) {
        Some(icon) => Ok((icns_from(&icon)?, true)),
        None => Ok((icns_with(|size| placeholder(Placeholder::Game, size))?, false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xiii_game::pe_builder::PeBuilder;

    /// A 2x2 32-bit BMP icon image (`BITMAPINFOHEADER`, bottom-up rows,
    /// then a 1-bit AND mask padded to 4 bytes per row).
    fn bmp_icon_2x2(colors: [[u8; 4]; 4]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&40u32.to_le_bytes());
        data.extend_from_slice(&2i32.to_le_bytes());
        data.extend_from_slice(&4i32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&32u16.to_le_bytes());
        data.extend_from_slice(&[0; 24]);
        // Bottom row first; pixels are BGRA.
        for row in [2, 0] {
            for c in &colors[row..row + 2] {
                data.extend_from_slice(&[c[2], c[1], c[0], c[3]]);
            }
        }
        data.extend_from_slice(&[0; 8]);
        data
    }

    fn group(entries: &[(u8, u16, usize, u16)]) -> Vec<u8> {
        let mut g = vec![0, 0, 1, 0];
        g.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(size, bits, bytes, id) in entries {
            g.extend_from_slice(&[size, size, 0, 0]);
            g.extend_from_slice(&1u16.to_le_bytes());
            g.extend_from_slice(&bits.to_le_bytes());
            g.extend_from_slice(&(bytes as u32).to_le_bytes());
            g.extend_from_slice(&id.to_le_bytes());
        }
        g
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const CLEAR: [u8; 4] = [0, 0, 0, 0];

    #[test]
    fn executable_icon_resources_decode_to_rgba() {
        let bmp = bmp_icon_2x2([RED, GREEN, BLUE, CLEAR]);
        let exe = PeBuilder::new()
            .resource(RT_ICON, 1, 1033, &bmp)
            .resource(RT_GROUP_ICON, 128, 1033, &group(&[(2, 32, bmp.len(), 1)]))
            .build();
        let images = read_pe_icons(&Image::parse("XIII.exe", &exe).unwrap()).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].bits_per_pixel, 32);
        let image = &images[0].image;
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.pixel(0, 0), RED);
        assert_eq!(image.pixel(1, 0), GREEN);
        assert_eq!(image.pixel(0, 1), BLUE);
        assert_eq!(image.pixel(1, 1)[3], 0);
    }

    #[test]
    fn group_entries_without_their_image_are_skipped() {
        let bmp = bmp_icon_2x2([RED; 4]);
        let exe = PeBuilder::new()
            .resource(RT_ICON, 1, 1033, &bmp)
            .resource(RT_GROUP_ICON, 128, 1033, &group(&[(2, 32, bmp.len(), 1), (2, 32, bmp.len(), 9)]))
            .build();
        let images = read_pe_icons(&Image::parse("XIII.exe", &exe).unwrap()).unwrap();
        assert_eq!(images.len(), 1);
    }

    #[test]
    fn best_image_is_the_largest_then_the_deepest() {
        let image = |size, bits| IconImage { image: Rgba::new(size, size), bits_per_pixel: bits };
        let chosen = best(vec![image(32, 4), image(48, 8), image(48, 32), image(16, 32)]).unwrap();
        assert_eq!(chosen.width, 48);
        assert!(best(Vec::new()).is_none());
    }

    #[test]
    fn upscaling_repeats_pixels_and_downscaling_averages() {
        let mut source = Rgba::new(2, 2);
        source.set(0, 0, RED);
        source.set(1, 0, GREEN);
        source.set(0, 1, BLUE);
        source.set(1, 1, CLEAR);
        let big = resize(&source, 8);
        assert_eq!(big.pixel(3, 3), RED);
        assert_eq!(big.pixel(4, 3), GREEN);
        assert_eq!(big.pixel(7, 7)[3], 0);
        let small = resize(&source, 1);
        // Three opaque pixels of one colour each, one transparent: the
        // colours average without the transparent black.
        assert_eq!(small.pixel(0, 0), [85, 85, 85, 191]);
    }

    #[test]
    fn non_square_images_are_centred() {
        let mut wide = Rgba::new(2, 1);
        wide.set(0, 0, RED);
        wide.set(1, 0, RED);
        let out = resize(&wide, 2);
        assert_eq!(out.pixel(0, 0), RED);
        assert_eq!(out.pixel(0, 1)[3], 0);
    }

    #[test]
    fn icns_holds_every_size() {
        let bytes = icns_from(&bmp_icon_rgba()).unwrap();
        let family = IconFamily::read(Cursor::new(&bytes)).unwrap();
        assert_eq!(family.available_icons().len(), ICNS_TYPES.len());
        let decoded = family.get_icon_with_type(IconType::RGBA32_512x512).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (512, 512));
        // A pixel from the red corner survives the scaling.
        assert_eq!(&decoded.data()[..4], &RED);
    }

    fn bmp_icon_rgba() -> Rgba {
        let mut source = Rgba::new(2, 2);
        source.set(0, 0, RED);
        source.set(1, 0, GREEN);
        source.set(0, 1, BLUE);
        source.set(1, 1, RED);
        source
    }

    #[test]
    fn placeholder_is_opaque_inside_and_clear_outside() {
        for kind in [Placeholder::Game, Placeholder::Installer] {
            let icon = placeholder(kind, 64);
            assert_eq!(icon.pixel(0, 0)[3], 0, "corner outside the rounded square");
            assert_eq!(icon.pixel(32, 12)[3], 255, "inside the square");
            // A pixel on the first I stroke is light ink.
            let ink = icon.pixel((0.52 * 64.0) as u32, 32);
            assert!(ink[0] > 200 && ink[1] > 200 && ink[2] > 200, "{ink:?}");
        }
        assert_ne!(placeholder(Placeholder::Game, 32), placeholder(Placeholder::Installer, 32));
        assert!(!icns_with(|size| placeholder(Placeholder::Game, size)).unwrap().is_empty());
    }

    #[test]
    fn store_icon_files_are_recognised_by_name() {
        assert!(is_game_ico("goggame-1207658920.ico"));
        assert!(is_game_ico("XIII.ICO"));
        assert!(!is_game_ico("gog.ico"));
        assert!(!is_game_ico("support.ico"));
        assert!(!is_game_ico("goggame-1207658920.info"));
    }

    #[test]
    fn folder_without_icons_gets_the_placeholder() {
        let dir = std::env::temp_dir().join(format!("xiii-icon-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("XIII.exe");
        std::fs::write(&exe, PeBuilder::new().build()).unwrap();
        let (bytes, own) = game_icns(&dir, &exe).unwrap();
        assert!(!own);
        assert!(IconFamily::read(Cursor::new(&bytes)).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real game's icon, when `XIII_GAME_DIR` names a game folder.
    #[test]
    fn game_folder_icon_is_found() {
        let Some(dir) = std::env::var_os("XIII_GAME_DIR") else {
            eprintln!("XIII_GAME_DIR not set, skipping");
            return;
        };
        let root = Path::new(&dir);
        let system = xiii_game::find_dir_nocase(root, "system").unwrap();
        let exe = xiii_game::find_file_nocase(&system, "XIII.exe").unwrap();
        let icon = game_icon(root, &exe).expect("the game has an icon");
        assert!(icon.width >= 32);
        let (bytes, own) = game_icns(root, &exe).unwrap();
        assert!(own);
        assert!(!bytes.is_empty());
    }
}
