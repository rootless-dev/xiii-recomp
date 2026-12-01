//! DirectSound driven through guest vtables, following the call sequences
//! of HXAudio.dll (the game's sound engine) and binkw32.dll (movies).

use std::time::{Duration, Instant};

use super::buffer::{DSBPN_OFFSETSTOP, DSBSTATUS_LOOPING, DSBSTATUS_PLAYING};
use super::spatial::{DS3D_DEFERRED, DS3DBUFFER_SIZE};
use super::*;
use crate::audio::{Engine, Renderer};
use crate::win32::com::{E_NOINTERFACE, call_method};
use crate::win32::guest_call::{self, CallConv};
use crate::win32::sound;
use crate::win32::testing::TestEnv;

// IDirectSound8 vtable slots.
const DS_CREATE_SOUND_BUFFER: u32 = 3;
const DS_GET_CAPS: u32 = 4;
const DS_DUPLICATE: u32 = 5;
const DS_SET_COOPERATIVE_LEVEL: u32 = 6;
const DS_INITIALIZE: u32 = 10;
// IDirectSoundBuffer8 vtable slots.
const QUERY_INTERFACE: u32 = 0;
const ADD_REF: u32 = 1;
const RELEASE: u32 = 2;
const B_GET_CAPS: u32 = 3;
const B_GET_CURRENT_POSITION: u32 = 4;
const B_GET_FORMAT: u32 = 5;
const B_GET_VOLUME: u32 = 6;
const B_GET_FREQUENCY: u32 = 8;
const B_GET_STATUS: u32 = 9;
const B_LOCK: u32 = 11;
const B_PLAY: u32 = 12;
const B_SET_CURRENT_POSITION: u32 = 13;
const B_SET_FORMAT: u32 = 14;
const B_SET_VOLUME: u32 = 15;
const B_SET_PAN: u32 = 16;
const B_SET_FREQUENCY: u32 = 17;
const B_STOP: u32 = 18;
const B_UNLOCK: u32 = 19;
const B_RESTORE: u32 = 20;
// IDirectSoundNotify, IDirectSound3DBuffer, IDirectSound3DListener.
const N_SET_POSITIONS: u32 = 3;
const B3D_SET_ALL: u32 = 12;
const B3D_SET_POSITION: u32 = 19;
const B3D_GET_ALL: u32 = 3;
const L_SET_POSITION: u32 = 14;
const L_COMMIT: u32 = 17;

const DSBLOCK_FROMWRITECURSOR: u32 = 1;
const DSBLOCK_ENTIREBUFFER: u32 = 2;

fn manual(env: &TestEnv, rate: u32) -> Renderer {
    let (engine, renderer) = Engine::manual(rate);
    sound::install(&env.process, engine);
    renderer
}

fn render(renderer: &mut Renderer, frames: usize) -> Vec<[f32; 2]> {
    let mut out = vec![[0.0f32; 2]; frames];
    renderer.render_stereo(&mut out);
    out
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

fn guid_at(env: &mut TestEnv, guid: &Guid) -> u32 {
    let addr = env.alloc(16);
    env.mem().write_bytes(addr, guid).unwrap();
    addr
}

fn create_device(env: &mut TestEnv) -> u32 {
    let out = env.alloc(4);
    assert_eq!(env.call("dsound", "DirectSoundCreate8", &[0, out, 0]), DS_OK);
    let ds = env.u32_at(out);
    assert_eq!(call_method(env, ds, DS_SET_COOPERATIVE_LEVEL, &[0x1234, DSSCL_PRIORITY]), DS_OK);
    ds
}

/// `CreateSoundBuffer` with a DirectX 7 `DSBUFFERDESC`.
fn create_buffer(env: &mut TestEnv, ds: u32, flags: u32, bytes: u32, wfx: u32) -> Result<u32, u32> {
    let desc = env.alloc(36);
    env.mem().write_u32(desc, 36).unwrap();
    env.mem().write_u32(desc + 4, flags).unwrap();
    env.mem().write_u32(desc + 8, bytes).unwrap();
    env.mem().write_u32(desc + 16, wfx).unwrap();
    let out = env.alloc(4);
    match call_method(env, ds, DS_CREATE_SOUND_BUFFER, &[desc, out, 0]) {
        DS_OK => Ok(env.u32_at(out)),
        error => Err(error),
    }
}

fn query(env: &mut TestEnv, this: u32, iid: &Guid) -> Result<u32, u32> {
    let riid = guid_at(env, iid);
    let out = env.alloc(4);
    match call_method(env, this, QUERY_INTERFACE, &[riid, out]) {
        0 => Ok(env.u32_at(out)),
        error => Err(error),
    }
}

/// Locks `bytes` at `offset` and returns ((ptr1, len1), (ptr2, len2)).
fn lock(env: &mut TestEnv, buffer: u32, offset: u32, bytes: u32, flags: u32) -> ((u32, u32), (u32, u32)) {
    let cells = env.alloc(16);
    let r = call_method(env, buffer, B_LOCK, &[offset, bytes, cells, cells + 4, cells + 8, cells + 12, flags]);
    assert_eq!(r, DS_OK);
    ((env.u32_at(cells), env.u32_at(cells + 4)), (env.u32_at(cells + 8), env.u32_at(cells + 12)))
}

fn position(env: &mut TestEnv, buffer: u32) -> (u32, u32) {
    let cells = env.alloc(8);
    assert_eq!(call_method(env, buffer, B_GET_CURRENT_POSITION, &[cells, cells + 4]), DS_OK);
    (env.u32_at(cells), env.u32_at(cells + 4))
}

fn status(env: &mut TestEnv, buffer: u32) -> u32 {
    let cell = env.alloc(4);
    assert_eq!(call_method(env, buffer, B_GET_STATUS, &[cell]), DS_OK);
    env.u32_at(cell)
}

fn sine_into(env: &TestEnv, addr: u32, frames: u32, rate: u32, freq: f64, amplitude: f64) {
    let bytes = crate::audio::tests::sine_i16(rate, freq, frames as usize, amplitude, 1);
    env.mem().write_bytes(addr, &bytes).unwrap();
}

#[test]
fn every_sound_import_of_the_game_is_implemented() {
    let Some(dir) = std::env::var_os("XIII_GAME_DIR") else {
        eprintln!("XIII_GAME_DIR not set, skipping");
        return;
    };
    let inventory = crate::inventory::Inventory::scan(std::path::Path::new(&dir)).unwrap();
    for dll in ["dsound", "winmm"] {
        let (total, implemented) = inventory.counts(dll);
        assert!(total > 0, "the game imports {dll}");
        assert_eq!(implemented, total, "{dll} imports implemented");
    }
    assert!(crate::inventory::Inventory::is_implemented("dsound", "DirectSoundCreate"), "binkw32 resolves it with GetProcAddress");
}

#[test]
fn hxaudio_static_voice() {
    let mut env = TestEnv::new();
    let mut renderer = manual(&env, 44_100);
    let ds = create_device(&mut env);

    // Primary buffer: DSBCAPS_PRIMARYBUFFER | DSBCAPS_CTRL3D, 44.1 kHz 16-bit stereo.
    let primary = create_buffer(&mut env, ds, 0x11, 0, 0).unwrap();
    let mix = wave_format(&mut env, 44_100, 2, 16);
    assert_eq!(call_method(&mut env, primary, B_SET_FORMAT, &[mix]), DS_OK);
    let caps = env.alloc(DSCAPS_SIZE);
    env.mem().write_u32(caps, DSCAPS_SIZE).unwrap();
    assert_eq!(call_method(&mut env, ds, DS_GET_CAPS, &[caps]), DS_OK);
    assert_eq!(env.u32_at(caps + 12), DSBFREQUENCY_MAX);

    // A static voice: DSBCAPS_CTRLFREQUENCY | DSBCAPS_CTRLVOLUME, then
    // QueryInterface(IID_IDirectSoundBuffer8) and Release of the original.
    let wfx = wave_format(&mut env, 22_050, 1, 16);
    let frames = 11_025;
    let created = create_buffer(&mut env, ds, 0xA0, frames * 2, wfx).unwrap();
    let buffer = query(&mut env, created, &IID_IDIRECTSOUNDBUFFER8).unwrap();
    assert_eq!(buffer, created);
    assert_eq!(call_method(&mut env, created, RELEASE, &[]), 1);

    let ((ptr, len), (ptr2, len2)) = lock(&mut env, buffer, 0, frames * 2, 0);
    assert_eq!((len, ptr2, len2), (frames * 2, 0, 0));
    sine_into(&env, ptr, frames, 22_050, 441.0, 0.5);
    assert_eq!(call_method(&mut env, buffer, B_UNLOCK, &[ptr, len, 0, 0]), DS_OK);
    assert_eq!(call_method(&mut env, buffer, B_SET_FREQUENCY, &[22_050]), DS_OK);
    assert_eq!(call_method(&mut env, buffer, B_SET_VOLUME, &[(-600i32) as u32]), DS_OK);
    assert_eq!(call_method(&mut env, buffer, B_SET_PAN, &[0]), DSERR_CONTROLUNAVAIL);
    assert_eq!(call_method(&mut env, buffer, B_PLAY, &[0, 0, 0]), DS_OK);
    assert_eq!(status(&mut env, buffer), DSBSTATUS_PLAYING);

    let out = render(&mut renderer, 11_025);
    let steady = &out[1_000..];
    let pitch = crate::audio::tests::crossing_rate(steady, 0, 44_100);
    // One crossing more or less is 4.4 Hz over this window.
    assert!((pitch - 441.0).abs() < 5.0, "pitch {pitch}");
    assert!(crate::audio::tests::tone_fraction(steady, 0, 44_100, 441.0) > 0.98);
    let level = crate::audio::tests::rms(steady, 1);
    let expected = 0.5 * db_gain(-600) as f64 / 2f64.sqrt();
    assert!((level / expected - 1.0).abs() < 0.02, "level {level}, expected {expected}");
    assert_eq!(position(&mut env, buffer).0, 11_025 / 2 * 2, "play cursor in bytes");

    render(&mut renderer, 12_000);
    assert_eq!(status(&mut env, buffer), 0, "a one-shot buffer stops at its end");
    assert_eq!(position(&mut env, buffer), (0, 0));

    // A cached voice is reused: SetCurrentPosition, then Play again.
    assert_eq!(call_method(&mut env, buffer, B_SET_CURRENT_POSITION, &[1_000]), DS_OK);
    assert_eq!(position(&mut env, buffer), (1_000, 1_000));
    assert_eq!(call_method(&mut env, buffer, B_SET_CURRENT_POSITION, &[frames * 2]), DSERR_INVALIDPARAM);

    assert_eq!(call_method(&mut env, buffer, RELEASE, &[]), 0);
    assert_eq!(call_method(&mut env, primary, RELEASE, &[]), 0);
    assert_eq!(call_method(&mut env, ds, RELEASE, &[]), 0);
    assert_eq!(sound::system(&env.process).engine.mixer.voice_count(), 0, "released buffers leave the mix");
}

#[test]
fn hxaudio_stream_notifications() {
    let mut env = TestEnv::new();
    let mut renderer = manual(&env, 22_050);
    let ds = create_device(&mut env);
    let wfx = wave_format(&mut env, 22_050, 1, 16);
    // Two halves of 4096 frames, DSBCAPS_GETCURRENTPOSITION2 |
    // CTRLPOSITIONNOTIFY | CTRLVOLUME | CTRLPAN | CTRLFREQUENCY | LOCSOFTWARE.
    let half = 4_096 * 2;
    let stream = create_buffer(&mut env, ds, 0x101E8, 2 * half, wfx).unwrap();
    let notify = query(&mut env, stream, &IID_IDIRECTSOUNDNOTIFY).unwrap();
    let first = env.call("kernel32", "CreateEventA", &[0, 0, 0, 0]);
    let second = env.call("kernel32", "CreateEventA", &[0, 0, 0, 0]);
    let stopped = env.call("kernel32", "CreateEventA", &[0, 0, 0, 0]);
    let positions = env.alloc(24);
    for (i, (offset, event)) in [(half - 1, first), (2 * half - 1, second), (DSBPN_OFFSETSTOP, stopped)].iter().enumerate() {
        env.mem().write_u32(positions + 8 * i as u32, *offset).unwrap();
        env.mem().write_u32(positions + 8 * i as u32 + 4, *event).unwrap();
    }
    assert_eq!(call_method(&mut env, notify, N_SET_POSITIONS, &[3, positions]), DS_OK);
    assert_eq!(call_method(&mut env, stream, B_SET_PAN, &[(-2000i32) as u32]), DS_OK);
    assert_eq!(call_method(&mut env, stream, B_PLAY, &[0, 0, 1]), DS_OK);
    assert_eq!(status(&mut env, stream), DSBSTATUS_PLAYING | DSBSTATUS_LOOPING);
    assert_eq!(call_method(&mut env, notify, N_SET_POSITIONS, &[0, 0]), DSERR_INVALIDCALL, "only while stopped");

    let wait = |env: &mut TestEnv, event: u32, timeout: u32| env.call("kernel32", "WaitForSingleObject", &[event, timeout]);
    render(&mut renderer, 4_000);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(wait(&mut env, first, 0), 0x102, "not reached yet");
    render(&mut renderer, 200);
    assert_eq!(wait(&mut env, first, 2_000), 0, "first half played");
    assert_eq!(wait(&mut env, second, 0), 0x102);
    render(&mut renderer, 4_096);
    assert_eq!(wait(&mut env, second, 2_000), 0, "second half played");
    render(&mut renderer, 4_096);
    assert_eq!(wait(&mut env, first, 2_000), 0, "and the first again after the wrap");

    assert_eq!(call_method(&mut env, stream, B_STOP, &[]), DS_OK);
    assert_eq!(wait(&mut env, stopped, 0), 0, "DSBPN_OFFSETSTOP on Stop");
    assert_eq!(status(&mut env, stream), 0);
    assert_eq!(call_method(&mut env, notify, RELEASE, &[]), 0);
    assert_eq!(call_method(&mut env, stream, RELEASE, &[]), 0);
}

#[test]
fn bink_loads_dsound_dynamically_and_polls_the_cursor() {
    let mut env = TestEnv::new();
    let name = env.cstr("DSOUND.DLL");
    let module = env.call("kernel32", "LoadLibraryA", &[name]);
    assert!(module >= 0x20);
    let symbol = env.cstr("DirectSoundCreate");
    let create = env.call("kernel32", "GetProcAddress", &[module, symbol]);
    assert_ne!(create, 0);
    let out = env.alloc(4);
    let process = env.process.clone();
    assert_eq!(guest_call::call(&process, &mut env.cpu, create, &[0, out, 0], CallConv::Stdcall), DS_OK);
    let ds = env.u32_at(out);
    assert_eq!(call_method(&mut env, ds, DS_SET_COOPERATIVE_LEVEL, &[0x1234, DSSCL_PRIORITY]), DS_OK);

    // Primary buffer set to the movie's format and played looping.
    let primary = create_buffer(&mut env, ds, DSBCAPS_PRIMARYBUFFER, 0, 0).unwrap();
    let wfx = wave_format(&mut env, 22_050, 2, 16);
    assert_eq!(call_method(&mut env, primary, B_SET_FORMAT, &[wfx]), DS_OK);
    assert_eq!(call_method(&mut env, primary, B_PLAY, &[0, 0, 1]), DS_OK);
    assert_eq!(status(&mut env, primary), DSBSTATUS_PLAYING | DSBSTATUS_LOOPING);
    let (cells, size) = (env.alloc(4), env.alloc(4));
    assert_eq!(call_method(&mut env, primary, B_GET_FORMAT, &[cells, 0, size]), DSERR_INVALIDPARAM);
    assert_eq!(call_method(&mut env, primary, B_LOCK, &[0, 4, cells, cells, 0, 0, 0]), DSERR_PRIORITYLEVELNEEDED);

    // About 600 ms of sound in the secondary buffer, flags 0x180E0.
    let bytes = 22_050 * 4 * 600 / 1000 / 1024 * 1024;
    let buffer = create_buffer(&mut env, ds, 0x180E0, bytes, wfx).unwrap();
    let ((p1, l1), (p2, l2)) = lock(&mut env, buffer, bytes - 100, 200, 0);
    assert_eq!(l1, 100);
    assert_eq!(p2 + bytes - 100, p1, "the second part wraps to the start");
    assert_eq!(l2, 100);
    let ((_, whole), _) = lock(&mut env, buffer, 0, 0, DSBLOCK_ENTIREBUFFER);
    assert_eq!(whole, bytes);
    assert_eq!(call_method(&mut env, buffer, B_UNLOCK, &[p1, l1, p2, l2]), DS_OK);
    assert_eq!(call_method(&mut env, buffer, B_UNLOCK, &[p1, 400, 0, 0]), DSERR_INVALIDPARAM);
    assert_eq!(call_method(&mut env, buffer, B_SET_VOLUME, &[(-10_001i32) as u32]), DSERR_INVALIDPARAM);
    assert_eq!(call_method(&mut env, buffer, B_SET_FREQUENCY, &[50]), DSERR_INVALIDPARAM);
    assert_eq!(call_method(&mut env, buffer, B_RESTORE, &[]), DS_OK);

    // Bink waits for the play cursor to move after Play.
    assert_eq!(call_method(&mut env, buffer, B_PLAY, &[0, 0, 1]), DS_OK);
    let start = Instant::now();
    let first = position(&mut env, buffer).0;
    while position(&mut env, buffer).0 == first {
        assert!(start.elapsed() < Duration::from_secs(1), "the play cursor never moved");
    }
    std::thread::sleep(Duration::from_millis(100));
    let (play, write) = position(&mut env, buffer);
    assert_eq!(play % 4, 0, "cursors are frame aligned");
    let moved = (play + bytes - first) % bytes;
    assert!((8_000..14_000).contains(&moved), "about 100 ms of 88200 B/s: {moved}");
    assert!((write + bytes - play) % bytes < 4_000, "write cursor just ahead of play: {play} {write}");
    let ((at, _), _) = lock(&mut env, buffer, 0, 16, DSBLOCK_FROMWRITECURSOR);
    let base = lock(&mut env, buffer, 0, 16, 0).0.0;
    assert!((at - base) % 4 == 0 && at - base < bytes, "locked at the write cursor");
    assert_eq!(call_method(&mut env, buffer, B_STOP, &[]), DS_OK);
    let frozen = position(&mut env, buffer);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(position(&mut env, buffer), frozen, "a stopped buffer's cursors hold still");
}

#[test]
fn spatial_buffers_duplicates_and_refusals() {
    let mut env = TestEnv::new();
    let mut renderer = manual(&env, 22_050);
    let ds = create_device(&mut env);
    let mono = wave_format(&mut env, 22_050, 1, 16);
    let stereo = wave_format(&mut env, 22_050, 2, 16);
    assert_eq!(create_buffer(&mut env, ds, DSBCAPS_CTRL3D, 4_096, stereo), Err(DSERR_INVALIDPARAM));
    assert_eq!(create_buffer(&mut env, ds, DSBCAPS_CTRL3D | DSBCAPS_CTRLPAN, 4_096, mono), Err(DSERR_INVALIDPARAM));
    assert_eq!(create_buffer(&mut env, ds, DSBCAPS_LOCHARDWARE, 4_096, mono), Err(DSERR_INVALIDCALL));
    assert_eq!(create_buffer(&mut env, ds, 0, 2, mono), Err(DSERR_INVALIDPARAM));
    assert_eq!(create_buffer(&mut env, ds, DSBCAPS_PRIMARYBUFFER, 4_096, 0), Err(DSERR_INVALIDPARAM));
    let bad = wave_format(&mut env, 22_050, 1, 12);
    assert_eq!(create_buffer(&mut env, ds, 0, 4_096, bad), Err(DSERR_BADFORMAT));
    assert_eq!(call_method(&mut env, ds, DS_INITIALIZE, &[0]), DSERR_ALREADYINITIALIZED);

    // Large buffers get pages of their own; 8-bit ones start silent.
    let pcm8 = wave_format(&mut env, 22_050, 1, 8);
    let big = create_buffer(&mut env, ds, 0, 0x3_0000, pcm8).unwrap();
    let ((ptr, len), _) = lock(&mut env, big, 0, 0, DSBLOCK_ENTIREBUFFER);
    assert_eq!(len, 0x3_0000);
    assert_eq!(env.mem().read_bytes(ptr + len - 4, 4).unwrap(), vec![0x80; 4]);
    assert_eq!(call_method(&mut env, big, RELEASE, &[]), 0);
    assert!(!env.mem().is_readable(ptr, 4), "released with the buffer");

    let primary = create_buffer(&mut env, ds, DSBCAPS_PRIMARYBUFFER | DSBCAPS_CTRL3D, 0, 0).unwrap();
    let listener = query(&mut env, primary, &IID_IDIRECTSOUND3DLISTENER).unwrap();
    let frames = 22_050;
    let buffer = create_buffer(&mut env, ds, DSBCAPS_CTRL3D | DSBCAPS_CTRLVOLUME, frames * 2, mono).unwrap();
    assert_eq!(query(&mut env, buffer, &IID_IKSPROPERTYSET), Err(E_NOINTERFACE), "no EAX property sets");
    assert_eq!(query(&mut env, buffer, &IID_IDIRECTSOUNDNOTIFY), Err(E_NOINTERFACE), "no CTRLPOSITIONNOTIFY");
    let source = query(&mut env, buffer, &IID_IDIRECTSOUND3DBUFFER).unwrap();
    let ((ptr, _), _) = lock(&mut env, buffer, 0, 0, DSBLOCK_ENTIREBUFFER);
    sine_into(&env, ptr, frames, 22_050, 525.0, 0.5);

    let f = |v: f32| v.to_bits();
    assert_eq!(call_method(&mut env, source, B3D_SET_POSITION, &[f(2.0), f(0.0), f(0.0), 0]), DS_OK);
    assert_eq!(call_method(&mut env, buffer, B_PLAY, &[0, 0, 1]), DS_OK);
    let level = |out: &[[f32; 2]], ch| crate::audio::tests::rms(&out[500..], ch);
    let full = 0.5 / 2f64.sqrt();
    let out = render(&mut renderer, 4_000);
    assert!(level(&out, 0) < 1e-3 && (level(&out, 1) / full - 0.5).abs() < 0.02, "right, half gain at twice the min distance");

    assert_eq!(call_method(&mut env, source, B3D_SET_POSITION, &[f(-1.0), f(0.0), f(0.0), DS3D_DEFERRED]), DS_OK);
    assert_eq!(call_method(&mut env, listener, L_SET_POSITION, &[f(0.0), f(0.0), f(0.0), DS3D_DEFERRED]), DS_OK);
    let out = render(&mut renderer, 2_000);
    assert!(level(&out, 0) < 1e-3, "deferred settings wait for the commit");
    let all = env.alloc(DS3DBUFFER_SIZE);
    env.mem().write_u32(all, DS3DBUFFER_SIZE).unwrap();
    assert_eq!(call_method(&mut env, source, B3D_GET_ALL, &[all]), DS_OK);
    assert_eq!(f32::from_bits(env.u32_at(all + 4)), -1.0, "getters see the pending values");
    assert_eq!(call_method(&mut env, listener, L_COMMIT, &[]), DS_OK);
    let out = render(&mut renderer, 4_000);
    assert!((level(&out, 0) / full - 1.0).abs() < 0.02 && level(&out, 1) < 1e-3, "left at the min distance");
    env.mem().write_u32(all, 12).unwrap();
    assert_eq!(call_method(&mut env, source, B3D_SET_ALL, &[all, 0]), DSERR_INVALIDPARAM);

    // A duplicate shares the samples but has its own cursor and settings.
    let out = env.alloc(4);
    assert_eq!(call_method(&mut env, ds, DS_DUPLICATE, &[buffer, out]), DS_OK);
    let copy = env.u32_at(out);
    assert_eq!(status(&mut env, copy), 0);
    let volume = env.alloc(4);
    assert_eq!(call_method(&mut env, copy, B_SET_VOLUME, &[(-1000i32) as u32]), DS_OK);
    assert_eq!(call_method(&mut env, buffer, B_GET_VOLUME, &[volume]), DS_OK);
    assert_eq!(env.u32_at(volume), 0);
    assert_eq!(call_method(&mut env, copy, B_GET_FREQUENCY, &[volume]), DSERR_CONTROLUNAVAIL);
    let caps = env.alloc(20);
    env.mem().write_u32(caps, 20).unwrap();
    assert_eq!(call_method(&mut env, copy, B_GET_CAPS, &[caps]), DS_OK);
    assert_eq!(env.u32_at(caps + 8), frames * 2);
    assert_eq!(env.u32_at(caps + 4), DSBCAPS_CTRL3D | DSBCAPS_CTRLVOLUME | DSBCAPS_LOCSOFTWARE);
    assert_eq!(call_method(&mut env, ds, DS_DUPLICATE, &[primary, out]), DSERR_INVALIDCALL);

    // Releasing the original leaves the duplicate's samples in place.
    assert_eq!(call_method(&mut env, source, RELEASE, &[]), 0);
    assert_eq!(call_method(&mut env, buffer, ADD_REF, &[]), 2);
    assert_eq!(call_method(&mut env, buffer, RELEASE, &[]), 1);
    assert_eq!(call_method(&mut env, buffer, RELEASE, &[]), 0);
    assert_eq!(call_method(&mut env, copy, B_PLAY, &[0, 0, 0]), DS_OK);
    let out = render(&mut renderer, 2_000);
    assert!(crate::audio::tests::rms(&out[500..], 0) > 0.05);
    assert_eq!(call_method(&mut env, copy, RELEASE, &[]), 0);
}
