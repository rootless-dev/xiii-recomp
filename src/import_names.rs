//! How imports are named: normalized DLL names and symbol keys, including
//! the names of system exports that the game imports by ordinal.

use crate::pe::ImportSymbol;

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
        "dsound" => DSOUND_ORDINALS.iter().find(|(o, _)| *o == ordinal).map(|(_, name)| *name),
        _ => None,
    }
}

/// DSOUND exports by ordinal (HXAudio imports `DirectSoundCreate8` as #11).
const DSOUND_ORDINALS: &[(u16, &str)] = &[
    (1, "DirectSoundCreate"),
    (2, "DirectSoundEnumerateA"),
    (3, "DirectSoundEnumerateW"),
    (6, "DirectSoundCaptureCreate"),
    (7, "DirectSoundCaptureEnumerateA"),
    (8, "DirectSoundCaptureEnumerateW"),
    (9, "GetDeviceID"),
    (10, "DirectSoundFullDuplexCreate"),
    (11, "DirectSoundCreate8"),
    (12, "DirectSoundCaptureCreate8"),
];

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
