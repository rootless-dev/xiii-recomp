//! Registry of host-implemented imports, keyed by (DLL, symbol).

use std::collections::{BTreeMap, BTreeSet};

use crate::cpu::GuestFn;
use crate::pe::ImportSymbol;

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

    /// DLLs with at least one implemented symbol (normalized names).
    pub fn dlls(&self) -> BTreeSet<String> {
        self.map.keys().map(|(dll, _)| dll.clone()).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str, &HostFn)> {
        self.map.iter().map(|((dll, symbol), f)| (dll.as_str(), symbol.as_str(), f))
    }
}

/// Lower-cased module name without directory and without a `.dll` suffix.
pub fn normalize_dll(name: &str) -> String {
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let lower = file.to_ascii_lowercase();
    lower.strip_suffix(".dll").map(str::to_string).unwrap_or(lower)
}

/// The symbol name used as registry key: the name, the well-known name of
/// an ordinal, or `#<ordinal>`.
pub fn symbol_key(dll: &str, symbol: &ImportSymbol) -> String {
    match symbol {
        ImportSymbol::Name(name) => name.clone(),
        ImportSymbol::Ordinal(ordinal) => ordinal_name(&normalize_dll(dll), *ordinal)
            .map(str::to_string)
            .unwrap_or_else(|| format!("#{ordinal}")),
    }
}

/// Names of the system exports that the game imports by ordinal.
pub fn ordinal_name(dll: &str, ordinal: u16) -> Option<&'static str> {
    match dll {
        "wsock32" | "ws2_32" => WINSOCK_ORDINALS
            .iter()
            .find(|(o, _)| *o == ordinal)
            .map(|(_, name)| *name),
        _ => None,
    }
}

/// Winsock 1.1 ordinals, shared by WSOCK32 and WS2_32.
const WINSOCK_ORDINALS: &[(u16, &str)] = &[
    (1, "accept"),
    (2, "bind"),
    (3, "closesocket"),
    (4, "connect"),
    (5, "getpeername"),
    (6, "getsockname"),
    (7, "getsockopt"),
    (8, "htonl"),
    (9, "htons"),
    (10, "inet_addr"),
    (11, "inet_ntoa"),
    (12, "ioctlsocket"),
    (13, "listen"),
    (14, "ntohl"),
    (15, "ntohs"),
    (16, "recv"),
    (17, "recvfrom"),
    (18, "select"),
    (19, "send"),
    (20, "sendto"),
    (21, "setsockopt"),
    (22, "shutdown"),
    (23, "socket"),
    (51, "gethostbyaddr"),
    (52, "gethostbyname"),
    (53, "getprotobyname"),
    (54, "getprotobynumber"),
    (55, "getservbyname"),
    (56, "getservbyport"),
    (57, "gethostname"),
    (101, "WSAAsyncSelect"),
    (102, "WSAAsyncGetHostByAddr"),
    (103, "WSAAsyncGetHostByName"),
    (104, "WSAAsyncGetProtoByNumber"),
    (105, "WSAAsyncGetProtoByName"),
    (106, "WSAAsyncGetServByPort"),
    (107, "WSAAsyncGetServByName"),
    (108, "WSACancelAsyncRequest"),
    (109, "WSASetBlockingHook"),
    (110, "WSAUnhookBlockingHook"),
    (111, "WSAGetLastError"),
    (112, "WSASetLastError"),
    (113, "WSACancelBlockingCall"),
    (114, "WSAIsBlocking"),
    (115, "WSAStartup"),
    (116, "WSACleanup"),
    (151, "__WSAFDIsSet"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dll_names_normalize() {
        assert_eq!(normalize_dll("KERNEL32.dll"), "kernel32");
        assert_eq!(normalize_dll("C:\\Windows\\System32\\User32.DLL"), "user32");
        assert_eq!(normalize_dll("d3d8"), "d3d8");
    }

    #[test]
    fn winsock_ordinals_have_names() {
        assert_eq!(symbol_key("WSOCK32.dll", &ImportSymbol::Ordinal(115)), "WSAStartup");
        assert_eq!(symbol_key("WS2_32.dll", &ImportSymbol::Ordinal(23)), "socket");
        assert_eq!(symbol_key("USER32.dll", &ImportSymbol::Ordinal(7)), "#7");
    }
}
