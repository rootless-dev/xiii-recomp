//! OLE32: GUID generation. COM activation is not implemented.

use super::abi::{Ctx, stdcall};
use super::table::HostTable;
use crate::mem::Fault;

const S_OK: u32 = 0;

pub fn register(t: &mut HostTable) {
    t.add("ole32", "CoCreateGuid", stdcall!(co_create_guid));
}

/// A random (version 4) GUID.
fn co_create_guid(ctx: &mut Ctx, guid: u32) -> Result<u32, Fault> {
    let mut bytes = [0u8; 16];
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    // Data3 is little-endian: its high nibble is in byte 7.
    bytes[7] = (bytes[7] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    ctx.mem().write_bytes(guid, &bytes)?;
    Ok(S_OK)
}

#[cfg(test)]
mod tests {
    use crate::win32::testing::TestEnv;

    #[test]
    fn guids_are_random_v4() {
        let mut env = TestEnv::new();
        let a = env.alloc(16);
        let b = env.alloc(16);
        assert_eq!(env.call("ole32", "CoCreateGuid", &[a]), 0);
        assert_eq!(env.call("ole32", "CoCreateGuid", &[b]), 0);
        let ga = env.mem().read_bytes(a, 16).unwrap();
        assert_ne!(ga, env.mem().read_bytes(b, 16).unwrap());
        assert_eq!(ga[7] >> 4, 4);
    }
}
