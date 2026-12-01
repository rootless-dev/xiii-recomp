//! Synthetic PE images for unit tests: a `.text` section holding hand-encoded
//! code and a `.rdata` section holding pointers and the IAT.

use crate::pe::{Export, Image, Import, ImportSymbol, Section};

pub const BASE: u32 = 0x1000_0000;
pub const TEXT: u32 = 0x1000;
pub const RDATA: u32 = 0x8000;
const SIZE: u32 = 0xa000;

pub struct ImageBuilder {
    text: Vec<u8>,
    rdata: Vec<u8>,
    relocs: Vec<u32>,
    imports: Vec<Import>,
    exports: Vec<Export>,
    entry: u32,
    name: String,
}

impl ImageBuilder {
    /// An image whose `.text` holds `text` and whose entry point is its first
    /// byte.
    pub fn new(text: &[u8]) -> Self {
        ImageBuilder {
            text: text.to_vec(),
            rdata: Vec::new(),
            relocs: Vec::new(),
            imports: Vec::new(),
            exports: Vec::new(),
            entry: TEXT,
            name: "test.dll".into(),
        }
    }

    pub fn export(mut self, rva: u32) -> Self {
        let ordinal = self.exports.len() as u32 + 1;
        self.exports.push(Export { name: None, ordinal, rva, forwarder: None });
        self
    }

    /// Appends a relocated pointer to `target` (an RVA) in `.rdata` and
    /// returns the slot's RVA.
    pub fn data_pointer(mut self, target: u32) -> Self {
        let slot = RDATA + self.rdata.len() as u32;
        self.rdata.extend_from_slice(&(BASE + target).to_le_bytes());
        self.relocs.push(slot);
        self
    }

    /// Adds an import whose IAT slot is the next `.rdata` dword.
    pub fn import(self, name: &str) -> Self {
        self.import_from("TEST.dll", name)
    }

    /// Adds an import of `dll!name` whose IAT slot is the next `.rdata`
    /// dword.
    pub fn import_from(mut self, dll: &str, name: &str) -> Self {
        let slot = RDATA + self.rdata.len() as u32;
        self.rdata.extend_from_slice(&[0; 4]);
        self.imports.push(Import { dll: dll.into(), symbol: ImportSymbol::Name(name.into()), iat_rva: slot });
        self
    }

    /// Names the image (the module name the loader registers).
    pub fn named(mut self, name: &str) -> Self {
        self.name = name.into();
        self
    }

    /// Marks the dword at `rva` (in either section) as relocated.
    pub fn reloc(mut self, rva: u32) -> Self {
        self.relocs.push(rva);
        self
    }

    pub fn build(self) -> Image {
        let mut data = vec![0u8; SIZE as usize];
        data[TEXT as usize..TEXT as usize + self.text.len()].copy_from_slice(&self.text);
        data[RDATA as usize..RDATA as usize + self.rdata.len()].copy_from_slice(&self.rdata);
        Image {
            name: self.name,
            base: BASE,
            size_of_image: SIZE,
            entry: self.entry,
            is_dll: true,
            sections: vec![
                Section {
                    name: ".text".into(),
                    rva: TEXT,
                    virtual_size: self.text.len() as u32,
                    raw_size: self.text.len() as u32,
                    characteristics: 0x6000_0020,
                },
                Section {
                    name: ".rdata".into(),
                    rva: RDATA,
                    virtual_size: 0x1000,
                    raw_size: 0x1000,
                    characteristics: 0x4000_0040,
                },
            ],
            imports: self.imports,
            exports: self.exports,
            relocs: self.relocs,
            data,
        }
    }
}

/// Little-endian bytes of the virtual address of `rva`.
pub fn va(rva: u32) -> [u8; 4] {
    (BASE + rva).to_le_bytes()
}

/// `rel32` operand for a branch at `site` (RVA of the operand's instruction)
/// of `len` bytes to `target`.
pub fn rel32(site: u32, len: u32, target: u32) -> [u8; 4] {
    target.wrapping_sub(site + len).to_le_bytes()
}
