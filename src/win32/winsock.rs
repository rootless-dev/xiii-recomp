//! WSOCK32 and WS2_32 on a machine without a network.
//!
//! The game's `IpDrv` uses Winsock for multiplayer, LAN browsing and
//! master server queries. The address helpers (`inet_addr`, `htons`, ...)
//! and name lookups of the local host work as on Windows; the network
//! itself is unavailable: `socket` fails with `WSAENETDOWN`, and every call
//! on a socket fails with `WSAENOTSOCK` (no socket can exist). The engine
//! handles both the way it handles an unplugged network cable.

use super::abi::{Ctx, stdcall};
use super::kernel32::Enc;
use super::table::HostTable;
use crate::mem::Fault;

const WSAEINVAL: u32 = 10022;
const WSAENOTSOCK: u32 = 10038;
const WSAENETDOWN: u32 = 10050;
const WSASYSNOTREADY: u32 = 10091;
const WSANOTINITIALISED: u32 = 10093;
const WSAHOST_NOT_FOUND: u32 = 11001;
const WSAEFAULT: u32 = 10014;
const SOCKET_ERROR: u32 = 0xFFFF_FFFF;
const INVALID_SOCKET: u32 = 0xFFFF_FFFF;
const INADDR_NONE: u32 = 0xFFFF_FFFF;
const AF_INET: u16 = 2;
const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

/// Size of `WSADATA`.
const WSADATA_SIZE: u32 = 400;
/// Per-process buffers returned by `inet_ntoa` and `gethostbyname`.
const SCRATCH_SIZE: u32 = 256;

/// Winsock state of a process.
#[derive(Default)]
pub struct Winsock {
    /// `WSAStartup` calls not yet matched by `WSACleanup`.
    started: u32,
    /// Guest buffer for the results Winsock owns (0 until first needed).
    scratch: u32,
}

pub fn register(t: &mut HostTable) {
    for dll in ["wsock32", "ws2_32"] {
        t.add(dll, "WSAStartup", stdcall!(wsa_startup));
        t.add(dll, "WSACleanup", stdcall!(wsa_cleanup));
        t.add(dll, "WSAGetLastError", stdcall!(wsa_get_last_error));
        t.add(dll, "WSASetLastError", stdcall!(wsa_set_last_error));
        t.add(dll, "__WSAFDIsSet", stdcall!(wsa_fd_is_set));
        t.add(dll, "htonl", stdcall!(htonl));
        t.add(dll, "ntohl", stdcall!(htonl));
        t.add(dll, "htons", stdcall!(htons));
        t.add(dll, "ntohs", stdcall!(htons));
        t.add(dll, "inet_addr", stdcall!(inet_addr));
        t.add(dll, "inet_ntoa", stdcall!(inet_ntoa));
        t.add(dll, "gethostname", stdcall!(gethostname));
        t.add(dll, "gethostbyname", stdcall!(gethostbyname));
        t.add(dll, "socket", stdcall!(socket));
        t.add(dll, "accept", stdcall!(no_socket_3));
        t.add(dll, "bind", stdcall!(no_socket_3));
        t.add(dll, "closesocket", stdcall!(no_socket_1));
        t.add(dll, "connect", stdcall!(no_socket_3));
        t.add(dll, "getpeername", stdcall!(no_socket_3));
        t.add(dll, "getsockname", stdcall!(no_socket_3));
        t.add(dll, "getsockopt", stdcall!(no_socket_5));
        t.add(dll, "setsockopt", stdcall!(no_socket_5));
        t.add(dll, "ioctlsocket", stdcall!(no_socket_3));
        t.add(dll, "listen", stdcall!(no_socket_2));
        t.add(dll, "recv", stdcall!(no_socket_4));
        t.add(dll, "send", stdcall!(no_socket_4));
        t.add(dll, "recvfrom", stdcall!(no_socket_6));
        t.add(dll, "sendto", stdcall!(no_socket_6));
        t.add(dll, "shutdown", stdcall!(no_socket_2));
        t.add(dll, "select", stdcall!(select));
    }
    let w = "ws2_32";
    t.add(w, "WSACreateEvent", stdcall!(wsa_create_event));
    t.add(w, "WSACloseEvent", stdcall!(wsa_close_event));
    t.add(w, "WSAWaitForMultipleEvents", stdcall!(wsa_wait_for_multiple_events));
    t.add(w, "WSAEventSelect", stdcall!(no_socket_3));
    t.add(w, "WSAEnumNetworkEvents", stdcall!(no_socket_3));
    t.add(w, "WSAIoctl", stdcall!(no_socket_9));
}

fn started(ctx: &mut Ctx) -> bool {
    if ctx.process.winsock.lock().unwrap().started > 0 {
        return true;
    }
    ctx.set_last_error(WSANOTINITIALISED);
    false
}

/// The process's Winsock-owned buffer.
fn scratch(ctx: &Ctx) -> Option<u32> {
    let mut ws = ctx.process.winsock.lock().unwrap();
    if ws.scratch == 0 {
        let mut heaps = ctx.process.heaps.lock().unwrap();
        ws.scratch = heaps.get_mut(ctx.process.process_heap)?.alloc(&ctx.process.mem, SCRATCH_SIZE, 0)?;
    }
    Some(ws.scratch)
}

fn wsa_startup(ctx: &mut Ctx, version: u32, data: u32) -> Result<u32, Fault> {
    if data == 0 {
        return Ok(WSAEFAULT);
    }
    let (major, minor) = (version & 0xff, (version >> 8) & 0xff);
    if major == 0 {
        return Ok(WSASYSNOTREADY);
    }
    // Winsock 2.2 accepts every request from 1.0 up.
    let (major, minor) = if major > 2 || (major == 2 && minor > 2) { (2, 2) } else { (major, minor) };
    let mem = ctx.mem();
    mem.fill(data, WSADATA_SIZE, 0)?;
    mem.write_u16(data, (major | minor << 8) as u16)?;
    mem.write_u16(data + 2, 0x0202)?;
    mem.write_cstr(data + 4, b"WinSock 2.0")?;
    mem.write_cstr(data + 261, b"Running")?;
    mem.write_u16(data + 390, 0x7fff)?;
    mem.write_u16(data + 392, 65467)?;
    ctx.process.winsock.lock().unwrap().started += 1;
    Ok(0)
}

fn wsa_cleanup(ctx: &mut Ctx) -> u32 {
    let mut ws = ctx.process.winsock.lock().unwrap();
    if ws.started == 0 {
        drop(ws);
        return ctx.fail(WSANOTINITIALISED, SOCKET_ERROR);
    }
    ws.started -= 1;
    0
}

fn wsa_get_last_error(ctx: &mut Ctx) -> u32 {
    ctx.last_error()
}

fn wsa_set_last_error(ctx: &mut Ctx, code: u32) {
    ctx.set_last_error(code);
}

/// `__WSAFDIsSet(s, set)`: no socket is ever in a set that Winsock filled.
fn wsa_fd_is_set(ctx: &mut Ctx, socket: u32, set: u32) -> Result<u32, Fault> {
    let count = ctx.mem().read_u32(set)?.min(64);
    for i in 0..count {
        if ctx.mem().read_u32(set + 4 + 4 * i)? == socket {
            return Ok(1);
        }
    }
    Ok(0)
}

fn htonl(_ctx: &mut Ctx, value: u32) -> u32 {
    value.swap_bytes()
}

fn htons(_ctx: &mut Ctx, value: u32) -> u32 {
    u32::from((value as u16).swap_bytes())
}

/// Parses an Internet address the way `inet_addr` does: one to four parts
/// separated by dots, each decimal, octal (leading `0`) or hexadecimal
/// (`0x`), the last part filling the remaining bytes. Returns the address
/// bytes in network order.
pub fn parse_inet_addr(text: &str) -> Option<[u8; 4]> {
    let text = text.trim_end_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in text.split('.') {
        let value = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') {
            u32::from_str_radix(&part[1..], 8).ok()?
        } else {
            part.parse::<u32>().ok()?
        };
        parts.push(value);
    }
    let value = match parts.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0xff_ffff => a << 24 | b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => a << 24 | b << 16 | c,
        [a, b, c, d] if [a, b, c, d].iter().all(|v| **v <= 0xff) => a << 24 | b << 16 | c << 8 | d,
        _ => return None,
    };
    Some(value.to_be_bytes())
}

fn inet_addr(ctx: &mut Ctx, text: u32) -> Result<u32, Fault> {
    if text == 0 {
        return Ok(INADDR_NONE);
    }
    let text = Enc::A.read(ctx.mem(), text)?;
    Ok(parse_inet_addr(&text).map_or(INADDR_NONE, u32::from_le_bytes))
}

fn inet_ntoa(ctx: &mut Ctx, address: u32) -> Result<u32, Fault> {
    let Some(buf) = scratch(ctx) else { return Ok(0) };
    let [a, b, c, d] = address.to_le_bytes();
    ctx.mem().write_cstr(buf, format!("{a}.{b}.{c}.{d}").as_bytes())?;
    Ok(buf)
}

/// The machine's name, as `GetComputerName` reports it.
fn host_name(ctx: &Ctx) -> String {
    let env = ctx.process.env.lock().unwrap();
    env.iter().find(|(k, _)| k.eq_ignore_ascii_case("COMPUTERNAME")).map_or_else(|| "localhost".into(), |(_, v)| v.clone())
}

fn gethostname(ctx: &mut Ctx, buf: u32, len: i32) -> Result<u32, Fault> {
    if !started(ctx) {
        return Ok(SOCKET_ERROR);
    }
    let name = host_name(ctx);
    if buf == 0 || len <= name.len() as i32 {
        return Ok(ctx.fail(WSAEFAULT, SOCKET_ERROR));
    }
    ctx.mem().write_cstr(buf, name.as_bytes())?;
    Ok(0)
}

/// `gethostbyname`: the local host (and `localhost`) resolve to the
/// loopback address, dotted addresses to themselves; there is no DNS.
fn gethostbyname(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    if !started(ctx) {
        return Ok(0);
    }
    let host = if name == 0 { host_name(ctx) } else { Enc::A.read(ctx.mem(), name)? };
    let address = if host.eq_ignore_ascii_case(&host_name(ctx)) || host.eq_ignore_ascii_case("localhost") {
        Some(LOOPBACK)
    } else {
        parse_inet_addr(&host)
    };
    let Some(address) = address else { return Ok(ctx.fail(WSAHOST_NOT_FOUND, 0)) };
    let Some(buf) = scratch(ctx) else { return Ok(0) };
    // HOSTENT { h_name, h_aliases, h_addrtype (u16), h_length (u16),
    // h_addr_list } followed by the lists, the address and the name.
    let aliases = buf + 16;
    let list = buf + 20;
    let addr = buf + 28;
    let text = buf + 32;
    let mem = ctx.mem();
    let host = host.chars().take((SCRATCH_SIZE - 33) as usize).collect::<String>();
    mem.write_u32(buf, text)?;
    mem.write_u32(buf + 4, aliases)?;
    mem.write_u16(buf + 8, AF_INET)?;
    mem.write_u16(buf + 10, 4)?;
    mem.write_u32(buf + 12, list)?;
    mem.write_u32(aliases, 0)?;
    mem.write_u32(list, addr)?;
    mem.write_u32(list + 4, 0)?;
    mem.write_bytes(addr, &address)?;
    mem.write_cstr(text, host.as_bytes())?;
    Ok(buf)
}

fn socket(ctx: &mut Ctx, _af: u32, _kind: u32, _protocol: u32) -> u32 {
    if !started(ctx) {
        return INVALID_SOCKET;
    }
    ctx.fail(WSAENETDOWN, INVALID_SOCKET)
}

/// Calls on a socket: none can exist.
fn not_a_socket(ctx: &mut Ctx) -> u32 {
    if !started(ctx) {
        return SOCKET_ERROR;
    }
    ctx.fail(WSAENOTSOCK, SOCKET_ERROR)
}

fn no_socket_1(ctx: &mut Ctx, _s: u32) -> u32 {
    not_a_socket(ctx)
}

fn no_socket_2(ctx: &mut Ctx, _s: u32, _a: u32) -> u32 {
    not_a_socket(ctx)
}

fn no_socket_3(ctx: &mut Ctx, _s: u32, _a: u32, _b: u32) -> u32 {
    not_a_socket(ctx)
}

fn no_socket_4(ctx: &mut Ctx, _s: u32, _a: u32, _b: u32, _c: u32) -> u32 {
    not_a_socket(ctx)
}

fn no_socket_5(ctx: &mut Ctx, _s: u32, _a: u32, _b: u32, _c: u32, _d: u32) -> u32 {
    not_a_socket(ctx)
}

fn no_socket_6(ctx: &mut Ctx, _s: u32, _a: u32, _b: u32, _c: u32, _d: u32, _e: u32) -> u32 {
    not_a_socket(ctx)
}

#[allow(clippy::too_many_arguments)]
fn no_socket_9(ctx: &mut Ctx, _s: u32, _a: u32, _b: u32, _c: u32, _d: u32, _e: u32, _f: u32, _g: u32, _h: u32) -> u32 {
    not_a_socket(ctx)
}

/// `select`: every set can only name sockets that do not exist.
fn select(ctx: &mut Ctx, _nfds: u32, read: u32, write: u32, except: u32, _timeout: u32) -> Result<u32, Fault> {
    if !started(ctx) {
        return Ok(SOCKET_ERROR);
    }
    let mut any = false;
    for set in [read, write, except] {
        if set != 0 && ctx.mem().read_u32(set)? != 0 {
            any = true;
        }
    }
    Ok(if any { ctx.fail(WSAENOTSOCK, SOCKET_ERROR) } else { ctx.fail(WSAEINVAL, SOCKET_ERROR) })
}

/// Winsock events are manual-reset kernel events.
fn wsa_create_event(ctx: &mut Ctx) -> u32 {
    super::guest_call::call_import(ctx.cpu, "kernel32", "CreateEventA", &[0, 1, 0, 0])
}

fn wsa_close_event(ctx: &mut Ctx, event: u32) -> u32 {
    super::guest_call::call_import(ctx.cpu, "kernel32", "CloseHandle", &[event])
}

fn wsa_wait_for_multiple_events(ctx: &mut Ctx, count: u32, events: u32, all: u32, timeout: u32, _alertable: u32) -> u32 {
    super::guest_call::call_import(ctx.cpu, "kernel32", "WaitForMultipleObjects", &[count, events, all, timeout])
}

#[cfg(test)]
mod tests {
    use super::parse_inet_addr;
    use crate::win32::testing::TestEnv;

    #[test]
    fn inet_addr_forms() {
        assert_eq!(parse_inet_addr("192.168.1.2"), Some([192, 168, 1, 2]));
        assert_eq!(parse_inet_addr("127.1"), Some([127, 0, 0, 1]));
        assert_eq!(parse_inet_addr("0x7f.0.0.01"), Some([127, 0, 0, 1]));
        assert_eq!(parse_inet_addr("256.0.0.1"), None);
        assert_eq!(parse_inet_addr("master.example.com"), None);
        assert_eq!(parse_inet_addr(""), None);
    }

    #[test]
    fn local_names_resolve_and_sockets_fail() {
        let mut env = TestEnv::new();
        let data = env.alloc(400);
        assert_eq!(env.call("wsock32", "WSAStartup", &[0x0101, data]), 0);
        assert_eq!(env.mem().read_u16(data).unwrap(), 0x0101);
        let addr = env.cstr("10.0.0.7");
        assert_eq!(env.call("wsock32", "inet_addr", &[addr]), u32::from_le_bytes([10, 0, 0, 7]));
        let text = env.call("wsock32", "inet_ntoa", &[u32::from_le_bytes([10, 0, 0, 7])]);
        assert_eq!(env.read_cstr(text), "10.0.0.7");
        assert_eq!(env.call("wsock32", "htons", &[0x1234]), 0x3412);
        let localhost = env.cstr("localhost");
        let hostent = env.call("wsock32", "gethostbyname", &[localhost]);
        assert_ne!(hostent, 0);
        let list = env.mem().read_u32(hostent + 12).unwrap();
        let first = env.mem().read_u32(list).unwrap();
        assert_eq!(env.mem().read_bytes(first, 4).unwrap(), [127, 0, 0, 1]);
        let unknown = env.cstr("master.example.com");
        assert_eq!(env.call("wsock32", "gethostbyname", &[unknown]), 0);
        assert_eq!(env.call("wsock32", "WSAGetLastError", &[]), super::WSAHOST_NOT_FOUND);
        assert_eq!(env.call("wsock32", "socket", &[2, 2, 17]), super::INVALID_SOCKET);
        assert_eq!(env.call("wsock32", "WSAGetLastError", &[]), super::WSAENETDOWN);
        assert_eq!(env.call("wsock32", "WSACleanup", &[]), 0);
        assert_eq!(env.call("wsock32", "socket", &[2, 2, 17]), super::INVALID_SOCKET);
        assert_eq!(env.call("wsock32", "WSAGetLastError", &[]), super::WSANOTINITIALISED);
    }
}
