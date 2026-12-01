//! Maps game modules into guest memory and binds their imports.
//!
//! Each image goes to its preferred base when that range is free and is
//! relocated to a free range otherwise. Imports from other game modules are
//! bound to the exporting module's guest address (following forwarders and
//! ordinals). Imports from system DLLs are bound to *stub addresses*: one
//! 16-byte slot per (DLL, symbol) in a reserved guest range, each mapped to
//! a host `GuestFn` by `host_fn_at`. A symbol the runtime does not implement
//! still gets a stub, whose function reports the symbol and stops.
//!
//! System DLLs also get small pseudo-modules (a minimal PE header in guest
//! memory) so that `GetModuleHandle`/`GetProcAddress` work on them.

#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::cpu::GuestFn;
use crate::mem::{
    GuestMemory, MEM_COMMIT, MEM_IMAGE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_READONLY, PAGE_READWRITE,
};
use crate::pe::{Export, Image, Import, ImportSymbol};
use crate::import_names::{normalize_dll, symbol_key};

/// The host side the loader binds system DLL imports to.
pub trait HostImports: Send + Sync {
    /// The host function implementing `dll!symbol` (`dll` normalized).
    fn implementation(&self, dll: &str, symbol: &str) -> Option<GuestFn>;
    /// A function that reports `dll!symbol` as unimplemented and stops.
    fn unimplemented(&self, dll: &str, symbol: &str) -> GuestFn;
    /// Normalized names of the DLLs with at least one implementation.
    fn dlls(&self) -> BTreeSet<String>;
}

/// Every module shipped on the discs that runs as recompiled guest code.
pub const GAME_MODULES: &[&str] = &[
    "XIII.exe",
    "Core.dll",
    "Engine.dll",
    "D3DDrv.dll",
    "WinDrv.dll",
    "Window.dll",
    "GUI.dll",
    "HXAudio.dll",
    "IpDrv.dll",
    "Xiii.dll",
    "XIDPawn.dll",
    "XIDCine.dll",
    "XIIIMP.dll",
    "UWeb.dll",
    "binkw32.dll",
    "msvcr70.dll",
    "msvci70.dll",
    "MSVCRT.dll",
];

/// System DLLs that exist as pseudo-modules even when no import names them.
const SYSTEM_DLLS: &[&str] = &[
    "ntdll", "kernel32", "user32", "gdi32", "advapi32", "winmm", "shell32", "ole32", "oleaut32",
    "comdlg32", "comctl32", "imm32", "shlwapi", "wsock32", "ws2_32", "d3d8", "dsound", "dinput8",
    "dinput", "version",
];

pub const HOST_MODULES_BASE: u32 = 0x7E00_0000;
pub const HOST_MODULE_STRIDE: u32 = 0x1_0000;
pub const HOST_MODULES_MAX: u32 = 64;
pub const STUBS_BASE: u32 = HOST_MODULES_BASE + HOST_MODULE_STRIDE * HOST_MODULES_MAX;
pub const STUB_SIZE: u32 = 16;
pub const STUBS_SIZE: u32 = 0x0040_0000;
/// Byte that fills every stub slot (`int3`), so stubs never look like code.
pub const STUB_FILL: u8 = 0xCC;

const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

/// A module in the guest address space. `base` is its `HMODULE`.
#[derive(Clone)]
pub struct Module {
    /// File name as the game knows it (`Core.dll`, `KERNEL32.dll`).
    pub name: String,
    /// Full Windows path reported by `GetModuleFileName`.
    pub guest_path: String,
    pub base: u32,
    pub size: u32,
    pub preferred_base: u32,
    /// Absolute guest address of the entry point, or 0.
    pub entry: u32,
    pub is_dll: bool,
    /// True for the pseudo-module of a system DLL implemented by the host.
    pub host: bool,
    pub stack_reserve: u32,
    pub stack_commit: u32,
    /// The parsed image (unrelocated), absent for host pseudo-modules.
    pub image: Option<Arc<Image>>,
}

impl Module {
    pub fn relocated(&self) -> bool {
        !self.host && self.base != self.preferred_base
    }

    pub fn contains(&self, addr: u32) -> bool {
        addr >= self.base && addr - self.base < self.size
    }

    pub fn key(&self) -> String {
        normalize_dll(&self.name)
    }
}

/// One host import stub.
#[derive(Clone)]
pub struct Stub {
    pub dll: String,
    pub symbol: String,
    pub func: GuestFn,
    pub implemented: bool,
}

pub struct Loader {
    modules: Vec<Module>,
    by_name: HashMap<String, usize>,
    stubs: Vec<Stub>,
    stub_by_key: HashMap<(String, String), u32>,
    table: &'static dyn HostImports,
    known_host_dlls: BTreeSet<String>,
    host_module_count: u32,
}

impl Loader {
    /// Reserves the guest range for host pseudo-modules and stubs.
    pub fn new(mem: &GuestMemory, table: &'static dyn HostImports) -> Result<Self> {
        let span = STUBS_BASE + STUBS_SIZE - HOST_MODULES_BASE;
        mem.alloc(HOST_MODULES_BASE, span, MEM_RESERVE, PAGE_READONLY)
            .map_err(|e| anyhow::anyhow!("cannot reserve host stub range (error {e})"))?;
        let mut known_host_dlls = table.dlls();
        known_host_dlls.extend(SYSTEM_DLLS.iter().map(|s| s.to_string()));
        Ok(Loader {
            modules: Vec::new(),
            by_name: HashMap::new(),
            stubs: Vec::new(),
            stub_by_key: HashMap::new(),
            table,
            known_host_dlls,
            host_module_count: 0,
        })
    }

    pub fn modules(&self) -> &[Module] {
        &self.modules
    }

    pub fn stubs(&self) -> &[Stub] {
        &self.stubs
    }

    /// Loads the given modules from `system_dir` (names matched without
    /// regard to case), maps them and binds every import.
    /// `guest_system_dir` is the Windows directory reported for them.
    /// A module whose normalized name is a key in `overrides` is loaded
    /// from the mapped host path instead of the system directory, keeping
    /// its name and guest path.
    pub fn load_game(
        &mut self,
        mem: &GuestMemory,
        system_dir: &Path,
        guest_system_dir: &str,
        names: &[&str],
        overrides: &HashMap<String, PathBuf>,
    ) -> Result<()> {
        let mut images = Vec::with_capacity(names.len());
        for name in names {
            let path = match overrides.get(&normalize_dll(name)) {
                Some(path) => path.clone(),
                None => find_file_nocase(system_dir, name)
                    .with_context(|| format!("{name} not found in {}", system_dir.display()))?,
            };
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let image = Image::parse(name, &bytes)?;
            let guest_path = format!("{}\\{}", guest_system_dir.trim_end_matches('\\'), name);
            images.push((image, guest_path));
        }
        self.load_images(mem, images)
    }

    /// Maps images (in Windows load order: the executable and what it
    /// imports first, then the rest in the given order) and binds imports.
    pub fn load_images(&mut self, mem: &GuestMemory, images: Vec<(Image, String)>) -> Result<()> {
        let order = load_order(images.iter().map(|(image, _)| image));
        let mut slots: Vec<Option<(Image, String)>> = images.into_iter().map(Some).collect();
        let mut mapped = Vec::with_capacity(order.len());
        for i in order {
            let (image, guest_path) = slots[i].take().unwrap();
            mapped.push(self.map_image(mem, image, guest_path)?);
        }
        let mut unresolved = Vec::new();
        for index in mapped {
            unresolved.extend(self.bind_imports(mem, index)?);
        }
        if !unresolved.is_empty() {
            bail!("unresolved imports between game modules:\n  {}", unresolved.join("\n  "));
        }
        Ok(())
    }

    /// Maps one image, relocating it when its preferred range is taken.
    pub fn map_image(&mut self, mem: &GuestMemory, image: Image, guest_path: String) -> Result<usize> {
        let key = normalize_dll(&image.name);
        if self.by_name.contains_key(&key) {
            bail!("{} is already loaded", image.name);
        }
        let size = image.size_of_image.next_multiple_of(0x1000);
        let preferred = mem.alloc_kind(image.base, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE, MEM_IMAGE);
        let base = match preferred {
            Ok(base) if base == image.base => base,
            other => {
                if let Ok(base) = other {
                    let _ = mem.free(base, 0, crate::mem::MEM_RELEASE);
                }
                if image.relocs.is_empty() {
                    bail!("{} cannot load at {:#x} and has no relocations", image.name, image.base);
                }
                mem.alloc_kind(0, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE, MEM_IMAGE)
                    .map_err(|e| anyhow::anyhow!("{}: no room for {size:#x} bytes (error {e})", image.name))?
            }
        };
        let mut data = image.data.clone();
        apply_relocations(&image, base, &mut data)?;
        mem.poke_bytes(base, &data).map_err(|f| anyhow::anyhow!("{}: {f}", image.name))?;
        set_section_protections(mem, &image, base);

        let (stack_reserve, stack_commit) = stack_sizes(&image);
        let module = Module {
            name: image.name.clone(),
            guest_path,
            base,
            size,
            preferred_base: image.base,
            entry: if image.entry != 0 { base + image.entry } else { 0 },
            is_dll: image.is_dll,
            host: false,
            stack_reserve,
            stack_commit,
            image: Some(Arc::new(image)),
        };
        self.modules.push(module);
        self.by_name.insert(key, self.modules.len() - 1);
        Ok(self.modules.len() - 1)
    }

    /// Writes the target of every import of module `index` into its IAT
    /// slot. Returns the guest-to-guest imports that could not be resolved.
    pub fn bind_imports(&mut self, mem: &GuestMemory, index: usize) -> Result<Vec<String>> {
        let module = &self.modules[index];
        let Some(image) = module.image.clone() else { return Ok(Vec::new()) };
        let base = module.base;
        let mut unresolved = Vec::new();
        for import in &image.imports {
            match self.resolve_import(mem, &import.dll, &import.symbol) {
                Some(target) => {
                    mem.poke_bytes(base + import.iat_rva, &target.to_le_bytes())
                        .map_err(|f| anyhow::anyhow!("{}: binding IAT: {f}", image.name))?;
                }
                None => unresolved.push(format!(
                    "{} imports {}!{}",
                    image.name,
                    import.dll,
                    symbol_key(&import.dll, &import.symbol)
                )),
            }
        }
        Ok(unresolved)
    }

    /// Guest address an import of `dll!symbol` binds to: the export of a
    /// game module, or the stub of a system DLL symbol (a trap when the
    /// host does not implement it). `None` only for a game module that
    /// lacks the export.
    pub fn resolve_import(&mut self, mem: &GuestMemory, dll: &str, symbol: &ImportSymbol) -> Option<u32> {
        self.resolve_depth(mem, dll, symbol, 0, true)
    }

    /// `GetProcAddress`: like `resolve_import` but returns `None` for a
    /// system DLL symbol the host does not implement, so that callers take
    /// their fallback path instead of calling a trap.
    pub fn get_proc_address(&mut self, mem: &GuestMemory, module_base: u32, symbol: &ImportSymbol) -> Option<u32> {
        let module = self.modules.iter().find(|m| m.base == module_base)?;
        let name = module.name.clone();
        self.resolve_depth(mem, &name, symbol, 0, false)
    }

    fn resolve_depth(
        &mut self,
        mem: &GuestMemory,
        dll: &str,
        symbol: &ImportSymbol,
        depth: u32,
        trap_missing: bool,
    ) -> Option<u32> {
        if depth > 8 {
            return None;
        }
        let key = normalize_dll(dll);
        if let Some(&index) = self.by_name.get(&key)
            && !self.modules[index].host
        {
            let module = &self.modules[index];
            let image = module.image.as_ref()?;
            let export = find_export(&image.exports, symbol)?;
            if let Some(forwarder) = export.forwarder.clone() {
                let (target_dll, target_symbol) = parse_forwarder(&forwarder)?;
                return self.resolve_depth(mem, &target_dll, &target_symbol, depth + 1, trap_missing);
            }
            return Some(module.base + export.rva);
        }
        let name = symbol_key(dll, symbol);
        if !trap_missing && self.table.implementation(&key, &name).is_none() {
            return None;
        }
        // A DLL a game module links against is loaded in the process.
        self.known_host_dlls.insert(key.clone());
        self.host_module(mem, &key);
        Some(self.stub_for(mem, &key, &name))
    }

    /// Stub address for a system DLL symbol, created on first use.
    fn stub_for(&mut self, mem: &GuestMemory, dll: &str, symbol: &str) -> u32 {
        let key = (dll.to_string(), symbol.to_string());
        if let Some(&addr) = self.stub_by_key.get(&key) {
            return addr;
        }
        let index = self.stubs.len() as u32;
        assert!(index < STUBS_SIZE / STUB_SIZE, "host stub range exhausted");
        let addr = STUBS_BASE + index * STUB_SIZE;
        if addr % 0x1000 == 0 {
            mem.alloc(addr, 0x1000, MEM_COMMIT, PAGE_EXECUTE_READ).expect("commit stub page");
            mem.poke_bytes(addr, &[STUB_FILL; 0x1000]).expect("fill stub page");
        }
        let (func, implemented) = match self.table.implementation(dll, symbol) {
            Some(func) => (func, true),
            None => (self.table.unimplemented(dll, symbol), false),
        };
        self.stubs.push(Stub { dll: dll.to_string(), symbol: symbol.to_string(), func, implemented });
        self.stub_by_key.insert(key, addr);
        addr
    }

    /// Host function bound to a stub address.
    pub fn host_fn_at(&self, addr: u32) -> Option<GuestFn> {
        self.stub_at(addr).map(|s| s.func)
    }

    pub fn stub_at(&self, addr: u32) -> Option<&Stub> {
        if addr < STUBS_BASE || !(addr - STUBS_BASE).is_multiple_of(STUB_SIZE) {
            return None;
        }
        self.stubs.get(((addr - STUBS_BASE) / STUB_SIZE) as usize)
    }

    /// `HMODULE` of a loaded game module or of a system DLL's pseudo-module
    /// (created on first use). `None` for unknown DLLs.
    pub fn host_module(&mut self, mem: &GuestMemory, name: &str) -> Option<u32> {
        let key = normalize_dll(name);
        if let Some(&index) = self.by_name.get(&key) {
            return Some(self.modules[index].base);
        }
        if !self.known_host_dlls.contains(&key) || self.host_module_count >= HOST_MODULES_MAX {
            return None;
        }
        let base = HOST_MODULES_BASE + self.host_module_count * HOST_MODULE_STRIDE;
        self.host_module_count += 1;
        mem.alloc(base, 0x1000, MEM_COMMIT, PAGE_READONLY).ok()?;
        mem.poke_bytes(base, &fake_pe_header(base)).ok()?;
        let file = format!("{}.dll", key.to_ascii_uppercase());
        self.modules.push(Module {
            guest_path: format!("C:\\WINDOWS\\system32\\{}", file.to_ascii_lowercase()),
            name: file,
            base,
            size: 0x1000,
            preferred_base: base,
            entry: 0,
            is_dll: true,
            host: true,
            stack_reserve: 0,
            stack_commit: 0,
            image: None,
        });
        self.by_name.insert(key, self.modules.len() - 1);
        Some(base)
    }

    /// A loaded module (game or pseudo) by file name, case-insensitively,
    /// with or without directory and `.dll` suffix.
    pub fn module_by_name(&self, name: &str) -> Option<&Module> {
        self.by_name.get(&normalize_dll(name)).map(|&i| &self.modules[i])
    }

    pub fn module_by_base(&self, base: u32) -> Option<&Module> {
        self.modules.iter().find(|m| m.base == base)
    }

    pub fn module_containing(&self, addr: u32) -> Option<&Module> {
        self.modules.iter().find(|m| m.contains(addr))
    }

    /// The executable, if one was loaded.
    pub fn exe(&self) -> Option<&Module> {
        self.modules.iter().find(|m| !m.host && !m.is_dll)
    }

    /// Whether `name` would resolve to a module (game or system).
    pub fn is_known(&self, name: &str) -> bool {
        let key = normalize_dll(name);
        self.by_name.contains_key(&key) || self.known_host_dlls.contains(&key)
    }

    /// Game DLLs in initialization order: every DLL after the DLLs it
    /// imports, starting with those reachable from the executable.
    pub fn init_order(&self) -> Vec<u32> {
        let mut order = Vec::new();
        let mut seen = vec![false; self.modules.len()];
        let mut roots: Vec<usize> = (0..self.modules.len()).filter(|&i| !self.modules[i].is_dll).collect();
        roots.extend((0..self.modules.len()).filter(|&i| self.modules[i].is_dll));
        for root in roots {
            self.visit_init(root, &mut seen, &mut order);
        }
        order
            .into_iter()
            .filter(|&i| self.modules[i].is_dll && !self.modules[i].host)
            .map(|i| self.modules[i].base)
            .collect()
    }

    fn visit_init(&self, index: usize, seen: &mut [bool], order: &mut Vec<usize>) {
        if seen[index] {
            return;
        }
        seen[index] = true;
        if let Some(image) = &self.modules[index].image {
            for dll in import_dlls(&image.imports) {
                if let Some(&dep) = self.by_name.get(&dll) {
                    self.visit_init(dep, seen, order);
                }
            }
        }
        order.push(index);
    }
}

/// Indices of `images` in mapping order.
fn load_order<'a>(images: impl Iterator<Item = &'a Image>) -> Vec<usize> {
    let images: Vec<&Image> = images.collect();
    let by_name: HashMap<String, usize> =
        images.iter().enumerate().map(|(i, image)| (normalize_dll(&image.name), i)).collect();
    let mut order = Vec::new();
    let mut seen = vec![false; images.len()];
    fn visit(i: usize, images: &[&Image], by_name: &HashMap<String, usize>, seen: &mut [bool], order: &mut Vec<usize>) {
        if seen[i] {
            return;
        }
        seen[i] = true;
        order.push(i);
        for dll in import_dlls(&images[i].imports) {
            if let Some(&dep) = by_name.get(&dll) {
                visit(dep, images, by_name, seen, order);
            }
        }
    }
    let exes = (0..images.len()).filter(|&i| !images[i].is_dll);
    let dlls = (0..images.len()).filter(|&i| images[i].is_dll);
    for i in exes.chain(dlls) {
        visit(i, &images, &by_name, &mut seen, &mut order);
    }
    order
}

/// Normalized names of the DLLs an image imports from, in table order.
fn import_dlls(imports: &[Import]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for import in imports {
        let dll = normalize_dll(&import.dll);
        if !out.contains(&dll) {
            out.push(dll);
        }
    }
    out
}

fn apply_relocations(image: &Image, base: u32, data: &mut [u8]) -> Result<()> {
    let delta = base.wrapping_sub(image.base);
    if delta == 0 {
        return Ok(());
    }
    for &rva in &image.relocs {
        let at = rva as usize;
        let slot = data
            .get_mut(at..at + 4)
            .with_context(|| format!("{}: relocation at {rva:#x} outside image", image.name))?;
        let value = u32::from_le_bytes(slot.try_into().unwrap()).wrapping_add(delta);
        slot.copy_from_slice(&value.to_le_bytes());
    }
    // The loaded header reports the actual base, as on Windows.
    if let Some(field) = image_base_field(data) {
        data[field..field + 4].copy_from_slice(&base.to_le_bytes());
    }
    Ok(())
}

/// Offset of `OptionalHeader.ImageBase` in a mapped PE header.
fn image_base_field(data: &[u8]) -> Option<usize> {
    if data.get(..2) != Some(b"MZ") {
        return None;
    }
    let pe = u32::from_le_bytes(data.get(0x3c..0x40)?.try_into().ok()?) as usize;
    let field = pe + 24 + 28;
    (data.get(pe..pe + 4) == Some(b"PE\0\0") && field + 4 <= data.len()).then_some(field)
}

fn stack_sizes(image: &Image) -> (u32, u32) {
    let read = |offset: usize| -> Option<u32> {
        let field = image_base_field(&image.data)? - 28 + offset;
        Some(u32::from_le_bytes(image.data.get(field..field + 4)?.try_into().ok()?))
    };
    (read(72).unwrap_or(0x10_0000), read(76).unwrap_or(0x1000))
}

fn set_section_protections(mem: &GuestMemory, image: &Image, base: u32) {
    let headers_end = image.sections.iter().map(|s| s.rva).min().unwrap_or(0x1000);
    let _ = mem.protect(base, headers_end.max(1), PAGE_READONLY);
    for section in &image.sections {
        let len = section.virtual_size.max(section.raw_size);
        if len == 0 {
            continue;
        }
        let exec = section.characteristics & IMAGE_SCN_MEM_EXECUTE != 0;
        let write = section.characteristics & IMAGE_SCN_MEM_WRITE != 0;
        let protect = match (exec, write) {
            (true, true) => PAGE_EXECUTE_READWRITE,
            (true, false) => PAGE_EXECUTE_READ,
            (false, true) => PAGE_READWRITE,
            (false, false) => PAGE_READONLY,
        };
        let _ = mem.protect(base + section.rva, len, protect);
    }
}

fn find_export<'a>(exports: &'a [Export], symbol: &ImportSymbol) -> Option<&'a Export> {
    match symbol {
        ImportSymbol::Name(name) => exports.iter().find(|e| e.name.as_deref() == Some(name)),
        ImportSymbol::Ordinal(ordinal) => exports.iter().find(|e| e.ordinal == u32::from(*ordinal)),
    }
}

/// Splits `"DLL.Symbol"` or `"DLL.#123"` into its parts.
fn parse_forwarder(forwarder: &str) -> Option<(String, ImportSymbol)> {
    let (dll, symbol) = forwarder.split_once('.')?;
    let symbol = match symbol.strip_prefix('#') {
        Some(ordinal) => ImportSymbol::Ordinal(ordinal.parse().ok()?),
        None => ImportSymbol::Name(symbol.to_string()),
    };
    Some((dll.to_string(), symbol))
}

/// A minimal PE32 header with no sections and empty data directories.
fn fake_pe_header(base: u32) -> Vec<u8> {
    let mut h = vec![0u8; 0x200];
    h[0..2].copy_from_slice(b"MZ");
    h[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    h[0x40..0x44].copy_from_slice(b"PE\0\0");
    let coff = 0x44;
    h[coff..coff + 2].copy_from_slice(&0x014cu16.to_le_bytes());
    h[coff + 16..coff + 18].copy_from_slice(&0xe0u16.to_le_bytes());
    h[coff + 18..coff + 20].copy_from_slice(&0x2102u16.to_le_bytes());
    let opt = coff + 20;
    h[opt..opt + 2].copy_from_slice(&0x010bu16.to_le_bytes());
    h[opt + 28..opt + 32].copy_from_slice(&base.to_le_bytes());
    h[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes());
    h[opt + 36..opt + 40].copy_from_slice(&0x200u32.to_le_bytes());
    h[opt + 56..opt + 60].copy_from_slice(&0x1000u32.to_le_bytes());
    h[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes());
    h[opt + 92..opt + 96].copy_from_slice(&16u32.to_le_bytes());
    h
}

/// Finds `name` in `dir` regardless of case.
pub fn find_file_nocase(dir: &Path, name: &str) -> Option<PathBuf> {
    let exact = dir.join(name);
    if exact.is_file() {
        return Some(exact);
    }
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name))
        .map(|e| e.path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::Section;

    fn table() -> &'static crate::win32::table::HostTable {
        crate::win32::host_table()
    }

    fn section(rva: u32, size: u32, characteristics: u32) -> Section {
        Section { name: ".x".into(), rva, virtual_size: size, raw_size: size, characteristics }
    }

    /// A synthetic DLL whose data holds a pointer to itself at RVA 0x1000.
    fn image(name: &str, base: u32, is_dll: bool, imports: Vec<Import>, exports: Vec<Export>) -> Image {
        let mut data = vec![0u8; 0x3000];
        data[0x1000..0x1004].copy_from_slice(&(base + 0x1010).to_le_bytes());
        Image {
            name: name.into(),
            base,
            size_of_image: 0x3000,
            entry: 0x1000,
            is_dll,
            sections: vec![section(0x1000, 0x1000, 0x6000_0020), section(0x2000, 0x1000, 0xc000_0040)],
            imports,
            exports,
            relocs: vec![0x1000],
            data,
        }
    }

    fn import(dll: &str, symbol: ImportSymbol, iat_rva: u32) -> Import {
        Import { dll: dll.into(), symbol, iat_rva }
    }

    fn export(name: Option<&str>, ordinal: u32, rva: u32, forwarder: Option<&str>) -> Export {
        Export { name: name.map(Into::into), ordinal, rva, forwarder: forwarder.map(Into::into) }
    }

    #[test]
    fn collision_relocates_second_image() {
        let mem = GuestMemory::new().unwrap();
        let mut loader = Loader::new(&mem, table()).unwrap();
        let a = image("A.dll", 0x2000_0000, true, vec![], vec![]);
        let b = image("B.dll", 0x2000_0000, true, vec![], vec![]);
        loader.load_images(&mem, vec![(a, "C:\\A.dll".into()), (b, "C:\\B.dll".into())]).unwrap();
        let a = loader.module_by_name("a").unwrap();
        let b = loader.module_by_name("B.DLL").unwrap();
        assert_eq!(a.base, 0x2000_0000);
        assert!(!a.relocated());
        assert!(b.relocated());
        assert_eq!(mem.read_u32(b.base + 0x1000).unwrap(), b.base + 0x1010);
        assert_eq!(mem.read_u32(a.base + 0x1000).unwrap(), a.base + 0x1010);
        assert_eq!(b.entry, b.base + 0x1000);
        assert_eq!(mem.query(b.base + 0x1000).protect, PAGE_EXECUTE_READ);
        assert_eq!(mem.query(b.base + 0x2000).protect, PAGE_READWRITE);
    }

    #[test]
    fn imports_bind_to_exports_forwarders_ordinals_and_stubs() {
        let mem = GuestMemory::new().unwrap();
        let mut loader = Loader::new(&mem, table()).unwrap();
        let lib = image(
            "Lib.dll",
            0x2100_0000,
            true,
            vec![],
            vec![
                export(Some("Direct"), 1, 0x1100, None),
                export(None, 7, 0x1200, None),
                export(Some("Forward"), 2, 0x2f00, Some("Lib.#7")),
                export(Some("ToHost"), 3, 0x2f10, Some("KERNEL32.GetTickCount")),
            ],
        );
        let exe = image(
            "Game.exe",
            0x2200_0000,
            false,
            vec![
                import("LIB.DLL", ImportSymbol::Name("Direct".into()), 0x2000),
                import("lib.dll", ImportSymbol::Ordinal(7), 0x2004),
                import("Lib.dll", ImportSymbol::Name("Forward".into()), 0x2008),
                import("Lib.dll", ImportSymbol::Name("ToHost".into()), 0x200c),
                import("KERNEL32.dll", ImportSymbol::Name("GetTickCount".into()), 0x2010),
                import("KERNEL32.dll", ImportSymbol::Name("NoSuchExport".into()), 0x2014),
            ],
            vec![],
        );
        loader.load_images(&mem, vec![(lib, "C:\\Lib.dll".into()), (exe, "C:\\Game.exe".into())]).unwrap();
        let iat = |slot: u32| mem.read_u32(0x2200_2000 + slot * 4).unwrap();
        assert_eq!(iat(0), 0x2100_1100);
        assert_eq!(iat(1), 0x2100_1200);
        assert_eq!(iat(2), 0x2100_1200);
        assert_eq!(iat(3), iat(4), "forwarded and direct host imports share one stub");
        let tick = loader.stub_at(iat(4)).unwrap();
        assert!(tick.implemented);
        assert_eq!((tick.dll.as_str(), tick.symbol.as_str()), ("kernel32", "GetTickCount"));
        assert!(loader.host_fn_at(iat(4)).is_some());
        let missing = loader.stub_at(iat(5)).unwrap();
        assert!(!missing.implemented, "unimplemented symbols still get a trap stub");
        assert_ne!(missing.func as usize, tick.func as usize);
        assert_eq!(mem.read_u8(iat(5)).unwrap(), STUB_FILL);
        assert!(loader.host_fn_at(iat(5) + 1).is_none());
        // GetProcAddress semantics: implemented host symbols only.
        let k32 = loader.module_by_name("kernel32.dll").unwrap().base;
        assert_eq!(mem.read_cstr_max(k32, 2).unwrap(), b"MZ");
        assert_eq!(loader.get_proc_address(&mem, k32, &ImportSymbol::Name("GetTickCount".into())), Some(iat(4)));
        assert_eq!(loader.get_proc_address(&mem, k32, &ImportSymbol::Name("NoSuchExport".into())), None);
        assert_eq!(loader.get_proc_address(&mem, 0x2100_0000, &ImportSymbol::Ordinal(7)), Some(0x2100_1200));
        assert_eq!(loader.init_order(), vec![0x2100_0000]);
    }

    #[test]
    fn unresolved_guest_import_is_an_error() {
        let mem = GuestMemory::new().unwrap();
        let mut loader = Loader::new(&mem, table()).unwrap();
        let lib = image("Lib.dll", 0x2100_0000, true, vec![], vec![]);
        let exe = image(
            "Game.exe",
            0x2200_0000,
            false,
            vec![import("Lib.dll", ImportSymbol::Name("Absent".into()), 0x2000)],
            vec![],
        );
        let err = loader
            .load_images(&mem, vec![(lib, "C:\\Lib.dll".into()), (exe, "C:\\Game.exe".into())])
            .unwrap_err();
        assert!(err.to_string().contains("Game.exe imports Lib.dll!Absent"), "{err}");
    }

    fn game_dir() -> Option<PathBuf> {
        std::env::var_os("XIII_GAME_DIR").map(PathBuf::from)
    }

    #[test]
    fn real_game_modules_load_and_bind() {
        let Some(dir) = game_dir() else {
            eprintln!("XIII_GAME_DIR not set, skipping");
            return;
        };
        let system = find_file_nocase(&dir, "system").expect("system dir");
        let mem = GuestMemory::new().unwrap();
        let mut loader = Loader::new(&mem, table()).unwrap();
        // `load_game` fails on any unresolved guest-to-guest import.
        loader.load_game(&mem, &system, "C:\\XIII\\System", GAME_MODULES, &HashMap::new()).unwrap();

        let game: Vec<&Module> = loader.modules().iter().filter(|m| !m.host).collect();
        assert_eq!(game.len(), GAME_MODULES.len());
        let mut all: Vec<&Module> = loader.modules().iter().collect();
        all.sort_by_key(|m| m.base);
        for pair in all.windows(2) {
            assert!(pair[0].base + pair[0].size <= pair[1].base, "{} overlaps {}", pair[0].name, pair[1].name);
        }
        for m in &all {
            assert!(m.base + m.size <= HOST_MODULES_BASE || m.host, "{} intrudes on the host range", m.name);
        }

        let relocated: BTreeSet<&str> = game.iter().filter(|m| m.relocated()).map(|m| m.name.as_str()).collect();
        assert_eq!(relocated, BTreeSet::from(["HXAudio.dll", "UWeb.dll"]));

        for module in &game {
            let image = module.image.as_ref().unwrap();
            let mapped = mem.read_bytes(module.base, image.size_of_image).unwrap();
            let delta = module.base.wrapping_sub(image.base);
            let mut expected = image.data.clone();
            for &rva in &image.relocs {
                let at = rva as usize;
                let v = u32::from_le_bytes(expected[at..at + 4].try_into().unwrap()).wrapping_add(delta);
                expected[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
            if let Some(field) = image_base_field(&expected) {
                expected[field..field + 4].copy_from_slice(&module.base.to_le_bytes());
            }
            for import in &image.imports {
                let at = import.iat_rva as usize;
                let bound = u32::from_le_bytes(mapped[at..at + 4].try_into().unwrap());
                expected[at..at + 4].copy_from_slice(&bound.to_le_bytes());
                let target_dll = loader.module_by_name(&import.dll).unwrap();
                if target_dll.host {
                    let stub = loader.stub_at(bound).expect("host import bound to a stub");
                    assert_eq!(stub.symbol, symbol_key(&import.dll, &import.symbol));
                } else {
                    let target = loader.module_containing(bound).unwrap_or_else(|| {
                        panic!("{} import {:?} bound outside any module", module.name, import.symbol)
                    });
                    assert!(!target.host);
                }
            }
            if let Some(first) = mapped.iter().zip(&expected).position(|(a, b)| a != b) {
                panic!("{}: mapped image differs from expected fixups at RVA {first:#x}", module.name);
            }
        }

        let exe = loader.exe().unwrap();
        assert_eq!((exe.name.as_str(), exe.base, exe.stack_reserve), ("XIII.exe", 0x1090_0000, 0x10_0000));
        let order = loader.init_order();
        let pos = |name: &str| order.iter().position(|&b| b == loader.module_by_name(name).unwrap().base).unwrap();
        assert!(pos("msvcr70") < pos("Core"));
        assert!(pos("Core") < pos("Engine"));
        assert!(pos("Engine") < pos("WinDrv"));
    }

    /// An override maps a module name to a host path outside the system
    /// directory; the module still loads and keeps its name and base.
    #[test]
    fn override_loads_executable_from_a_given_path() {
        let Some(dir) = game_dir() else {
            eprintln!("XIII_GAME_DIR not set, skipping");
            return;
        };
        let system = find_file_nocase(&dir, "system").expect("system dir");
        let exe_path = find_file_nocase(&system, "XIII.exe").expect("XIII.exe");
        // Resolve the executable through the override (its absolute path),
        // not by scanning the system directory for its name.
        let mut overrides = HashMap::new();
        overrides.insert(normalize_dll("XIII.exe"), exe_path);
        let mem = GuestMemory::new().unwrap();
        let mut loader = Loader::new(&mem, table()).unwrap();
        loader.load_game(&mem, &system, "C:\\XIII\\System", GAME_MODULES, &overrides).unwrap();
        let exe = loader.exe().unwrap();
        assert_eq!((exe.name.as_str(), exe.base), ("XIII.exe", 0x1090_0000));
        assert_eq!(exe.guest_path, "C:\\XIII\\System\\XIII.exe");
    }
}
