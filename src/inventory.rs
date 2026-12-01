//! Inventory of the system DLL imports the game modules need: every
//! symbol imported from a DLL that is not itself a game module, plus game
//! module exports that forward to such a DLL.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};

use crate::loader::{GAME_MODULES, find_file_nocase};
use crate::pe::{Image, ImportSymbol};
use crate::win32::host_table;
use crate::import_names::{normalize_dll, symbol_key};

#[derive(Default)]
pub struct DllImports {
    /// DLL name as first spelled in an import table.
    pub display: String,
    /// Symbol -> modules that need it.
    pub symbols: BTreeMap<String, BTreeSet<String>>,
}

pub struct Inventory {
    /// Keyed by normalized DLL name.
    pub dlls: BTreeMap<String, DllImports>,
}

impl Inventory {
    pub fn scan(game_dir: &Path) -> Result<Self> {
        let system = find_file_nocase(game_dir, "system")
            .filter(|p| p.is_dir())
            .with_context(|| format!("no System directory in {}", game_dir.display()))?;
        let guest: BTreeSet<String> = GAME_MODULES.iter().map(|m| normalize_dll(m)).collect();
        let mut dlls: BTreeMap<String, DllImports> = BTreeMap::new();
        let mut add = |dll: &str, symbol: String, module: &str| {
            let entry = dlls.entry(normalize_dll(dll)).or_default();
            if entry.display.is_empty() {
                entry.display = dll.to_string();
            }
            entry.symbols.entry(symbol).or_default().insert(module.to_string());
        };
        for name in GAME_MODULES {
            let path = find_file_nocase(&system, name).with_context(|| format!("{name} not found"))?;
            let image = Image::parse(name, &std::fs::read(&path)?)?;
            for import in &image.imports {
                if !guest.contains(&normalize_dll(&import.dll)) {
                    add(&import.dll, symbol_key(&import.dll, &import.symbol), name);
                }
            }
            for export in &image.exports {
                let Some((dll, symbol)) = export.forwarder.as_deref().and_then(|f| f.split_once('.')) else {
                    continue;
                };
                if guest.contains(&normalize_dll(dll)) {
                    continue;
                }
                let symbol = match symbol.strip_prefix('#').and_then(|o| o.parse().ok()) {
                    Some(ordinal) => symbol_key(dll, &ImportSymbol::Ordinal(ordinal)),
                    None => symbol.to_string(),
                };
                add(&format!("{dll}.dll"), symbol, name);
            }
        }
        Ok(Inventory { dlls })
    }

    pub fn is_implemented(dll: &str, symbol: &str) -> bool {
        host_table().get(dll, symbol).is_some()
    }

    /// (symbols, implemented) for one DLL.
    pub fn counts(&self, dll: &str) -> (usize, usize) {
        let Some(entry) = self.dlls.get(dll) else { return (0, 0) };
        let implemented = entry.symbols.keys().filter(|s| Self::is_implemented(dll, s)).count();
        (entry.symbols.len(), implemented)
    }

    pub fn report(&self) -> String {
        let mut out = String::new();
        let (mut total, mut implemented) = (0, 0);
        for (key, entry) in &self.dlls {
            let (n, done) = self.counts(key);
            total += n;
            implemented += done;
            let _ = writeln!(out, "{} ({n} symbols: {done} implemented, {} missing)", entry.display, n - done);
            for (symbol, modules) in &entry.symbols {
                let mark = if Self::is_implemented(key, symbol) { "impl" } else { "MISS" };
                let users: Vec<&str> = modules.iter().map(String::as_str).collect();
                let _ = writeln!(out, "  {mark}  {symbol:<36} {:>2}  {}", modules.len(), users.join(" "));
            }
            out.push('\n');
        }
        let _ = writeln!(out, "Summary");
        for (key, entry) in &self.dlls {
            let (n, done) = self.counts(key);
            let _ = writeln!(out, "  {:<14} {done:>4} / {n:<4} implemented, {:>4} missing", entry.display, n - done);
        }
        let _ = writeln!(
            out,
            "  {:<14} {implemented:>4} / {total:<4} implemented, {:>4} missing",
            "TOTAL",
            total - implemented
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_game_inventory() {
        let Some(dir) = std::env::var_os("XIII_GAME_DIR") else {
            eprintln!("XIII_GAME_DIR not set, skipping");
            return;
        };
        let inventory = Inventory::scan(Path::new(&dir)).unwrap();
        assert!(!inventory.dlls.contains_key("core"), "game modules are not host imports");
        let (kernel32, done) = inventory.counts("kernel32");
        assert!(kernel32 > 150 && done > 0);
        let wsock = &inventory.dlls["wsock32"];
        assert!(wsock.symbols.contains_key("WSAStartup"), "ordinal imports are named");
        let report = inventory.report();
        assert!(report.contains("TOTAL"));
    }
}
