//! Rebuilds the installed game tree from a folder of disc images.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::disc::{Disc, DiscEntry};
use crate::ishield::{Cabinet, ReadSeek};

const HEADER_NAME: &str = "data1.hdr";
/// Disc folders the installer copies verbatim next to the cabinet contents.
const LOOSE_DIRS: [&str; 1] = ["Sounds/"];

pub struct DiscSet {
    pub discs: Vec<Disc>,
}

impl DiscSet {
    /// Opens every `.bin`/`.iso` image found under `root`.
    pub fn open(root: &Path) -> Result<Self> {
        let mut images = Vec::new();
        collect_images(root, &mut images, 0)?;
        images.sort();
        ensure!(!images.is_empty(), "no .bin or .iso images under {}", root.display());
        let discs = images
            .iter()
            .map(|image| Disc::open(image))
            .collect::<Result<Vec<_>>>()?;
        Ok(DiscSet { discs })
    }

    fn find(&self, path: &str) -> Option<(&Disc, &DiscEntry)> {
        self.discs
            .iter()
            .find_map(|disc| disc.find(path).map(|entry| (disc, entry)))
    }

    pub fn cabinet(&self) -> Result<Cabinet> {
        let (disc, entry) = self
            .find(HEADER_NAME)
            .with_context(|| format!("{HEADER_NAME} not found on any disc"))?;
        let mut hdr = Vec::new();
        disc.reader(entry)?.read_to_end(&mut hdr)?;
        Cabinet::parse(&hdr)
    }

    fn open_volume(&self, volume: u16) -> Result<Box<dyn ReadSeek>> {
        let name = format!("data{volume}.cab");
        let (disc, entry) = self
            .find(&name)
            .with_context(|| format!("{name} not found on any disc"))?;
        Ok(Box::new(disc.reader(entry)?))
    }
}

pub struct Summary {
    pub files: usize,
    pub bytes: u64,
}

pub const LANGUAGES: [&str; 3] = ["English", "French", "Spanish"];
/// Groups that only serve the Windows installer.
const INSTALLER_GROUPS: [&str; 2] = ["Register", "Common Trailers"];

/// Whether a file group belongs to the game itself in the chosen language.
/// Installer internals are named `<...>` or `[...]`.
fn is_game_group(group: &str, language: &str) -> bool {
    if group.is_empty() || group.starts_with(['<', '[']) || INSTALLER_GROUPS.contains(&group) {
        return false;
    }
    LANGUAGES
        .iter()
        .all(|other| *other == language || !group.starts_with(other))
}

/// Extracts the cabinet set and the loose disc folders into `out`.
pub fn extract(set: &DiscSet, language: &str, out: &Path) -> Result<Summary> {
    ensure!(
        LANGUAGES.contains(&language),
        "unknown language {language}; expected one of {LANGUAGES:?}"
    );
    let cabinet = set.cabinet()?;
    let mut summary = Summary { files: 0, bytes: 0 };
    let mut open = |volume: u16| set.open_volume(volume);

    for entry in cabinet.files.iter().filter(|e| e.is_valid() && !e.path.is_empty()) {
        let group = cabinet.group_of(entry).map_or("", |g| g.name.as_str());
        if !is_game_group(group, language) {
            continue;
        }
        let target = safe_join(out, &entry.path)?;
        let mut writer = create(&target)?;
        cabinet
            .extract(entry, &mut open, &mut writer)
            .with_context(|| format!("extracting {}", entry.path))?;
        writer.flush()?;
        summary.files += 1;
        summary.bytes += entry.expanded_size;
    }

    for disc in &set.discs {
        for entry in &disc.files {
            if !LOOSE_DIRS.iter().any(|dir| starts_with_ignore_case(&entry.path, dir)) {
                continue;
            }
            let target = safe_join(out, &entry.path)?;
            // The same file can ship on several discs.
            if fs::metadata(&target).is_ok_and(|m| m.len() == entry.size) {
                continue;
            }
            let mut writer = create(&target)?;
            io::copy(&mut disc.reader(entry)?, &mut writer)
                .with_context(|| format!("copying {}", entry.path))?;
            writer.flush()?;
            summary.files += 1;
            summary.bytes += entry.size;
        }
    }
    Ok(summary)
}

/// Extracts every cabinet entry with this file index into `out`, whatever its
/// file group, under the entry's base name. Diagnostic aid for files the
/// normal extraction skips (installer internals such as system drivers).
pub fn extract_entry(set: &DiscSet, index: usize, out: &Path) -> Result<PathBuf> {
    let cabinet = set.cabinet()?;
    let entry = cabinet
        .files
        .get(index)
        .filter(|e| e.is_valid())
        .with_context(|| format!("no valid cabinet entry {index}"))?;
    let name = entry.path.rsplit(['\\', '/']).next().unwrap_or_default();
    ensure!(!name.is_empty(), "cabinet entry {index} has no name");
    let target = safe_join(out, name)?;
    let mut writer = create(&target)?;
    let mut open = |volume: u16| set.open_volume(volume);
    cabinet
        .extract(entry, &mut open, &mut writer)
        .with_context(|| format!("extracting {}", entry.path))?;
    writer.flush()?;
    Ok(target)
}

fn create(target: &Path) -> Result<BufWriter<File>> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(target).with_context(|| format!("creating {}", target.display()))?;
    Ok(BufWriter::with_capacity(1 << 20, file))
}

/// Joins an archive path to `root`, refusing anything that would escape it.
fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut target = root.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => target.push(part),
            Component::CurDir => {}
            _ => bail!("unsafe path in archive: {relative}"),
        }
    }
    Ok(target)
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len() && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn collect_images(dir: &Path, images: &mut Vec<PathBuf>, depth: u32) -> Result<()> {
    if depth > 4 {
        return Ok(());
    }
    for item in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = item?.path();
        if path.is_dir() {
            collect_images(&path, images, depth + 1)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("bin") || e.eq_ignore_ascii_case("iso"))
        {
            images.push(path);
        }
    }
    Ok(())
}
