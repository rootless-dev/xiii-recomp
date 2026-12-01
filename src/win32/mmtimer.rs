//! WINMM multimedia timer events and joysticks (none are attached).
//! Wave audio lives with the audio backend.
//!
//! A `timeSetEvent` timer runs on its own host thread with its own guest
//! thread context and calls the guest callback from there, as the
//! Windows timer thread does.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::abi::{Ctx, stdcall};
use super::guest_call::{CallConv, call};
use super::table::HostTable;
use super::thread::ThreadState;
use crate::cpu::Cpu;

pub fn register(t: &mut HostTable) {
    let w = "winmm";
    t.add(w, "timeSetEvent", stdcall!(time_set_event));
    t.add(w, "timeKillEvent", stdcall!(time_kill_event));
    t.add(w, "joyGetNumDevs", stdcall!(joy_get_num_devs));
    t.add(w, "joyGetPos", stdcall!(joy_get_pos));
    t.add(w, "joyGetPosEx", stdcall!(joy_get_pos));
    t.add(w, "joyGetDevCapsA", stdcall!(joy_get_dev_caps));
}

const TIME_PERIODIC: u32 = 0x0001;
const TIME_CALLBACK_FUNCTION: u32 = 0x0000;
const JOYERR_UNPLUGGED: u32 = 167;
const MMSYSERR_INVALPARAM: u32 = 11;

fn timers() -> &'static Mutex<HashMap<u32, Arc<AtomicBool>>> {
    static TIMERS: OnceLock<Mutex<HashMap<u32, Arc<AtomicBool>>>> = OnceLock::new();
    TIMERS.get_or_init(Default::default)
}

/// A guest CPU handed to the timer thread.
struct TimerCpu(Box<Cpu>);

// The CPU belongs to the timer thread only; it is moved there once.
unsafe impl Send for TimerCpu {}

fn time_set_event(ctx: &mut Ctx, delay: u32, _resolution: u32, callback: u32, user: u32, flags: u32) -> u32 {
    if callback == 0 || flags & 0x30 != TIME_CALLBACK_FUNCTION || delay == 0 {
        return 0;
    }
    let process = ctx.process.arc();
    let Ok((thread, cpu)) = process.new_thread(0, 0, 0x1_0000, false) else { return 0 };
    if let Some(record) = process.threads.lock().unwrap().records.get_mut(&thread) {
        record.state = ThreadState::Running;
    }
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let stop = Arc::new(AtomicBool::new(false));
    timers().lock().unwrap().insert(id, stop.clone());
    let periodic = flags & TIME_PERIODIC != 0;
    let cpu = TimerCpu(cpu);
    std::thread::Builder::new()
        .name(format!("mmtimer-{id}"))
        .spawn(move || {
            let mut cpu = cpu;
            let period = Duration::from_millis(u64::from(delay));
            let mut next = Instant::now() + period;
            loop {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                if stop.load(Ordering::Acquire) {
                    break;
                }
                call(&process, &mut cpu.0, callback, &[id, 0, user, 0, 0], CallConv::Stdcall);
                if !periodic {
                    break;
                }
                next += period;
            }
            timers().lock().unwrap().remove(&id);
            process.thread_exited(thread, 0);
        })
        .map_or(0, |_| id)
}

fn time_kill_event(_ctx: &mut Ctx, id: u32) -> u32 {
    match timers().lock().unwrap().remove(&id) {
        Some(stop) => {
            stop.store(true, Ordering::Release);
            0
        }
        None => MMSYSERR_INVALPARAM,
    }
}

fn joy_get_num_devs(_ctx: &mut Ctx) -> u32 {
    0
}

fn joy_get_pos(_ctx: &mut Ctx, _id: u32, _info: u32) -> u32 {
    JOYERR_UNPLUGGED
}

fn joy_get_dev_caps(_ctx: &mut Ctx, _id: u32, _caps: u32, _size: u32) -> u32 {
    JOYERR_UNPLUGGED
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use crate::win32::guest_call::{CallConv, ClosureGuest};
    use crate::win32::testing::TestEnv;

    #[test]
    fn timer_events_call_back_and_stop() {
        let mut env = TestEnv::new();
        let guest = ClosureGuest::new();
        let hits = Arc::new(AtomicU32::new(0));
        let h = hits.clone();
        guest.bind(0x7200_0000, 5, CallConv::Stdcall, move |_, args| {
            assert_eq!(args[2], 0xABCD);
            h.fetch_add(1, Ordering::SeqCst);
            0
        });
        env.process.set_guest_invoker(guest);
        let id = env.call("winmm", "timeSetEvent", &[5, 1, 0x7200_0000, 0xABCD, super::TIME_PERIODIC]);
        assert_ne!(id, 0);
        let start = std::time::Instant::now();
        while hits.load(Ordering::SeqCst) < 3 && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(hits.load(Ordering::SeqCst) >= 3);
        assert_eq!(env.call("winmm", "timeKillEvent", &[id]), 0);
        assert_eq!(env.call("winmm", "timeKillEvent", &[id]), super::MMSYSERR_INVALPARAM);
        std::thread::sleep(Duration::from_millis(30));
        let after = hits.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(hits.load(Ordering::SeqCst), after, "no calls after timeKillEvent");
        let one = env.call("winmm", "timeSetEvent", &[1, 1, 0x7200_0000, 0xABCD, 0]);
        assert_ne!(one, 0);
        assert_eq!(env.call("winmm", "joyGetNumDevs", &[]), 0);
        let info = env.alloc(52);
        assert_eq!(env.call("winmm", "joyGetPosEx", &[0, info]), super::JOYERR_UNPLUGGED);
    }
}
