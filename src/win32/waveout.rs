//! WINMM waveform output (`waveOut*`).
//!
//! An open device is a queue voice of the process's mixer. `waveOutWrite`
//! queues the header's data where it lies in guest memory; the mixer plays
//! the blocks in order and reports finished ones, and the audio service
//! thread (see `sound`) sets `WHDR_DONE`, clears `WHDR_INQUEUE` and sends
//! `WOM_DONE` the way the device was opened for: a guest callback function
//! run on the service thread's guest context, an event, or a message
//! posted to a window or thread. `WOM_OPEN` and `WOM_CLOSE`, and the
//! `WOM_DONE`s of `waveOutReset`, are delivered on the calling thread
//! before the call returns.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::Process;
use super::abi::{Ctx, stdcall};
use super::guest_call::{self, CallConv};
use super::sound::{self, ServiceClient, SoundSystem};
use super::table::HostTable;
use super::text;
use crate::audio::{PcmFormat, Voice};
use crate::cpu::Cpu;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let w = "winmm";
    t.add(w, "waveOutGetNumDevs", stdcall!(wave_out_get_num_devs));
    t.add(w, "waveOutGetDevCapsA", stdcall!(wave_out_get_dev_caps_a));
    t.add(w, "waveOutGetDevCapsW", stdcall!(wave_out_get_dev_caps_w));
    t.add(w, "waveOutOpen", stdcall!(wave_out_open));
    t.add(w, "waveOutClose", stdcall!(wave_out_close));
    t.add(w, "waveOutPrepareHeader", stdcall!(wave_out_prepare_header));
    t.add(w, "waveOutUnprepareHeader", stdcall!(wave_out_unprepare_header));
    t.add(w, "waveOutWrite", stdcall!(wave_out_write));
    t.add(w, "waveOutPause", stdcall!(wave_out_pause));
    t.add(w, "waveOutRestart", stdcall!(wave_out_restart));
    t.add(w, "waveOutReset", stdcall!(wave_out_reset));
    t.add(w, "waveOutBreakLoop", stdcall!(wave_out_break_loop));
    t.add(w, "waveOutGetPosition", stdcall!(wave_out_get_position));
    t.add(w, "waveOutGetVolume", stdcall!(wave_out_get_volume));
    t.add(w, "waveOutSetVolume", stdcall!(wave_out_set_volume));
    t.add(w, "waveOutGetPitch", stdcall!(wave_out_get_pitch));
    t.add(w, "waveOutSetPitch", stdcall!(wave_out_set_pitch));
    t.add(w, "waveOutGetPlaybackRate", stdcall!(wave_out_get_pitch));
    t.add(w, "waveOutSetPlaybackRate", stdcall!(wave_out_set_pitch));
    t.add(w, "waveOutGetID", stdcall!(wave_out_get_id));
    t.add(w, "waveOutMessage", stdcall!(wave_out_message));
    t.add(w, "waveOutGetErrorTextA", stdcall!(wave_out_get_error_text_a));
}

pub const MMSYSERR_NOERROR: u32 = 0;
pub const MMSYSERR_ERROR: u32 = 1;
pub const MMSYSERR_BADDEVICEID: u32 = 2;
pub const MMSYSERR_INVALHANDLE: u32 = 5;
pub const MMSYSERR_NOMEM: u32 = 7;
pub const MMSYSERR_NOTSUPPORTED: u32 = 8;
pub const MMSYSERR_INVALFLAG: u32 = 10;
pub const MMSYSERR_INVALPARAM: u32 = 11;
pub const WAVERR_BADFORMAT: u32 = 32;
pub const WAVERR_STILLPLAYING: u32 = 33;
pub const WAVERR_UNPREPARED: u32 = 34;

pub const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
pub const WAVE_FORMAT_QUERY: u32 = 0x1;

pub const CALLBACK_TYPEMASK: u32 = 0x7_0000;
pub const CALLBACK_NULL: u32 = 0;
pub const CALLBACK_WINDOW: u32 = 0x1_0000;
pub const CALLBACK_THREAD: u32 = 0x2_0000;
pub const CALLBACK_FUNCTION: u32 = 0x3_0000;
pub const CALLBACK_EVENT: u32 = 0x5_0000;

pub const WOM_OPEN: u32 = 0x3BB;
pub const WOM_CLOSE: u32 = 0x3BC;
pub const WOM_DONE: u32 = 0x3BD;

pub const WHDR_DONE: u32 = 0x1;
pub const WHDR_PREPARED: u32 = 0x2;
pub const WHDR_BEGINLOOP: u32 = 0x4;
pub const WHDR_ENDLOOP: u32 = 0x8;
pub const WHDR_INQUEUE: u32 = 0x10;

/// `sizeof(WAVEHDR)`.
pub const WAVEHDR_SIZE: u32 = 32;
const HDR_DATA: u32 = 0;
const HDR_LENGTH: u32 = 4;
const HDR_FLAGS: u32 = 16;
const HDR_LOOPS: u32 = 20;

pub const TIME_MS: u32 = 0x1;
pub const TIME_SAMPLES: u32 = 0x2;
pub const TIME_BYTES: u32 = 0x4;

const DEVICE_NAME: &str = "Host Audio Output";
/// Every `WAVE_FORMAT_*` capability bit of the 11/22/44/48/96 kHz rates.
const SUPPORTED_FORMATS: u32 = 0x000F_FFFF;
/// `WAVECAPS_PITCH` is not offered; volume, L/R volume, sample accuracy.
const SUPPORT: u32 = 0x4 | 0x8 | 0x20;

#[derive(Clone, Copy, Debug)]
enum Callback {
    Null,
    Window(u32),
    Thread(u32),
    Function { proc_addr: u32, instance: u32 },
    Event(u32),
}

struct WaveOut {
    handle: u32,
    format: PcmFormat,
    callback: Callback,
    voice: Voice,
    /// Serializes taking finished blocks and updating their headers, so
    /// that after `waveOutReset` or `waveOutClose` no header is left half
    /// done by the service thread.
    delivery: Mutex<()>,
    state: Mutex<DeviceState>,
    system: Arc<SoundSystem>,
}

struct DeviceState {
    paused: bool,
    volume: u32,
}

fn devices() -> &'static Mutex<HashMap<u32, Arc<WaveOut>>> {
    static DEVICES: OnceLock<Mutex<HashMap<u32, Arc<WaveOut>>>> = OnceLock::new();
    DEVICES.get_or_init(Default::default)
}

fn device(handle: u32) -> Option<Arc<WaveOut>> {
    devices().lock().unwrap().get(&handle).cloned()
}

/// Volume of device 0 when set by device id rather than by handle.
static DEVICE_VOLUME: AtomicU32 = AtomicU32::new(0xFFFF_FFFF);

fn gains(volume: u32) -> [f32; 2] {
    [(volume & 0xFFFF) as f32 / 65535.0, (volume >> 16) as f32 / 65535.0]
}

impl WaveOut {
    /// Sends `msg` the way the device was opened for.
    fn notify(&self, cpu: &mut Cpu, process: &Process, msg: u32, param1: u32) {
        match self.callback {
            Callback::Null => {}
            Callback::Window(hwnd) => {
                guest_call::call_import(cpu, "user32", "PostMessageA", &[hwnd, msg, self.handle, param1]);
            }
            Callback::Thread(thread) => {
                guest_call::call_import(cpu, "user32", "PostThreadMessageA", &[thread, msg, self.handle, param1]);
            }
            Callback::Function { proc_addr, instance } => {
                guest_call::call(process, cpu, proc_addr, &[self.handle, msg, instance, param1, 0], CallConv::Stdcall);
            }
            Callback::Event(event) => {
                guest_call::call_import(cpu, "kernel32", "SetEvent", &[event]);
            }
        }
    }

    /// Marks headers done, outside any callback.
    fn mark_done(&self, process: &Process, headers: &[u64]) {
        for &header in headers {
            let header = header as u32;
            if let Ok(flags) = process.mem.read_u32(header + HDR_FLAGS) {
                let _ = process.mem.write_u32(header + HDR_FLAGS, (flags & !WHDR_INQUEUE) | WHDR_DONE);
            }
        }
    }

    fn take_finished(&self, process: &Process) -> Vec<u64> {
        let _delivery = self.delivery.lock().unwrap();
        let mut done = Vec::new();
        self.voice.take_done(&mut done);
        self.mark_done(process, &done);
        done
    }

    fn report(&self, cpu: &mut Cpu, process: &Process, headers: &[u64]) {
        for &header in headers {
            self.notify(cpu, process, WOM_DONE, header as u32);
        }
    }
}

impl ServiceClient for WaveOut {
    fn service(&self, cpu: &mut Cpu, process: &Process) {
        let done = self.take_finished(process);
        self.report(cpu, process, &done);
    }
}

fn wave_out_get_num_devs(_ctx: &mut Ctx) -> u32 {
    1
}

/// Whether `id` names the one output device (by id or by open handle).
fn is_device(id: u32) -> bool {
    id == 0 || id == WAVE_MAPPER || id == 0xFFFF || device(id).is_some()
}

fn write_caps(ctx: &mut Ctx, id: u32, caps: u32, size: u32, wide: bool) -> Result<u32, Fault> {
    if !is_device(id) {
        return Ok(MMSYSERR_BADDEVICEID);
    }
    if caps == 0 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    let name_bytes = if wide { 64 } else { 32 };
    let mut out = Vec::with_capacity(20 + name_bytes);
    out.extend_from_slice(&0xFFu16.to_le_bytes());
    out.extend_from_slice(&0xFFu16.to_le_bytes());
    out.extend_from_slice(&0x0100u32.to_le_bytes());
    let mut name = vec![0u8; name_bytes];
    if wide {
        for (i, unit) in text::string_to_wide(DEVICE_NAME).iter().take(31).enumerate() {
            name[2 * i..2 * i + 2].copy_from_slice(&unit.to_le_bytes());
        }
    } else {
        for (i, byte) in DEVICE_NAME.bytes().take(31).enumerate() {
            name[i] = byte;
        }
    }
    out.extend_from_slice(&name);
    out.extend_from_slice(&SUPPORTED_FORMATS.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&SUPPORT.to_le_bytes());
    let n = (size as usize).min(out.len());
    ctx.mem().write_bytes(caps, &out[..n])?;
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_get_dev_caps_a(ctx: &mut Ctx, id: u32, caps: u32, size: u32) -> Result<u32, Fault> {
    write_caps(ctx, id, caps, size, false)
}

fn wave_out_get_dev_caps_w(ctx: &mut Ctx, id: u32, caps: u32, size: u32) -> Result<u32, Fault> {
    write_caps(ctx, id, caps, size, true)
}

fn wave_out_open(ctx: &mut Ctx, out: u32, id: u32, wfx: u32, callback: u32, instance: u32, flags: u32) -> Result<u32, Fault> {
    if !(id == 0 || id == WAVE_MAPPER || id == 0xFFFF) {
        return Ok(MMSYSERR_BADDEVICEID);
    }
    if wfx == 0 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    let Some(format) = sound::read_wave_format(ctx.mem(), wfx)? else { return Ok(WAVERR_BADFORMAT) };
    let callback = match flags & CALLBACK_TYPEMASK {
        CALLBACK_NULL => Callback::Null,
        CALLBACK_WINDOW => Callback::Window(callback),
        CALLBACK_THREAD => Callback::Thread(callback),
        CALLBACK_FUNCTION => Callback::Function { proc_addr: callback, instance },
        CALLBACK_EVENT => Callback::Event(callback),
        _ => return Ok(MMSYSERR_INVALFLAG),
    };
    if flags & WAVE_FORMAT_QUERY != 0 {
        return Ok(MMSYSERR_NOERROR);
    }
    if out == 0 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    let system = sound::system(ctx.process);
    let Some(voice) = system.engine.mixer.new_queue(format) else { return Ok(MMSYSERR_NOMEM) };
    let volume = DEVICE_VOLUME.load(Ordering::Relaxed);
    voice.set_gain(gains(volume));
    static NEXT: AtomicU32 = AtomicU32::new(0x7E00_0000);
    let handle = NEXT.fetch_add(4, Ordering::Relaxed);
    let device = Arc::new(WaveOut {
        handle,
        format,
        callback,
        voice,
        delivery: Mutex::new(()),
        state: Mutex::new(DeviceState { paused: false, volume }),
        system: system.clone(),
    });
    devices().lock().unwrap().insert(handle, device.clone());
    let client: Arc<dyn ServiceClient> = device.clone();
    let client: Weak<dyn ServiceClient> = Arc::downgrade(&client);
    system.register(client);
    ctx.mem().write_u32(out, handle)?;
    device.notify(ctx.cpu, ctx.process, WOM_OPEN, 0);
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_close(ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(device) = device(handle) else { return MMSYSERR_INVALHANDLE };
    let (done, busy) = {
        let _delivery = device.delivery.lock().unwrap();
        let mut done = Vec::new();
        device.voice.take_done(&mut done);
        device.mark_done(ctx.process, &done);
        let busy = device.voice.queued_blocks() > 0;
        if !busy {
            devices().lock().unwrap().remove(&handle);
        }
        (done, busy)
    };
    device.report(ctx.cpu, ctx.process, &done);
    if busy {
        return WAVERR_STILLPLAYING;
    }
    device.voice.stop();
    device.notify(ctx.cpu, ctx.process, WOM_CLOSE, 0);
    MMSYSERR_NOERROR
}

fn check_header(ctx: &Ctx, header: u32, size: u32) -> Result<Option<u32>, Fault> {
    if header == 0 || size < WAVEHDR_SIZE {
        return Ok(None);
    }
    Ok(Some(ctx.mem().read_u32(header + HDR_FLAGS)?))
}

fn wave_out_prepare_header(ctx: &mut Ctx, handle: u32, header: u32, size: u32) -> Result<u32, Fault> {
    if device(handle).is_none() {
        return Ok(MMSYSERR_INVALHANDLE);
    }
    let Some(flags) = check_header(ctx, header, size)? else { return Ok(MMSYSERR_INVALPARAM) };
    if flags & WHDR_INQUEUE != 0 {
        return Ok(WAVERR_STILLPLAYING);
    }
    ctx.mem().write_u32(header + HDR_FLAGS, flags | WHDR_PREPARED)?;
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_unprepare_header(ctx: &mut Ctx, handle: u32, header: u32, size: u32) -> Result<u32, Fault> {
    if device(handle).is_none() {
        return Ok(MMSYSERR_INVALHANDLE);
    }
    let Some(flags) = check_header(ctx, header, size)? else { return Ok(MMSYSERR_INVALPARAM) };
    if flags & WHDR_INQUEUE != 0 {
        return Ok(WAVERR_STILLPLAYING);
    }
    ctx.mem().write_u32(header + HDR_FLAGS, flags & !WHDR_PREPARED)?;
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_write(ctx: &mut Ctx, handle: u32, header: u32, size: u32) -> Result<u32, Fault> {
    let Some(device) = device(handle) else { return Ok(MMSYSERR_INVALHANDLE) };
    let Some(flags) = check_header(ctx, header, size)? else { return Ok(MMSYSERR_INVALPARAM) };
    if flags & WHDR_PREPARED == 0 {
        return Ok(WAVERR_UNPREPARED);
    }
    if flags & WHDR_INQUEUE != 0 {
        return Ok(WAVERR_STILLPLAYING);
    }
    let data = ctx.mem().read_u32(header + HDR_DATA)?;
    let length = ctx.mem().read_u32(header + HDR_LENGTH)?;
    let block = device.format.block_align();
    let length = length - length % block;
    if length > 0 {
        ctx.mem().check(data, length, false)?;
    }
    let repeats = if flags & (WHDR_BEGINLOOP | WHDR_ENDLOOP) == WHDR_BEGINLOOP | WHDR_ENDLOOP {
        ctx.mem().read_u32(header + HDR_LOOPS)?.max(1)
    } else {
        1
    };
    ctx.mem().write_u32(header + HDR_FLAGS, (flags & !WHDR_DONE) | WHDR_INQUEUE)?;
    // The application keeps the data in place until the header is done.
    unsafe { device.voice.queue_block(ctx.mem().host_ptr(data), length, u64::from(header), repeats) };
    if !device.state.lock().unwrap().paused {
        device.voice.play(false);
    }
    device.system.wake();
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_pause(_ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(device) = device(handle) else { return MMSYSERR_INVALHANDLE };
    device.state.lock().unwrap().paused = true;
    device.voice.stop();
    MMSYSERR_NOERROR
}

fn wave_out_restart(_ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(device) = device(handle) else { return MMSYSERR_INVALHANDLE };
    device.state.lock().unwrap().paused = false;
    device.voice.play(false);
    MMSYSERR_NOERROR
}

fn wave_out_reset(ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(device) = device(handle) else { return MMSYSERR_INVALHANDLE };
    let done = {
        let _delivery = device.delivery.lock().unwrap();
        let done = device.voice.reset_queue();
        device.mark_done(ctx.process, &done);
        done
    };
    device.report(ctx.cpu, ctx.process, &done);
    MMSYSERR_NOERROR
}

fn wave_out_break_loop(_ctx: &mut Ctx, handle: u32) -> u32 {
    let Some(device) = device(handle) else { return MMSYSERR_INVALHANDLE };
    device.voice.break_loop();
    MMSYSERR_NOERROR
}

fn wave_out_get_position(ctx: &mut Ctx, handle: u32, time: u32, size: u32) -> Result<u32, Fault> {
    let Some(device) = device(handle) else { return Ok(MMSYSERR_INVALHANDLE) };
    if time == 0 || size < 12 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    let frames = device.voice.queue_position();
    let (kind, value) = match ctx.mem().read_u32(time)? {
        TIME_SAMPLES => (TIME_SAMPLES, frames),
        TIME_MS => (TIME_MS, frames * 1000 / u64::from(device.format.rate)),
        // Other formats fall back to bytes, as the drivers do.
        _ => (TIME_BYTES, frames * u64::from(device.format.block_align())),
    };
    ctx.mem().write_u32(time, kind)?;
    ctx.mem().write_u32(time + 4, value as u32)?;
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_get_volume(ctx: &mut Ctx, handle: u32, out: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    let volume = match device(handle) {
        Some(device) => device.state.lock().unwrap().volume,
        None if is_device(handle) => DEVICE_VOLUME.load(Ordering::Relaxed),
        None => return Ok(MMSYSERR_INVALHANDLE),
    };
    ctx.mem().write_u32(out, volume)?;
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_set_volume(_ctx: &mut Ctx, handle: u32, volume: u32) -> u32 {
    match device(handle) {
        Some(device) => {
            device.state.lock().unwrap().volume = volume;
            device.voice.set_gain(gains(volume));
        }
        None if is_device(handle) => DEVICE_VOLUME.store(volume, Ordering::Relaxed),
        None => return MMSYSERR_INVALHANDLE,
    }
    MMSYSERR_NOERROR
}

fn wave_out_get_pitch(_ctx: &mut Ctx, handle: u32, _out: u32) -> u32 {
    if device(handle).is_none() { MMSYSERR_INVALHANDLE } else { MMSYSERR_NOTSUPPORTED }
}

fn wave_out_set_pitch(_ctx: &mut Ctx, handle: u32, _value: u32) -> u32 {
    if device(handle).is_none() { MMSYSERR_INVALHANDLE } else { MMSYSERR_NOTSUPPORTED }
}

fn wave_out_get_id(ctx: &mut Ctx, handle: u32, out: u32) -> Result<u32, Fault> {
    if device(handle).is_none() {
        return Ok(MMSYSERR_INVALHANDLE);
    }
    if out == 0 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    ctx.mem().write_u32(out, 0)?;
    Ok(MMSYSERR_NOERROR)
}

fn wave_out_message(_ctx: &mut Ctx, _handle: u32, _msg: u32, _p1: u32, _p2: u32) -> u32 {
    MMSYSERR_NOTSUPPORTED
}

fn wave_out_get_error_text_a(ctx: &mut Ctx, error: u32, out: u32, size: u32) -> Result<u32, Fault> {
    let message = match error {
        MMSYSERR_NOERROR => "The command was successful.",
        MMSYSERR_ERROR => "An unspecified error occurred.",
        MMSYSERR_BADDEVICEID => "The device identifier is out of range.",
        MMSYSERR_INVALHANDLE => "The handle is not valid.",
        MMSYSERR_NOMEM => "Not enough memory.",
        MMSYSERR_NOTSUPPORTED => "The function is not supported.",
        MMSYSERR_INVALFLAG => "An invalid flag was passed.",
        MMSYSERR_INVALPARAM => "An invalid parameter was passed.",
        WAVERR_BADFORMAT => "The wave format is not supported.",
        WAVERR_STILLPLAYING => "Buffers are still queued.",
        WAVERR_UNPREPARED => "The header is not prepared.",
        _ => return Ok(MMSYSERR_BADDEVICEID),
    };
    if out == 0 || size == 0 {
        return Ok(MMSYSERR_INVALPARAM);
    }
    let bytes = &message.as_bytes()[..message.len().min(size as usize - 1)];
    ctx.mem().write_cstr(out, bytes)?;
    Ok(MMSYSERR_NOERROR)
}

#[cfg(test)]
mod tests;
