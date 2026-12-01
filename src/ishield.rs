//! InstallShield cabinet (`ISc(`) reader for format versions 6 and later.
//!
//! A cabinet set is one `.hdr` file describing every file plus numbered
//! `.cab` volumes holding the data. Files may span volumes, and the volumes
//! of one set may live on different discs.

use std::io::{Read, Seek, SeekFrom, Write};

use anyhow::{Context, Result, bail, ensure};
use flate2::{Decompress, FlushDecompress, Status};
use md5::{Digest, Md5};

const SIGNATURE: u32 = 0x2863_5349;
const COMMON_HEADER_SIZE: usize = 20;
const FILE_DESCRIPTOR_SIZE: usize = 0x57;

const FILE_SPLIT: u16 = 1;
const FILE_OBFUSCATED: u16 = 2;
const FILE_COMPRESSED: u16 = 4;
const FILE_INVALID: u16 = 8;
const LINK_PREV: u8 = 1;

const NO_OFFSET: u64 = 0x7FFF_FFFF;

pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// Opens cabinet volume `n` (`data<n>.cab`).
pub type VolumeOpener<'a> = dyn FnMut(u16) -> Result<Box<dyn ReadSeek>> + 'a;

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub index: u32,
    /// Install-relative path with `/` separators.
    pub path: String,
    pub flags: u16,
    pub expanded_size: u64,
    pub compressed_size: u64,
    pub data_offset: u64,
    pub md5: [u8; 16],
    pub link_previous: u32,
    pub link_flags: u8,
    pub volume: u16,
}

impl FileEntry {
    pub fn is_valid(&self) -> bool {
        self.flags & FILE_INVALID == 0 && self.data_offset != 0
    }
}

/// A named, contiguous range of files that the installer treats as a unit
/// (for example one language, or the installer's own support files).
#[derive(Clone, Debug)]
pub struct FileGroup {
    pub name: String,
    pub first_file: u32,
    pub last_file: u32,
}

pub struct Cabinet {
    pub major_version: u32,
    pub files: Vec<FileEntry>,
    pub groups: Vec<FileGroup>,
}

const MAX_FILE_GROUPS: usize = 71;

impl Cabinet {
    /// Parses the contents of a `.hdr` file.
    pub fn parse(hdr: &[u8]) -> Result<Self> {
        ensure!(hdr.len() >= COMMON_HEADER_SIZE, "header file too small");
        ensure!(le32(hdr, 0)? == SIGNATURE, "not an InstallShield cabinet header");
        let major_version = major_version(le32(hdr, 4)?);
        ensure!(
            major_version >= 6,
            "InstallShield cabinet version {major_version} is not supported"
        );
        let descriptor = le32(hdr, 12)? as usize;
        let file_table = descriptor + le32(hdr, descriptor + 0x0c)? as usize;
        let directory_count = le32(hdr, descriptor + 0x1c)? as usize;
        let file_count = le32(hdr, descriptor + 0x28)? as usize;
        let descriptors = file_table + le32(hdr, descriptor + 0x2c)? as usize;

        let mut directories = Vec::with_capacity(directory_count);
        for i in 0..directory_count {
            let offset = le32(hdr, file_table + i * 4)? as usize;
            directories.push(cstring(hdr, file_table + offset)?);
        }

        let mut files = Vec::with_capacity(file_count);
        for i in 0..file_count {
            let p = descriptors + i * FILE_DESCRIPTOR_SIZE;
            ensure!(p + FILE_DESCRIPTOR_SIZE <= hdr.len(), "file descriptor out of range");
            let flags = le16(hdr, p)?;
            let name_offset = le32(hdr, p + 0x3a)? as usize;
            let directory_index = le16(hdr, p + 0x3e)? as usize;
            let name = if name_offset == 0 {
                String::new()
            } else {
                cstring(hdr, file_table + name_offset)?
            };
            let directory = directories.get(directory_index).cloned().unwrap_or_default();
            let path = if directory.is_empty() {
                name
            } else {
                format!("{directory}/{name}")
            };
            files.push(FileEntry {
                index: i as u32,
                path: path.replace('\\', "/"),
                flags,
                expanded_size: le64(hdr, p + 0x02)?,
                compressed_size: le64(hdr, p + 0x0a)?,
                data_offset: le64(hdr, p + 0x12)?,
                md5: hdr[p + 0x1a..p + 0x2a].try_into().unwrap(),
                link_previous: le32(hdr, p + 0x4c)?,
                link_flags: hdr[p + 0x54],
                volume: le16(hdr, p + 0x55)?,
            });
        }
        // Each slot heads a linked list of (name, descriptor, next) records.
        let mut groups = Vec::new();
        for slot in 0..MAX_FILE_GROUPS {
            let mut next = le32(hdr, descriptor + 0x3e + slot * 4)? as usize;
            while next != 0 {
                ensure!(groups.len() < 4096, "file group list does not terminate");
                let record = descriptor + next;
                let group = descriptor + le32(hdr, record + 4)? as usize;
                next = le32(hdr, record + 8)? as usize;
                groups.push(FileGroup {
                    name: cstring(hdr, descriptor + le32(hdr, group)? as usize)?,
                    first_file: le32(hdr, group + 0x16)?,
                    last_file: le32(hdr, group + 0x1a)?,
                });
            }
        }
        groups.sort_by_key(|g| g.first_file);

        Ok(Cabinet {
            major_version,
            files,
            groups,
        })
    }

    pub fn group_of(&self, entry: &FileEntry) -> Option<&FileGroup> {
        self.groups
            .iter()
            .find(|g| (g.first_file..=g.last_file).contains(&entry.index))
    }

    /// Writes the expanded contents of `entry` to `out` and checks its MD5.
    pub fn extract(
        &self,
        entry: &FileEntry,
        open: &mut VolumeOpener<'_>,
        out: &mut dyn Write,
    ) -> Result<()> {
        // Linked files share the data of an earlier entry.
        let mut source = entry;
        let mut hops = 0;
        while source.link_flags & LINK_PREV != 0 {
            source = self
                .files
                .get(source.link_previous as usize)
                .context("link to a missing file")?;
            hops += 1;
            ensure!(hops <= self.files.len(), "cyclic file links");
        }
        ensure!(source.is_valid(), "file has no data");

        let compressed = source.flags & FILE_COMPRESSED != 0;
        let mut span = Span {
            open,
            reader: None,
            volume: source.volume,
            left: 0,
            entry: source,
            seed: 0,
        };
        span.open_volume(source.volume)?;

        let mut hasher = Md5::new();
        let mut written = 0u64;
        let mut input = Vec::new();
        let mut output = vec![0u8; 1 << 16];
        if compressed {
            let mut remaining = source.compressed_size;
            while remaining > 0 {
                let mut len = [0u8; 2];
                span.read_exact(&mut len)?;
                let len = u16::from_le_bytes(len) as usize;
                ensure!(len != 0, "empty compressed chunk");
                input.resize(len, 0);
                span.read_exact(&mut input)?;
                remaining = remaining
                    .checked_sub(2 + len as u64)
                    .context("compressed chunk overruns the file")?;
                // Each chunk is an independent raw deflate stream.
                let mut inflater = Decompress::new(false);
                let mut consumed = 0usize;
                loop {
                    let (before_in, before_out) = (inflater.total_in(), inflater.total_out());
                    let status = inflater.decompress(
                        &input[consumed..],
                        &mut output,
                        FlushDecompress::Finish,
                    )?;
                    consumed += (inflater.total_in() - before_in) as usize;
                    let produced = (inflater.total_out() - before_out) as usize;
                    hasher.update(&output[..produced]);
                    out.write_all(&output[..produced])?;
                    written += produced as u64;
                    if status == Status::StreamEnd || (produced == 0 && consumed >= input.len()) {
                        break;
                    }
                }
            }
        } else {
            let mut remaining = source.expanded_size;
            while remaining > 0 {
                let n = remaining.min(output.len() as u64) as usize;
                span.read_exact(&mut output[..n])?;
                hasher.update(&output[..n]);
                out.write_all(&output[..n])?;
                written += n as u64;
                remaining -= n as u64;
            }
        }
        ensure!(
            written == source.expanded_size,
            "expanded to {written} bytes, expected {}",
            source.expanded_size
        );
        ensure!(hasher.finalize().as_slice() == source.md5, "MD5 mismatch");
        Ok(())
    }
}

/// Reads the stored bytes of one file, following it across volumes.
struct Span<'a, 'b> {
    open: &'a mut VolumeOpener<'b>,
    reader: Option<Box<dyn ReadSeek>>,
    volume: u16,
    /// Stored bytes of this file left in the current volume.
    left: u64,
    entry: &'a FileEntry,
    seed: u32,
}

impl Span<'_, '_> {
    fn open_volume(&mut self, volume: u16) -> Result<()> {
        let mut reader = (self.open)(volume).with_context(|| format!("opening volume {volume}"))?;
        let mut head = [0u8; COMMON_HEADER_SIZE + 64];
        reader.seek(SeekFrom::Start(0))?;
        reader.read_exact(&mut head)?;
        ensure!(le32(&head, 0)? == SIGNATURE, "volume {volume} is not a cabinet");
        let v = &head[COMMON_HEADER_SIZE..];
        let first_index = le32(v, 8)?;
        let last_index = le32(v, 12)?;
        let entry = self.entry;
        let (offset, expanded, stored) = if entry.flags & FILE_SPLIT != 0 {
            let last_offset = le64(v, 40)?;
            if entry.index == last_index && last_offset != NO_OFFSET {
                (last_offset, le64(v, 48)?, le64(v, 56)?)
            } else if entry.index == first_index {
                (le64(v, 16)?, le64(v, 24)?, le64(v, 32)?)
            } else {
                bail!("volume {volume} does not hold file {}", entry.index);
            }
        } else {
            (entry.data_offset, entry.expanded_size, entry.compressed_size)
        };
        self.left = if entry.flags & FILE_COMPRESSED != 0 {
            stored
        } else {
            expanded
        };
        reader.seek(SeekFrom::Start(offset))?;
        self.reader = Some(reader);
        self.volume = volume;
        Ok(())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < buf.len() {
            if self.left == 0 {
                self.open_volume(self.volume + 1)?;
                ensure!(self.left != 0, "file continues in an empty volume");
            }
            let n = self.left.min((buf.len() - done) as u64) as usize;
            let chunk = &mut buf[done..done + n];
            self.reader.as_mut().unwrap().read_exact(chunk)?;
            if self.entry.flags & FILE_OBFUSCATED != 0 {
                for byte in chunk.iter_mut() {
                    *byte = (*byte ^ 0xd5)
                        .rotate_right(2)
                        .wrapping_sub((self.seed % 0x47) as u8);
                    self.seed = self.seed.wrapping_add(1);
                }
            }
            self.left -= n as u64;
            done += n;
        }
        Ok(())
    }
}

fn major_version(raw: u32) -> u32 {
    match raw >> 24 {
        1 => (raw >> 12) & 0xf,
        2 | 4 => (raw & 0xffff) / 100,
        _ => 0,
    }
}

fn slice(data: &[u8], offset: usize, len: usize) -> Result<&[u8]> {
    data.get(offset..offset + len)
        .context("cabinet structure out of range")
}

fn le16(data: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(slice(data, offset, 2)?.try_into().unwrap()))
}

fn le32(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(slice(data, offset, 4)?.try_into().unwrap()))
}

fn le64(data: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(slice(data, offset, 8)?.try_into().unwrap()))
}

fn cstring(data: &[u8], offset: usize) -> Result<String> {
    let tail = data.get(offset..).context("string out of range")?;
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    Ok(tail[..end].iter().map(|&b| b as char).collect())
}
