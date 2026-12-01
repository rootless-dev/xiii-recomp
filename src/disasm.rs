//! The `disasm` command: prints guest instructions of a game module, with
//! imports and exports named, to look at code a trace or backtrace points
//! to.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Result, bail};
use iced_x86::{Decoder, DecoderOptions, Formatter, IntelFormatter};

use crate::pe::{Image, ImportSymbol};

/// Disassembles `count` instructions of `file` from `start`, a virtual
/// address or, below the image base, an RVA.
pub fn print(file: &Path, start: u32, count: usize) -> Result<()> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("image");
    let image = Image::parse(name, &std::fs::read(file)?)?;
    print!("{}", listing(&image, start, count)?);
    Ok(())
}

fn listing(image: &Image, start: u32, count: usize) -> Result<String> {
    let rva = if start >= image.base { start - image.base } else { start };
    let Some(section) = image.section_at(rva) else { bail!("{start:#x} is outside {}", image.name) };
    let end = section.rva + section.virtual_size;
    let bytes = image.bytes(rva, (end - rva) as usize)?;
    let names = names(image);
    let mut decoder = Decoder::with_ip(32, bytes, u64::from(image.base + rva), DecoderOptions::NONE);
    let mut formatter = IntelFormatter::new();
    let mut out = String::new();
    for _ in 0..count {
        if !decoder.can_decode() {
            break;
        }
        let instruction = decoder.decode();
        let mut text = String::new();
        formatter.format(&instruction, &mut text);
        let ip = instruction.ip() as u32;
        let _ = write!(out, "{ip:#010x} (+{:#07x})  {text}", ip - image.base);
        let referenced = [instruction.memory_displacement32(), instruction.near_branch32()];
        if let Some(name) = referenced.iter().find_map(|a| names.get(a)) {
            let _ = write!(out, "    ; {name}");
        }
        out.push('\n');
    }
    Ok(out)
}

/// Names of the image's import slots and exports, by virtual address.
fn names(image: &Image) -> HashMap<u32, String> {
    let mut names = HashMap::new();
    for import in &image.imports {
        let symbol = match &import.symbol {
            ImportSymbol::Name(name) => name.clone(),
            ImportSymbol::Ordinal(n) => format!("#{n}"),
        };
        names.insert(image.base + import.iat_rva, format!("[{}!{symbol}]", import.dll));
    }
    for export in &image.exports {
        if let Some(name) = &export.name {
            names.insert(image.base + export.rva, name.clone());
        }
    }
    names
}
