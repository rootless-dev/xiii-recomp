//! Parser for 32-bit x86 PE images (the game's `.exe` and `.dll` modules).
//!
//! The image is laid out by RVA exactly as the Windows loader would map it,
//! but relocations are not applied here: the caller decides the load base.

use anyhow::{Context, Result, bail, ensure};

const SECTION_CODE: u32 = 0x0000_0020;
const SECTION_EXECUTE: u32 = 0x2000_0000;
const SECTION_WRITE: u32 = 0x8000_0000;
const FILE_DLL: u16 = 0x2000;
const RELOC_HIGHLOW: u16 = 3;

#[derive(Clone, Debug)]
pub struct Section {
    pub name: String,
    pub rva: u32,
    pub virtual_size: u32,
    pub raw_size: u32,
    pub characteristics: u32,
}

impl Section {
    pub fn is_code(&self) -> bool {
        self.characteristics & (SECTION_CODE | SECTION_EXECUTE) != 0
    }

    pub fn is_writable(&self) -> bool {
        self.characteristics & SECTION_WRITE != 0
    }

    pub fn contains(&self, rva: u32) -> bool {
        rva >= self.rva && rva - self.rva < self.virtual_size.max(self.raw_size)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ImportSymbol {
    Name(String),
    Ordinal(u16),
}

#[derive(Clone, Debug)]
pub struct Import {
    /// Name of the DLL as written in the import table (case preserved).
    pub dll: String,
    pub symbol: ImportSymbol,
    /// RVA of the 4-byte import address table slot to patch.
    pub iat_rva: u32,
}

#[derive(Clone, Debug)]
pub struct Export {
    pub name: Option<String>,
    pub ordinal: u32,
    pub rva: u32,
    /// `"DLL.Symbol"` when the export forwards to another module.
    pub forwarder: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub name: String,
    /// Preferred load address.
    pub base: u32,
    pub size_of_image: u32,
    /// RVA of the entry point, or 0 when the image has none.
    pub entry: u32,
    pub is_dll: bool,
    pub sections: Vec<Section>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    /// RVAs of every 32-bit absolute address that must be rebased.
    pub relocs: Vec<u32>,
    /// The mapped image, `size_of_image` bytes, indexed by RVA.
    pub data: Vec<u8>,
}

impl Image {
    /// An image for code that exists only in memory (code a program
    /// unpacks or generates at run time): one executable section covering
    /// `data`, mapped at `base`, entered at RVA `entry`, without imports,
    /// exports or relocations.
    pub fn from_memory(name: &str, base: u32, data: Vec<u8>, entry: u32) -> Image {
        let size = data.len() as u32;
        Image {
            name: name.to_string(),
            base,
            size_of_image: size,
            entry,
            is_dll: false,
            sections: vec![Section {
                name: ".text".into(),
                rva: 0,
                virtual_size: size,
                raw_size: size,
                characteristics: SECTION_CODE | SECTION_EXECUTE | SECTION_WRITE,
            }],
            imports: Vec::new(),
            exports: Vec::new(),
            relocs: Vec::new(),
            data,
        }
    }

    pub fn parse(name: &str, file: &[u8]) -> Result<Self> {
        ensure!(file.get(..2) == Some(b"MZ"), "{name}: not an MZ executable");
        let pe = u32_at(file, 0x3c)? as usize;
        ensure!(file.get(pe..pe + 4) == Some(b"PE\0\0"), "{name}: missing PE signature");
        let coff = pe + 4;
        ensure!(u16_at(file, coff)? == 0x014c, "{name}: not an x86 image");
        let section_count = u16_at(file, coff + 2)? as usize;
        let optional_size = u16_at(file, coff + 16)? as usize;
        let is_dll = u16_at(file, coff + 18)? & FILE_DLL != 0;
        let opt = coff + 20;
        ensure!(u16_at(file, opt)? == 0x010b, "{name}: not a PE32 image");
        let entry = u32_at(file, opt + 16)?;
        let base = u32_at(file, opt + 28)?;
        let size_of_image = u32_at(file, opt + 56)?;
        let size_of_headers = u32_at(file, opt + 60)? as usize;
        let directory_count = u32_at(file, opt + 92)? as usize;
        let directory = |index: usize| -> Result<(u32, u32)> {
            if index >= directory_count {
                return Ok((0, 0));
            }
            let p = opt + 96 + index * 8;
            Ok((u32_at(file, p)?, u32_at(file, p + 4)?))
        };

        let mut data = vec![0u8; size_of_image as usize];
        let headers = size_of_headers.min(file.len()).min(data.len());
        data[..headers].copy_from_slice(&file[..headers]);

        let mut sections = Vec::with_capacity(section_count);
        let table = opt + optional_size;
        for i in 0..section_count {
            let p = table + i * 40;
            let raw_name = file.get(p..p + 8).context("section table out of range")?;
            let end = raw_name.iter().position(|&b| b == 0).unwrap_or(8);
            let section = Section {
                name: String::from_utf8_lossy(&raw_name[..end]).into_owned(),
                virtual_size: u32_at(file, p + 8)?,
                rva: u32_at(file, p + 12)?,
                raw_size: u32_at(file, p + 16)?,
                characteristics: u32_at(file, p + 36)?,
            };
            let raw_offset = u32_at(file, p + 20)? as usize;
            let mut len = section.raw_size as usize;
            if section.virtual_size != 0 {
                len = len.min(section.virtual_size as usize);
            }
            let source = file
                .get(raw_offset..raw_offset + len)
                .with_context(|| format!("{name}: section {} out of file", section.name))?;
            let start = section.rva as usize;
            data.get_mut(start..start + len)
                .with_context(|| format!("{name}: section {} out of image", section.name))?
                .copy_from_slice(source);
            sections.push(section);
        }

        let mut image = Image {
            name: name.to_string(),
            base,
            size_of_image,
            entry,
            is_dll,
            sections,
            imports: Vec::new(),
            exports: Vec::new(),
            relocs: Vec::new(),
            data,
        };
        image.parse_exports(directory(0)?)?;
        image.parse_imports(directory(1)?)?;
        image.parse_relocs(directory(5)?)?;
        Ok(image)
    }

    pub fn section_at(&self, rva: u32) -> Option<&Section> {
        self.sections.iter().find(|s| s.contains(rva))
    }

    pub fn bytes(&self, rva: u32, len: usize) -> Result<&[u8]> {
        self.data
            .get(rva as usize..rva as usize + len)
            .with_context(|| format!("{}: RVA {rva:#x}+{len} out of image", self.name))
    }

    pub fn u32(&self, rva: u32) -> Result<u32> {
        u32_at(&self.data, rva as usize)
    }

    pub fn cstr(&self, rva: u32) -> Result<String> {
        let tail = self.data.get(rva as usize..).context("string out of image")?;
        let end = tail.iter().position(|&b| b == 0).context("unterminated string")?;
        Ok(String::from_utf8_lossy(&tail[..end]).into_owned())
    }

    fn parse_exports(&mut self, (rva, size): (u32, u32)) -> Result<()> {
        if rva == 0 {
            return Ok(());
        }
        let ordinal_base = self.u32(rva + 16)?;
        let function_count = self.u32(rva + 20)?;
        let name_count = self.u32(rva + 24)?;
        let functions = self.u32(rva + 28)?;
        let names = self.u32(rva + 32)?;
        let ordinals = self.u32(rva + 36)?;
        let mut exports = Vec::with_capacity(function_count as usize);
        for i in 0..function_count {
            let target = self.u32(functions + i * 4)?;
            if target == 0 {
                continue;
            }
            // A target inside the export directory is a forwarder string.
            let forwarder = if target >= rva && target < rva + size {
                Some(self.cstr(target)?)
            } else {
                None
            };
            exports.push(Export {
                name: None,
                ordinal: ordinal_base + i,
                rva: target,
                forwarder,
            });
        }
        for i in 0..name_count {
            let index = u16_at(&self.data, (ordinals + i * 2) as usize)? as u32;
            let name = self.cstr(self.u32(names + i * 4)?)?;
            if let Some(export) = exports.iter_mut().find(|e| e.ordinal == ordinal_base + index) {
                export.name = Some(name);
            }
        }
        self.exports = exports;
        Ok(())
    }

    fn parse_imports(&mut self, (rva, _): (u32, u32)) -> Result<()> {
        if rva == 0 {
            return Ok(());
        }
        let mut descriptor = rva;
        loop {
            let lookup = self.u32(descriptor)?;
            let name_rva = self.u32(descriptor + 12)?;
            let iat = self.u32(descriptor + 16)?;
            if name_rva == 0 && iat == 0 {
                break;
            }
            let dll = self.cstr(name_rva)?;
            // Borland-style tables have no lookup table; the IAT doubles as one.
            let thunks = if lookup != 0 { lookup } else { iat };
            for slot in 0u32.. {
                let thunk = self.u32(thunks + slot * 4)?;
                if thunk == 0 {
                    break;
                }
                let symbol = if thunk & 0x8000_0000 != 0 {
                    ImportSymbol::Ordinal(thunk as u16)
                } else {
                    ImportSymbol::Name(self.cstr(thunk + 2)?)
                };
                self.imports.push(Import {
                    dll: dll.clone(),
                    symbol,
                    iat_rva: iat + slot * 4,
                });
            }
            descriptor += 20;
        }
        Ok(())
    }

    fn parse_relocs(&mut self, (rva, size): (u32, u32)) -> Result<()> {
        let mut pos = rva;
        let end = rva + size;
        while pos + 8 <= end {
            let page = self.u32(pos)?;
            let block = self.u32(pos + 4)?;
            if block < 8 {
                bail!("{}: corrupt relocation block", self.name);
            }
            for i in 0..(block - 8) / 2 {
                let entry = u16_at(&self.data, (pos + 8 + i * 2) as usize)?;
                match entry >> 12 {
                    0 => {}
                    RELOC_HIGHLOW => self.relocs.push(page + u32::from(entry & 0xfff)),
                    kind => bail!("{}: unsupported relocation type {kind}", self.name),
                }
            }
            pos += block;
        }
        Ok(())
    }
}

fn u16_at(data: &[u8], offset: usize) -> Result<u16> {
    let bytes = data.get(offset..offset + 2).context("PE structure out of range")?;
    Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data.get(offset..offset + 4).context("PE structure out of range")?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}
