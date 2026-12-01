use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::audio::{Engine, Renderer};
use crate::win32::guest_call::{CallConv, ClosureGuest};
use crate::win32::testing::TestEnv;

const PROC: u32 = 0x7300_0000;

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn manual(env: &TestEnv, rate: u32) -> Renderer {
    let (engine, renderer) = Engine::manual(rate);
    sound::install(&env.process, engine);
    renderer
}

fn render(renderer: &mut Renderer, frames: usize) {
    let mut out = vec![[0.0f32; 2]; frames];
    renderer.render_stereo(&mut out);
}

fn wave_format(env: &mut TestEnv, rate: u32, channels: u16, bits: u16) -> u32 {
    let wfx = env.alloc(18);
    let block = channels * bits / 8;
    let mem = env.mem();
    mem.write_u16(wfx, 1).unwrap();
    mem.write_u16(wfx + 2, channels).unwrap();
    mem.write_u32(wfx + 4, rate).unwrap();
    mem.write_u32(wfx + 8, rate * u32::from(block)).unwrap();
    mem.write_u16(wfx + 12, block).unwrap();
    mem.write_u16(wfx + 14, bits).unwrap();
    wfx
}

fn header(env: &mut TestEnv, bytes: u32) -> u32 {
    let data = env.alloc(bytes);
    let hdr = env.alloc(WAVEHDR_SIZE);
    env.mem().write_u32(hdr, data).unwrap();
    env.mem().write_u32(hdr + 4, bytes).unwrap();
    hdr
}

fn flags(env: &TestEnv, hdr: u32) -> u32 {
    env.u32_at(hdr + 16)
}

#[test]
fn function_callbacks_report_open_done_and_close() {
    let mut env = TestEnv::new();
    let mut renderer = manual(&env, 22_050);
    let messages = Arc::new(Mutex::new(Vec::new()));
    let guest = ClosureGuest::new();
    let log = messages.clone();
    guest.bind(PROC, 5, CallConv::Stdcall, move |_, args| {
        assert_eq!(args[2], 0x1234, "instance data");
        log.lock().unwrap().push((args[1], args[3]));
        0
    });
    env.process.set_guest_invoker(guest);

    let wfx = wave_format(&mut env, 22_050, 1, 16);
    let out = env.alloc(4);
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, WAVE_MAPPER, wfx, PROC, 0x1234, CALLBACK_FUNCTION]), 0);
    let hwo = env.u32_at(out);
    assert_eq!(*messages.lock().unwrap(), vec![(WOM_OPEN, 0)]);

    let (a, b) = (header(&mut env, 2_000), header(&mut env, 2_000));
    assert_eq!(env.call("winmm", "waveOutWrite", &[hwo, a, WAVEHDR_SIZE]), WAVERR_UNPREPARED);
    for hdr in [a, b] {
        assert_eq!(env.call("winmm", "waveOutPrepareHeader", &[hwo, hdr, WAVEHDR_SIZE]), 0);
        assert_eq!(flags(&env, hdr), WHDR_PREPARED);
        assert_eq!(env.call("winmm", "waveOutWrite", &[hwo, hdr, WAVEHDR_SIZE]), 0);
        assert_eq!(flags(&env, hdr), WHDR_PREPARED | WHDR_INQUEUE);
    }
    assert_eq!(env.call("winmm", "waveOutWrite", &[hwo, a, WAVEHDR_SIZE]), WAVERR_STILLPLAYING);
    assert_eq!(env.call("winmm", "waveOutUnprepareHeader", &[hwo, a, WAVEHDR_SIZE]), WAVERR_STILLPLAYING);

    render(&mut renderer, 1_500);
    wait_until("WOM_DONE", || messages.lock().unwrap().len() == 2);
    assert_eq!(messages.lock().unwrap()[1], (WOM_DONE, a));
    assert_eq!(flags(&env, a), WHDR_PREPARED | WHDR_DONE);
    assert_eq!(flags(&env, b), WHDR_PREPARED | WHDR_INQUEUE);

    let time = env.alloc(12);
    for (kind, expected_kind, value) in [(TIME_SAMPLES, TIME_SAMPLES, 1_500), (TIME_MS, TIME_MS, 68), (TIME_BYTES, TIME_BYTES, 3_000), (8, TIME_BYTES, 3_000)] {
        env.mem().write_u32(time, kind).unwrap();
        assert_eq!(env.call("winmm", "waveOutGetPosition", &[hwo, time, 12]), 0);
        assert_eq!((env.u32_at(time), env.u32_at(time + 4)), (expected_kind, value));
    }

    assert_eq!(env.call("winmm", "waveOutClose", &[hwo]), WAVERR_STILLPLAYING);
    assert_eq!(env.call("winmm", "waveOutReset", &[hwo]), 0);
    assert_eq!(flags(&env, b), WHDR_PREPARED | WHDR_DONE, "reset finishes queued headers before returning");
    assert_eq!(messages.lock().unwrap()[2], (WOM_DONE, b));
    env.mem().write_u32(time, TIME_SAMPLES).unwrap();
    env.call("winmm", "waveOutGetPosition", &[hwo, time, 12]);
    assert_eq!(env.u32_at(time + 4), 0, "reset rewinds the position");

    for hdr in [a, b] {
        assert_eq!(env.call("winmm", "waveOutUnprepareHeader", &[hwo, hdr, WAVEHDR_SIZE]), 0);
        assert_eq!(flags(&env, hdr), WHDR_DONE);
    }
    assert_eq!(env.call("winmm", "waveOutClose", &[hwo]), 0);
    assert_eq!(messages.lock().unwrap()[3], (WOM_CLOSE, 0));
    assert_eq!(env.call("winmm", "waveOutClose", &[hwo]), MMSYSERR_INVALHANDLE);
}

#[test]
fn polled_headers_and_events_follow_real_time_playback() {
    // Bink opens the device with CALLBACK_NULL and polls WHDR_DONE.
    let mut env = TestEnv::new();
    let wfx = wave_format(&mut env, 44_100, 2, 16);
    let out = env.alloc(4);
    let event = env.call("kernel32", "CreateEventA", &[0, 0, 0, 0]);
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, WAVE_MAPPER, wfx, event, 0, CALLBACK_EVENT]), 0);
    let hwo = env.u32_at(out);
    assert_eq!(env.call("kernel32", "WaitForSingleObject", &[event, 0]), 0, "WOM_OPEN signals the event");
    assert_eq!(env.call("winmm", "waveOutSetVolume", &[hwo, 0x4000_8000]), 0);
    let volume = env.alloc(4);
    assert_eq!(env.call("winmm", "waveOutGetVolume", &[hwo, volume]), 0);
    assert_eq!(env.u32_at(volume), 0x4000_8000);

    // 50 ms of audio.
    let hdr = header(&mut env, 44_100 / 20 * 4);
    env.call("winmm", "waveOutPrepareHeader", &[hwo, hdr, WAVEHDR_SIZE]);
    let start = Instant::now();
    assert_eq!(env.call("winmm", "waveOutWrite", &[hwo, hdr, WAVEHDR_SIZE]), 0);
    assert_eq!(env.call("kernel32", "WaitForSingleObject", &[event, 2_000]), 0);
    let elapsed = start.elapsed();
    assert!(flags(&env, hdr) & WHDR_DONE != 0);
    assert!(elapsed >= Duration::from_millis(40) && elapsed < Duration::from_millis(500), "done after {elapsed:?}");

    // Paused devices hold their position.
    let time = env.alloc(12);
    let position = |env: &mut TestEnv| {
        env.mem().write_u32(time, TIME_SAMPLES).unwrap();
        env.call("winmm", "waveOutGetPosition", &[hwo, time, 12]);
        env.u32_at(time + 4)
    };
    // The block is reported done once mixed; the play position reaches
    // its end within one more piece.
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(position(&mut env), 44_100 / 20);
    assert_eq!(env.call("winmm", "waveOutPause", &[hwo]), 0);
    env.call("winmm", "waveOutWrite", &[hwo, hdr, WAVEHDR_SIZE]);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(position(&mut env), 44_100 / 20);
    assert_eq!(flags(&env, hdr) & WHDR_DONE, 0);
    assert_eq!(env.call("winmm", "waveOutRestart", &[hwo]), 0);
    wait_until("the second pass", || flags(&env, hdr) & WHDR_DONE != 0);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(position(&mut env), 44_100 / 10);
    env.call("winmm", "waveOutUnprepareHeader", &[hwo, hdr, WAVEHDR_SIZE]);
    assert_eq!(env.call("winmm", "waveOutClose", &[hwo]), 0);
}

#[test]
fn formats_devices_and_capabilities() {
    let mut env = TestEnv::new();
    assert_eq!(env.call("winmm", "waveOutGetNumDevs", &[]), 1);
    let caps = env.alloc(84);
    assert_eq!(env.call("winmm", "waveOutGetDevCapsA", &[0, caps, 52]), 0);
    assert_eq!(env.read_cstr(caps + 8), DEVICE_NAME);
    assert_eq!(env.u32_at(caps + 48), SUPPORT);
    assert_eq!(env.call("winmm", "waveOutGetDevCapsW", &[WAVE_MAPPER, caps, 84]), 0);
    assert_eq!(env.read_wstr(caps + 8), DEVICE_NAME);
    assert_eq!(env.call("winmm", "waveOutGetDevCapsA", &[3, caps, 52]), MMSYSERR_BADDEVICEID);

    let out = env.alloc(4);
    let good = wave_format(&mut env, 22_050, 2, 8);
    assert_eq!(env.call("winmm", "waveOutOpen", &[0, 0, good, 0, 0, WAVE_FORMAT_QUERY]), 0);
    let bad = wave_format(&mut env, 22_050, 2, 16);
    env.mem().write_u16(bad + 12, 3).unwrap();
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, 0, bad, 0, 0, 0]), WAVERR_BADFORMAT);
    let six = wave_format(&mut env, 48_000, 6, 16);
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, 0, six, 0, 0, 0]), WAVERR_BADFORMAT);
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, 7, good, 0, 0, 0]), MMSYSERR_BADDEVICEID);
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, 0, good, 0, 0, 0x4_0000]), MMSYSERR_INVALFLAG);
    assert_eq!(env.call("winmm", "waveOutReset", &[0xDEAD]), MMSYSERR_INVALHANDLE);

    // A looping header plays its loop count before the next one.
    let mut renderer = manual(&env, 22_050);
    assert_eq!(env.call("winmm", "waveOutOpen", &[out, 0, good, 0, 0, 0]), 0);
    let hwo = env.u32_at(out);
    let looped = header(&mut env, 200);
    env.mem().write_u32(looped + 16, WHDR_BEGINLOOP | WHDR_ENDLOOP).unwrap();
    env.mem().write_u32(looped + 20, 3).unwrap();
    env.call("winmm", "waveOutPrepareHeader", &[hwo, looped, WAVEHDR_SIZE]);
    assert_eq!(env.call("winmm", "waveOutWrite", &[hwo, looped, WAVEHDR_SIZE]), 0);
    render(&mut renderer, 250);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(flags(&env, looped) & WHDR_DONE, 0, "still looping after 2.5 passes");
    render(&mut renderer, 60);
    wait_until("the loop to finish", || flags(&env, looped) & WHDR_DONE != 0);
    let time = env.alloc(12);
    env.mem().write_u32(time, TIME_SAMPLES).unwrap();
    env.call("winmm", "waveOutGetPosition", &[hwo, time, 12]);
    assert_eq!(env.u32_at(time + 4), 300);
    env.call("winmm", "waveOutUnprepareHeader", &[hwo, looped, WAVEHDR_SIZE]);
    assert_eq!(env.call("winmm", "waveOutClose", &[hwo]), 0);
}
