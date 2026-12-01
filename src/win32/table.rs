//! Registry of host-implemented imports, keyed by (DLL, symbol).

use std::collections::{BTreeMap, BTreeSet};

use crate::cpu::GuestFn;
use crate::import_names::normalize_dll;
use crate::loader::HostImports;

/// One host implementation.
#[derive(Clone, Copy, Debug)]
pub struct HostFn {
    pub func: GuestFn,
    /// Argument bytes the callee pops (stdcall), or `None` for cdecl.
    pub stack_bytes: Option<u32>,
}

/// Every host import the runtime implements.
#[derive(Default)]
pub struct HostTable {
    map: BTreeMap<(String, String), HostFn>,
}

impl HostTable {
    /// Registers `symbol` of `dll`; registering the same pair twice is a bug.
    pub fn add(&mut self, dll: &str, symbol: &str, f: HostFn) {
        let key = (normalize_dll(dll), symbol.to_string());
        if self.map.insert(key, f).is_some() {
            panic!("host import {dll}!{symbol} registered twice");
        }
    }

    pub fn get(&self, dll: &str, symbol: &str) -> Option<HostFn> {
        self.map.get(&(normalize_dll(dll), symbol.to_string())).copied()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str, &HostFn)> {
        self.map.iter().map(|((dll, symbol), f)| (dll.as_str(), symbol.as_str(), f))
    }
}

impl HostImports for HostTable {
    fn implementation(&self, dll: &str, symbol: &str) -> Option<GuestFn> {
        self.get(dll, symbol).map(|f| f.func)
    }

    fn unimplemented(&self, dll: &str, symbol: &str) -> GuestFn {
        super::trap::missing_import(&format!("{dll}.dll"), symbol)
    }

    fn dlls(&self) -> BTreeSet<String> {
        self.map.keys().map(|(dll, _)| dll.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_symbols_get_distinct_traps() {
        let table = crate::win32::host_table();
        assert!(table.implementation("KERNEL32.dll", "GetTickCount").is_some());
        assert!(table.implementation("kernel32", "NoSuchFunction").is_none());
        let a = table.unimplemented("user32", "CreateWindowExA") as usize;
        let b = table.unimplemented("user32", "DestroyWindow") as usize;
        assert_ne!(a, b);
        assert!(table.dlls().contains("advapi32"));
    }
}
