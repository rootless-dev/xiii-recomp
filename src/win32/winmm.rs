//! WINMM: the multimedia timer. Wave audio output belongs to the audio
//! backend and is not implemented here.

use super::abi::{Ctx, stdcall};
use super::kernel32::tick_count;
use super::table::HostTable;
use crate::mem::Fault;

const TIMERR_NOERROR: u32 = 0;
const TIMERR_NOCANDO: u32 = 97;

pub fn register(t: &mut HostTable) {
    let w = "winmm";
    t.add(w, "timeGetTime", stdcall!(time_get_time));
    t.add(w, "timeBeginPeriod", stdcall!(time_period));
    t.add(w, "timeEndPeriod", stdcall!(time_period));
    t.add(w, "timeGetDevCaps", stdcall!(time_get_dev_caps));
}

fn time_get_time(ctx: &mut Ctx) -> u32 {
    tick_count(ctx.process.start)
}

/// The host timer already has millisecond resolution.
fn time_period(_ctx: &mut Ctx, period: u32) -> u32 {
    if period == 0 { TIMERR_NOCANDO } else { TIMERR_NOERROR }
}

/// Fills a `TIMECAPS` (8 bytes).
fn time_get_dev_caps(ctx: &mut Ctx, caps: u32, size: u32) -> Result<u32, Fault> {
    if size < 8 {
        return Ok(TIMERR_NOCANDO);
    }
    ctx.mem().write_u32(caps, 1)?;
    ctx.mem().write_u32(caps + 4, 1_000_000)?;
    Ok(TIMERR_NOERROR)
}

#[cfg(test)]
mod tests {
    use crate::win32::testing::TestEnv;

    #[test]
    fn multimedia_timer() {
        let mut env = TestEnv::new();
        let a = env.call("winmm", "timeGetTime", &[]);
        let b = env.call("kernel32", "GetTickCount", &[]);
        assert!(b >= a && b - a < 1000);
        assert_eq!(env.call("winmm", "timeBeginPeriod", &[1]), 0);
        assert_eq!(env.call("winmm", "timeEndPeriod", &[1]), 0);
        assert_eq!(env.call("winmm", "timeBeginPeriod", &[0]), 97);
        let caps = env.alloc(8);
        assert_eq!(env.call("winmm", "timeGetDevCaps", &[caps, 8]), 0);
        assert_eq!(env.u32_at(caps), 1);
    }
}
