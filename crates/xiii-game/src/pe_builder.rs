//! Builds small PE32 files for tests: an executable or DLL with a given
//! import table and resource directory, and nothing else of substance.

const FILE_ALIGN: u32 = 0x200;
const SECTION_ALIGN: u32 = 0x1000;
const BASE: u32 = 0x0040_0000;
const OPTIONAL_HEADER_SIZE: u32 = 0xE0;

#[derive(Clone, Debug, Default)]
pub struct PeBuilder {
    dll: bool,
    imports: Vec<(String, Vec<String>)>,
    /// `(type, name, language, data)`.
    resources: Vec<(u16, u16, u16, Vec<u8>)>,
}

struct Section {
    name: &'static [u8],
    data: Vec<u8>,
    characteristics: u32,
}

impl PeBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn dll(mut self) -> Self {
        self.dll = true;
        self
    }

    /// Adds named imports from `dll`.
    pub fn import(mut self, dll: &str, symbols: &[&str]) -> Self {
        self.imports.push((dll.to_string(), symbols.iter().map(|s| s.to_string()).collect()));
        self
    }

    /// Adds a resource with numeric type, name and language.
    pub fn resource(mut self, kind: u16, name: u16, language: u16, data: &[u8]) -> Self {
        self.resources.push((kind, name, language, data.to_vec()));
        self
    }

    pub fn build(self) -> Vec<u8> {
        let mut sections = vec![Section { name: b".text", data: vec![0xC3], characteristics: 0x6000_0020 }];
        let rva_of = |index: usize| SECTION_ALIGN * (index as u32 + 1);
        let mut import_dir = (0, 0);
        if !self.imports.is_empty() {
            let rva = rva_of(sections.len());
            let data = import_section(&self.imports, rva);
            import_dir = (rva, data.len() as u32);
            sections.push(Section { name: b".idata", data, characteristics: 0xC000_0040 });
        }
        let mut resource_dir = (0, 0);
        if !self.resources.is_empty() {
            let rva = rva_of(sections.len());
            let data = resource_section(&self.resources, rva);
            resource_dir = (rva, data.len() as u32);
            sections.push(Section { name: b".rsrc", data, characteristics: 0x4000_0040 });
        }

        let headers_size = FILE_ALIGN;
        let size_of_image = rva_of(sections.len());
        let mut out = vec![0u8; headers_size as usize];
        out[..2].copy_from_slice(b"MZ");
        put32(&mut out, 0x3c, 0x40);
        out[0x40..0x44].copy_from_slice(b"PE\0\0");
        let coff = 0x44;
        put16(&mut out, coff, 0x014c);
        put16(&mut out, coff + 2, sections.len() as u16);
        put16(&mut out, coff + 16, OPTIONAL_HEADER_SIZE as u16);
        put16(&mut out, coff + 18, if self.dll { 0x2102 } else { 0x0102 });
        let opt = coff + 20;
        put16(&mut out, opt, 0x010b);
        put32(&mut out, opt + 16, rva_of(0));
        put32(&mut out, opt + 28, BASE);
        put32(&mut out, opt + 32, SECTION_ALIGN);
        put32(&mut out, opt + 36, FILE_ALIGN);
        put32(&mut out, opt + 56, size_of_image);
        put32(&mut out, opt + 60, headers_size);
        put16(&mut out, opt + 68, 2);
        put32(&mut out, opt + 92, 16);
        put32(&mut out, opt + 96 + 8, import_dir.0);
        put32(&mut out, opt + 96 + 8 + 4, import_dir.1);
        put32(&mut out, opt + 96 + 16, resource_dir.0);
        put32(&mut out, opt + 96 + 16 + 4, resource_dir.1);

        let table = opt + OPTIONAL_HEADER_SIZE as usize;
        for (i, section) in sections.iter().enumerate() {
            let raw_size = section.data.len().next_multiple_of(FILE_ALIGN as usize);
            let raw_offset = out.len();
            let p = table + i * 40;
            out[p..p + section.name.len()].copy_from_slice(section.name);
            put32(&mut out, p + 8, section.data.len() as u32);
            put32(&mut out, p + 12, rva_of(i));
            put32(&mut out, p + 16, raw_size as u32);
            put32(&mut out, p + 20, raw_offset as u32);
            put32(&mut out, p + 36, section.characteristics);
            out.extend_from_slice(&section.data);
            out.resize(raw_offset + raw_size, 0);
        }
        out
    }
}

/// Import descriptors, lookup tables, address tables and names, laid out
/// for a section at `rva`.
fn import_section(imports: &[(String, Vec<String>)], rva: u32) -> Vec<u8> {
    let descriptors = (imports.len() + 1) * 20;
    let thunk_bytes: usize = imports.iter().map(|(_, s)| (s.len() + 1) * 4).sum();
    // Lookup tables, then address tables, then strings.
    let lookups = descriptors;
    let addresses = lookups + thunk_bytes;
    let strings = addresses + thunk_bytes;
    let mut out = vec![0u8; strings];
    let mut thunk = 0;
    for (i, (dll, symbols)) in imports.iter().enumerate() {
        let name_rva = rva + out.len() as u32;
        out.extend_from_slice(dll.as_bytes());
        out.push(0);
        let d = i * 20;
        put32(&mut out, d, rva + (lookups + thunk) as u32);
        put32(&mut out, d + 12, name_rva);
        put32(&mut out, d + 16, rva + (addresses + thunk) as u32);
        for symbol in symbols {
            let hint_rva = rva + out.len() as u32;
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(symbol.as_bytes());
            out.push(0);
            put32(&mut out, lookups + thunk, hint_rva);
            put32(&mut out, addresses + thunk, hint_rva);
            thunk += 4;
        }
        thunk += 4;
    }
    out
}

/// A three-level resource directory (type, name, language) with one leaf
/// per resource, laid out for a section at `rva`.
fn resource_section(resources: &[(u16, u16, u16, Vec<u8>)], rva: u32) -> Vec<u8> {
    let mut types: Vec<u16> = resources.iter().map(|r| r.0).collect();
    types.sort_unstable();
    types.dedup();
    let table_size = |entries: usize| 16 + entries * 8;

    // Every table and data entry is placed first, then the data.
    let mut out = vec![0u8; table_size(types.len())];
    put16(&mut out, 14, types.len() as u16);
    let mut leaves = Vec::new();
    for (t, kind) in types.iter().enumerate() {
        let of_type: Vec<&(u16, u16, u16, Vec<u8>)> = resources.iter().filter(|r| r.0 == *kind).collect();
        let names_at = out.len();
        out.resize(names_at + table_size(of_type.len()), 0);
        put16(&mut out, names_at + 14, of_type.len() as u16);
        put32(&mut out, 16 + t * 8, *kind as u32);
        put32(&mut out, 16 + t * 8 + 4, 0x8000_0000 | names_at as u32);
        for (n, resource) in of_type.iter().enumerate() {
            let languages_at = out.len();
            out.resize(languages_at + table_size(1), 0);
            put16(&mut out, languages_at + 14, 1);
            put32(&mut out, names_at + 16 + n * 8, resource.1 as u32);
            put32(&mut out, names_at + 16 + n * 8 + 4, 0x8000_0000 | languages_at as u32);
            let entry_at = out.len();
            out.resize(entry_at + 16, 0);
            put32(&mut out, languages_at + 16, resource.2 as u32);
            put32(&mut out, languages_at + 16 + 4, entry_at as u32);
            leaves.push((entry_at, &resource.3));
        }
    }
    for (entry_at, data) in leaves {
        let data_at = out.len();
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
        put32(&mut out, entry_at, rva + data_at as u32);
        put32(&mut out, entry_at + 4, data.len() as u32);
    }
    out
}

fn put16(out: &mut [u8], at: usize, value: u16) {
    out[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::{Image, ImportSymbol, RT_ICON, Resource, ResourceId};

    #[test]
    fn built_image_parses_with_its_imports() {
        let file = PeBuilder::new()
            .import("KERNEL32.dll", &["CreateFileA", "DeviceIoControl"])
            .import("Core.dll", &["appInit"])
            .build();
        let image = Image::parse("test.exe", &file).unwrap();
        assert!(!image.is_dll);
        let names: Vec<(String, ImportSymbol)> = image.imports.iter().map(|i| (i.dll.clone(), i.symbol.clone())).collect();
        assert_eq!(names.len(), 3);
        assert_eq!(names[2], ("Core.dll".to_string(), ImportSymbol::Name("appInit".into())));
        assert!(image.imports_symbol("kernel32", "deviceiocontrol"));
        assert!(image.imports_symbol("KERNEL32.DLL", "CreateFileA"));
        assert!(!image.imports_symbol("advapi32.dll", "CreateFileA"));
        assert!(!image.imports_symbol("kernel32.dll", "ExitWindowsEx"));
    }

    #[test]
    fn built_image_lists_its_resources() {
        let file = PeBuilder::new()
            .dll()
            .resource(RT_ICON, 1, 1033, b"first")
            .resource(RT_ICON, 2, 1033, b"second!")
            .resource(5, 103, 1036, b"dialog")
            .build();
        let image = Image::parse("test.dll", &file).unwrap();
        assert!(image.is_dll);
        let resources = image.resources().unwrap();
        let summary: Vec<(ResourceId, ResourceId, u16, &[u8])> = resources
            .iter()
            .map(|Resource { kind, name, language, data }| (kind.clone(), name.clone(), *language, data.as_slice()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (ResourceId::Id(3), ResourceId::Id(1), 1033, &b"first"[..]),
                (ResourceId::Id(3), ResourceId::Id(2), 1033, &b"second!"[..]),
                (ResourceId::Id(5), ResourceId::Id(103), 1036, &b"dialog"[..]),
            ]
        );
    }

    #[test]
    fn image_without_resources_has_none() {
        let image = Image::parse("plain.exe", &PeBuilder::new().build()).unwrap();
        assert!(image.resources().unwrap().is_empty());
        assert!(Image::from_memory("code", 0x1000, vec![0xC3], 0).resources().unwrap().is_empty());
    }
}
