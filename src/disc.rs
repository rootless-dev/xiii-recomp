//! Read-only access to ISO9660 file systems stored in raw CD images.
//!
//! Supports plain 2048-byte images and raw 2352-byte dumps (MODE1 and
//! MODE2 form 1), which is what `.bin/.cue` rips contain.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const LOGICAL_SECTOR: u64 = 2048;
const RAW_SYNC: [u8; 12] = [0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0];

#[derive(Clone, Copy, Debug)]
struct Layout {
    /// Physical bytes per sector in the image.
    sector: u64,
    /// Bytes of sync/header that precede user data in each sector.
    header: u64,
}

#[derive(Clone, Debug)]
pub struct DiscEntry {
    /// Path inside the disc, with `/` separators.
    pub path: String,
    pub lba: u32,
    pub size: u64,
}

pub struct Disc {
    image: PathBuf,
    layout: Layout,
    pub volume: String,
    /// Volume serial number as Windows' CD file system reports it: the
    /// bytewise sums of the mounted volume descriptor's dwords.
    pub serial: u32,
    pub files: Vec<DiscEntry>,
}

impl Disc {
    pub fn open(image: &Path) -> Result<Self> {
        let mut file = File::open(image).with_context(|| format!("opening {}", image.display()))?;
        let layout = detect_layout(&mut file)?;
        let mut disc = Disc {
            image: image.to_path_buf(),
            layout,
            volume: String::new(),
            serial: 0,
            files: Vec::new(),
        };
        disc.read_tree()
            .with_context(|| format!("reading ISO9660 tree of {}", image.display()))?;
        Ok(disc)
    }

    pub fn image(&self) -> &Path {
        &self.image
    }

    /// Case-insensitive lookup by full path inside the disc.
    pub fn find(&self, path: &str) -> Option<&DiscEntry> {
        self.files.iter().find(|e| e.path.eq_ignore_ascii_case(path))
    }

    pub fn reader(&self, entry: &DiscEntry) -> Result<EntryReader> {
        self.extent_reader(entry.lba, entry.size)
    }

    fn extent_reader(&self, lba: u32, size: u64) -> Result<EntryReader> {
        let file = File::open(&self.image)?;
        Ok(EntryReader {
            file: BufReader::with_capacity(1 << 20, file),
            layout: self.layout,
            lba: u64::from(lba),
            size,
            pos: 0,
            physical: 0,
        })
    }

    fn read_extent(&self, lba: u32, size: u64) -> Result<Vec<u8>> {
        let mut data = vec![0u8; size as usize];
        self.extent_reader(lba, size)?.read_exact(&mut data)?;
        Ok(data)
    }

    fn read_tree(&mut self) -> Result<()> {
        let mut root: Option<(u32, u64, bool)> = None;
        for lba in 16..64 {
            let vd = self.read_extent(lba, LOGICAL_SECTOR)?;
            if &vd[1..6] != b"CD001" || vd[0] == 255 {
                break;
            }
            let extent = (le32(&vd, 158), u64::from(le32(&vd, 166)));
            match vd[0] {
                1 if root.is_none() => {
                    self.volume = String::from_utf8_lossy(&vd[40..72]).trim().to_string();
                    self.serial = descriptor_serial(&vd);
                    root = Some((extent.0, extent.1, false));
                }
                // Joliet supplementary descriptor: long, case-preserving names.
                2 if matches!(&vd[88..91], b"%/@" | b"%/C" | b"%/E") => {
                    self.serial = descriptor_serial(&vd);
                    root = Some((extent.0, extent.1, true));
                }
                _ => {}
            }
        }
        let Some((lba, size, joliet)) = root else {
            bail!("no ISO9660 volume descriptor found");
        };
        self.walk(lba, size, "", joliet, 0)
    }

    fn walk(&mut self, lba: u32, size: u64, prefix: &str, joliet: bool, depth: u32) -> Result<()> {
        if depth > 32 {
            bail!("directory nesting too deep");
        }
        let data = self.read_extent(lba, size)?;
        let mut pos = 0usize;
        while pos < data.len() {
            let len = data[pos] as usize;
            if len == 0 {
                // Records never cross sectors; skip the padding.
                pos = (pos / LOGICAL_SECTOR as usize + 1) * LOGICAL_SECTOR as usize;
                continue;
            }
            if pos + len > data.len() || len < 34 {
                bail!("corrupt directory record");
            }
            let rec = &data[pos..pos + len];
            pos += len;
            let name_len = rec[32] as usize;
            let raw = &rec[33..33 + name_len];
            if raw == [0] || raw == [1] {
                continue;
            }
            let name = decode_name(raw, joliet);
            let path = format!("{prefix}{name}");
            let (child_lba, child_size) = (le32(rec, 2), u64::from(le32(rec, 10)));
            if rec[25] & 2 != 0 {
                self.walk(child_lba, child_size, &format!("{path}/"), joliet, depth + 1)?;
            } else {
                self.files.push(DiscEntry {
                    path,
                    lba: child_lba,
                    size: child_size,
                });
            }
        }
        Ok(())
    }
}

/// Each byte of the serial is the (wrapping) sum of the descriptor bytes at
/// the same position within every dword.
fn descriptor_serial(vd: &[u8]) -> u32 {
    let mut sums = [0u8; 4];
    for chunk in vd.chunks_exact(4) {
        for (sum, &b) in sums.iter_mut().zip(chunk) {
            *sum = sum.wrapping_add(b);
        }
    }
    u32::from_le_bytes(sums)
}

fn decode_name(raw: &[u8], joliet: bool) -> String {
    let name = if joliet {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        raw.iter().map(|&b| b as char).collect()
    };
    // Drop the ";1" version suffix.
    match name.split_once(';') {
        Some((base, _)) => base.to_string(),
        None => name,
    }
}

fn detect_layout(file: &mut File) -> Result<Layout> {
    let mut head = [0u8; 16];
    file.read_exact(&mut head)?;
    if head[..12] != RAW_SYNC {
        return Ok(Layout {
            sector: LOGICAL_SECTOR,
            header: 0,
        });
    }
    let header = match head[15] {
        1 => 16,
        2 => 24,
        mode => bail!("unsupported CD sector mode {mode}"),
    };
    Ok(Layout {
        sector: 2352,
        header,
    })
}

fn le32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

/// Streams the user data of one extent, skipping per-sector framing.
pub struct EntryReader {
    file: BufReader<File>,
    layout: Layout,
    lba: u64,
    size: u64,
    pos: u64,
    /// Current physical offset of `file`.
    physical: u64,
}

impl Read for EntryReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let in_sector = self.pos % LOGICAL_SECTOR;
        let want = (LOGICAL_SECTOR - in_sector)
            .min(self.size - self.pos)
            .min(buf.len() as u64) as usize;
        let target = (self.lba + self.pos / LOGICAL_SECTOR) * self.layout.sector
            + self.layout.header
            + in_sector;
        if target != self.physical {
            // seek_relative keeps the buffer when the jump stays inside it.
            self.file.seek_relative(target as i64 - self.physical as i64)?;
            self.physical = target;
        }
        self.file.read_exact(&mut buf[..want])?;
        self.physical += want as u64;
        self.pos += want as u64;
        Ok(want)
    }
}

impl Seek for EntryReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => self.size as i128 + d as i128,
        };
        if target < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}
