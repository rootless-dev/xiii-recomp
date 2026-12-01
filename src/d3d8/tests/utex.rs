//! Just enough of the Unreal Engine 2 package format to pull texture
//! mipmaps out of a `.utx` file: header, name/import/export tables,
//! tagged properties and the `UTexture` mip array.

use std::collections::HashMap;

pub struct Package {
    pub data: Vec<u8>,
    pub version: u16,
    pub names: Vec<String>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
}

pub struct Import {
    pub name: String,
}

pub struct Export {
    pub class: i32,
    pub name: String,
    pub size: usize,
    pub offset: usize,
}

pub struct Mip {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub struct Texture {
    pub name: String,
    /// `ETextureFormat`.
    pub format: u8,
    pub mips: Vec<Mip>,
}

pub struct Reader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8, String> {
        let v = *self.data.get(self.pos).ok_or("unexpected end")?;
        self.pos += 1;
        Ok(v)
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from(self.u8()?) | u16::from(self.u8()?) << 8)
    }

    fn i32(&mut self) -> Result<i32, String> {
        let b = self.bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        let s = self.data.get(self.pos..self.pos + n).ok_or("unexpected end")?;
        self.pos += n;
        Ok(s)
    }

    /// `FCompactIndex`.
    fn index(&mut self) -> Result<i32, String> {
        let b0 = self.u8()?;
        let mut v = i32::from(b0 & 0x3f);
        if b0 & 0x40 != 0 {
            let mut shift = 6;
            loop {
                let b = self.u8()?;
                v |= i32::from(b & 0x7f) << shift;
                shift += 7;
                if b & 0x80 == 0 || shift > 27 {
                    break;
                }
            }
        }
        Ok(if b0 & 0x80 != 0 { -v } else { v })
    }
}

impl Package {
    pub fn parse(data: Vec<u8>) -> Result<Package, String> {
        let mut r = Reader { data: &data, pos: 0 };
        if r.i32()? as u32 != 0x9e2a_83c1 {
            return Err("not an Unreal package".into());
        }
        let version = r.u16()?;
        let _licensee = r.u16()?;
        let _flags = r.i32()?;
        let name_count = r.i32()? as usize;
        let name_offset = r.i32()? as usize;
        let export_count = r.i32()? as usize;
        let export_offset = r.i32()? as usize;
        let import_count = r.i32()? as usize;
        let import_offset = r.i32()? as usize;

        r.pos = name_offset;
        let mut names = Vec::with_capacity(name_count);
        for _ in 0..name_count {
            let len = r.index()? as usize;
            let s = r.bytes(len)?;
            names.push(String::from_utf8_lossy(s.strip_suffix(&[0]).unwrap_or(s)).into_owned());
            r.i32()?;
        }
        let name = |i: i32| names.get(i as usize).cloned().unwrap_or_default();

        r.pos = import_offset;
        let mut imports = Vec::with_capacity(import_count);
        for _ in 0..import_count {
            let _package = r.index()?;
            let _class = r.index()?;
            let _outer = r.i32()?;
            let obj = r.index()?;
            imports.push(Import { name: name(obj) });
        }

        r.pos = export_offset;
        let mut exports = Vec::with_capacity(export_count);
        for _ in 0..export_count {
            let class = r.index()?;
            let _super = r.index()?;
            let _outer = r.i32()?;
            let obj = r.index()?;
            let _flags = r.i32()?;
            let size = r.index()? as usize;
            let offset = if size > 0 { r.index()? as usize } else { 0 };
            exports.push(Export { class, name: name(obj), size, offset });
        }
        Ok(Package { data, version, names, imports, exports })
    }

    /// Name of the class of an export.
    pub fn class_name(&self, export: &Export) -> String {
        if export.class < 0 {
            self.imports.get((-export.class - 1) as usize).map(|i| i.name.clone()).unwrap_or_default()
        } else if export.class > 0 {
            self.exports.get((export.class - 1) as usize).map(|e| e.name.clone()).unwrap_or_default()
        } else {
            "Class".into()
        }
    }

    /// Reads the tagged property list at the reader; returns byte/int
    /// properties by name.
    fn properties(&self, r: &mut Reader) -> Result<HashMap<String, i64>, String> {
        let mut props = HashMap::new();
        loop {
            let name_index = r.index()?;
            let name = self.names.get(name_index as usize).ok_or("bad property name")?.clone();
            if name == "None" {
                return Ok(props);
            }
            let info = r.u8()?;
            let kind = info & 0x0f;
            let array = info & 0x80 != 0;
            if kind == 10 {
                // Struct properties name their struct.
                r.index()?;
            }
            let size = match (info >> 4) & 7 {
                0 => 1,
                1 => 2,
                2 => 4,
                3 => 12,
                4 => 16,
                5 => r.u8()? as usize,
                6 => r.u16()? as usize,
                _ => r.i32()? as usize,
            };
            if array && kind != 3 {
                let b = r.u8()?;
                if b & 0x80 != 0 {
                    r.u8()?;
                    if b & 0x40 != 0 {
                        r.bytes(2)?;
                    }
                }
            }
            let value = r.bytes(size)?;
            match kind {
                1 => {
                    props.insert(name, i64::from(value[0]));
                }
                2 => {
                    props.insert(name, i64::from(i32::from_le_bytes([value[0], value[1], value[2], value[3]])));
                }
                3 => {
                    props.insert(name, i64::from(array));
                }
                _ => {}
            }
        }
    }

    /// Decodes a `Texture` export.
    pub fn texture(&self, export: &Export) -> Result<Texture, String> {
        let mut r = Reader { data: &self.data[..export.offset + export.size], pos: export.offset };
        let props = self.properties(&mut r)?;
        let format = props.get("Format").copied().unwrap_or(0) as u8;
        let count = r.index()?;
        let mut mips = Vec::new();
        for _ in 0..count.max(0) {
            let _skip = r.i32()?;
            let len = r.index()? as usize;
            let data = r.bytes(len)?.to_vec();
            let width = r.i32()? as u32;
            let height = r.i32()? as u32;
            let _ubits = r.u8()?;
            let _vbits = r.u8()?;
            mips.push(Mip { width, height, data });
        }
        Ok(Texture { name: export.name.clone(), format, mips })
    }
}
