//! `audio-test`: plays a short, quiet tone sweep and a stereo pan test
//! through the Win32 audio layer, first with `waveOut` and then with
//! DirectSound, with Rust code standing in for the game. Prints what the
//! play cursors, completions and notifications did against the wall clock,
//! then exits. `XIII_AUDIO=null` runs it without the output device.

use std::f64::consts::PI;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use crate::cpu::Cpu;
use crate::mem::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};
use crate::win32::guest_call::{CallConv, ClosureGuest, call, call_import};
use crate::win32::{Process, ProcessConfig, sound};

const WAVE_PROC: u32 = 0x7400_0000;
/// Peak level of the test signals (about -22 dBFS).
const AMPLITUDE: f64 = 0.08;

pub fn run() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("xiii-recomp-audio-test-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("System"))?;
    let result = run_in(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Bump allocator over guest memory.
struct Scratch {
    next: u32,
    end: u32,
}

impl Scratch {
    fn alloc(&mut self, size: u32) -> Result<u32> {
        let at = self.next;
        self.next += size.next_multiple_of(8);
        if self.next > self.end {
            bail!("scratch memory exhausted");
        }
        Ok(at)
    }
}

/// 16-bit stereo PCM: a logarithmic sweep from `from` to `to` Hz in the
/// centre, then a fixed tone panned from left to right.
fn test_signal(rate: u32, sweep_seconds: f64, from: f64, to: f64, pan_seconds: f64, pan_freq: f64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut phase = 0.0f64;
    let sweep = (sweep_seconds * f64::from(rate)) as usize;
    for i in 0..sweep {
        let t = i as f64 / sweep as f64;
        let freq = from * (to / from).powf(t);
        phase += 2.0 * PI * freq / f64::from(rate);
        let fade = (t * 40.0).min(1.0) * ((1.0 - t) * 40.0).min(1.0);
        let v = (AMPLITUDE * fade * phase.sin() * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
        out.extend_from_slice(&v.to_le_bytes());
    }
    let pan = (pan_seconds * f64::from(rate)) as usize;
    for i in 0..pan {
        let t = i as f64 / pan as f64;
        let fade = (t * 40.0).min(1.0) * ((1.0 - t) * 40.0).min(1.0);
        let s = AMPLITUDE * fade * (2.0 * PI * pan_freq * i as f64 / f64::from(rate)).sin() * 32767.0;
        let angle = t * PI / 2.0;
        out.extend_from_slice(&((s * angle.cos()) as i16).to_le_bytes());
        out.extend_from_slice(&((s * angle.sin()) as i16).to_le_bytes());
    }
    out
}

fn write_wave_format(process: &Process, at: u32, rate: u32, channels: u16) -> Result<()> {
    let block = 2 * channels;
    let mem = &process.mem;
    mem.write_u16(at, 1)?;
    mem.write_u16(at + 2, channels)?;
    mem.write_u32(at + 4, rate)?;
    mem.write_u32(at + 8, rate * u32::from(block))?;
    mem.write_u16(at + 12, block)?;
    mem.write_u16(at + 14, 16)?;
    mem.write_u16(at + 16, 0)?;
    Ok(())
}

/// Calls method `index` of the COM object at `this`.
fn method(process: &Process, cpu: &mut Cpu, this: u32, index: u32, args: &[u32]) -> Result<u32> {
    let vtable = process.mem.read_u32(this)?;
    let slot = process.mem.read_u32(vtable + 4 * index)?;
    let mut all = vec![this];
    all.extend_from_slice(args);
    Ok(call(process, cpu, slot, &all, CallConv::Stdcall))
}

fn check(what: &str, code: u32) -> Result<()> {
    if code != 0 { Err(anyhow!("{what} failed with {code:#x}")) } else { Ok(()) }
}

fn run_in(dir: &std::path::Path) -> Result<()> {
    let process = Process::new(ProcessConfig::new(dir))?;
    let mut cpu = process.main_thread()?;
    let base = process
        .mem
        .alloc(0, 0x40_0000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        .map_err(|e| anyhow!("scratch allocation failed ({e})"))?;
    let mut scratch = Scratch { next: base, end: base + 0x40_0000 };
    let system = sound::system(&process);
    println!("audio-test: output: {}", system.engine.description());

    wave_out(&process, &mut cpu, &mut scratch)?;
    direct_sound(&process, &mut cpu, &mut scratch)?;
    println!("audio-test: done");
    Ok(())
}

fn wave_out(process: &Arc<Process>, cpu: &mut Cpu, scratch: &mut Scratch) -> Result<()> {
    const RATE: u32 = 22_050;
    const BLOCK_BYTES: u32 = RATE / 4 * 4;
    let done = Arc::new(AtomicU32::new(0));
    let guest = ClosureGuest::new();
    {
        let done = done.clone();
        guest.bind(WAVE_PROC, 5, CallConv::Stdcall, move |_, args| {
            if args[1] == 0x3BD {
                done.fetch_add(1, Ordering::SeqCst);
            }
            0
        });
    }
    process.set_guest_invoker(guest);

    let signal = test_signal(RATE, 1.5, 200.0, 2_000.0, 1.0, 440.0);
    let data = scratch.alloc(signal.len() as u32)?;
    process.mem.write_bytes(data, &signal)?;
    let wfx = scratch.alloc(18)?;
    write_wave_format(process, wfx, RATE, 2)?;
    let handle_out = scratch.alloc(4)?;
    check("waveOutOpen", call_import(cpu, "winmm", "waveOutOpen", &[handle_out, 0xFFFF_FFFF, wfx, WAVE_PROC, 0, 0x3_0000]))?;
    let hwo = process.mem.read_u32(handle_out)?;

    let blocks = (signal.len() as u32).div_ceil(BLOCK_BYTES);
    let mut headers = Vec::new();
    for i in 0..blocks {
        let header = scratch.alloc(32)?;
        let offset = i * BLOCK_BYTES;
        let length = BLOCK_BYTES.min(signal.len() as u32 - offset);
        process.mem.write_bytes(header, &[0; 32])?;
        process.mem.write_u32(header, data + offset)?;
        process.mem.write_u32(header + 4, length)?;
        check("waveOutPrepareHeader", call_import(cpu, "winmm", "waveOutPrepareHeader", &[hwo, header, 32]))?;
        headers.push(header);
    }
    let start = Instant::now();
    for &header in &headers {
        check("waveOutWrite", call_import(cpu, "winmm", "waveOutWrite", &[hwo, header, 32]))?;
    }
    let mmtime = scratch.alloc(12)?;
    let mut samples_at_1s = None;
    while done.load(Ordering::SeqCst) < blocks {
        if start.elapsed() > Duration::from_secs(5) {
            bail!("waveOut: only {} of {blocks} blocks finished", done.load(Ordering::SeqCst));
        }
        if samples_at_1s.is_none() && start.elapsed() >= Duration::from_secs(1) {
            process.mem.write_u32(mmtime, 2)?;
            call_import(cpu, "winmm", "waveOutGetPosition", &[hwo, mmtime, 12]);
            samples_at_1s = Some((process.mem.read_u32(mmtime + 4)?, start.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed = start.elapsed();
    let all_done = headers.iter().all(|&h| process.mem.read_u32(h + 16).is_ok_and(|f| f & 1 != 0));
    process.mem.write_u32(mmtime, 2)?;
    call_import(cpu, "winmm", "waveOutGetPosition", &[hwo, mmtime, 12]);
    let final_samples = process.mem.read_u32(mmtime + 4)?;
    for &header in &headers {
        check("waveOutUnprepareHeader", call_import(cpu, "winmm", "waveOutUnprepareHeader", &[hwo, header, 32]))?;
    }
    check("waveOutClose", call_import(cpu, "winmm", "waveOutClose", &[hwo]))?;
    let expected = signal.len() as f64 / 4.0 / f64::from(RATE);
    println!(
        "audio-test: waveOut: {blocks} blocks ({expected:.2} s of sweep and pan) finished after {:.3} s, WHDR_DONE on all: {all_done}",
        elapsed.as_secs_f64()
    );
    if let Some((samples, at)) = samples_at_1s {
        println!(
            "audio-test: waveOut: position {samples} samples at {:.3} s ({:.1}% of real time); final position {final_samples}",
            at.as_secs_f64(),
            100.0 * f64::from(samples) / (at.as_secs_f64() * f64::from(RATE))
        );
    }
    Ok(())
}

fn direct_sound(process: &Arc<Process>, cpu: &mut Cpu, scratch: &mut Scratch) -> Result<()> {
    const RATE: u32 = 44_100;
    let out = scratch.alloc(4)?;
    check("DirectSoundCreate8", call_import(cpu, "dsound", "DirectSoundCreate8", &[0, out, 0]))?;
    let ds = process.mem.read_u32(out)?;
    check("SetCooperativeLevel", method(process, cpu, ds, 6, &[0, 2])?)?;

    let desc = scratch.alloc(36)?;
    process.mem.write_bytes(desc, &[0; 36])?;
    process.mem.write_u32(desc, 36)?;
    process.mem.write_u32(desc + 4, 0x1)?;
    check("CreateSoundBuffer (primary)", method(process, cpu, ds, 3, &[desc, out, 0])?)?;
    let primary = process.mem.read_u32(out)?;
    let wfx = scratch.alloc(18)?;
    write_wave_format(process, wfx, RATE, 2)?;
    check("SetFormat", method(process, cpu, primary, 14, &[wfx])?)?;

    // Half a second of a 330 Hz tone (165 whole periods), looped seamlessly.
    write_wave_format(process, wfx, RATE, 1)?;
    let frames = RATE / 2;
    let bytes = frames * 2;
    process.mem.write_u32(desc + 4, 0x1_01E0)?;
    process.mem.write_u32(desc + 8, bytes)?;
    process.mem.write_u32(desc + 16, wfx)?;
    check("CreateSoundBuffer", method(process, cpu, ds, 3, &[desc, out, 0])?)?;
    let buffer = process.mem.read_u32(out)?;
    let lock = scratch.alloc(16)?;
    check("Lock", method(process, cpu, buffer, 11, &[0, 0, lock, lock + 4, lock + 8, lock + 12, 2])?)?;
    let ptr = process.mem.read_u32(lock)?;
    let tone: Vec<u8> = (0..frames)
        .flat_map(|i| ((AMPLITUDE * (2.0 * PI * 330.0 * f64::from(i) / f64::from(RATE)).sin() * 32767.0) as i16).to_le_bytes())
        .collect();
    process.mem.write_bytes(ptr, &tone)?;
    check("Unlock", method(process, cpu, buffer, 19, &[ptr, bytes, 0, 0])?)?;

    // Notifications at every quarter of the buffer.
    let notify_iid = scratch.alloc(16)?;
    process.mem.write_bytes(notify_iid, &crate::win32::dsound::IID_IDIRECTSOUNDNOTIFY)?;
    check("QueryInterface(IDirectSoundNotify)", method(process, cpu, buffer, 0, &[notify_iid, out])?)?;
    let notify = process.mem.read_u32(out)?;
    let event = call_import(cpu, "kernel32", "CreateEventA", &[0, 0, 0, 0]);
    let positions = scratch.alloc(32)?;
    for i in 0..4 {
        process.mem.write_u32(positions + 8 * i, i * bytes / 4)?;
        process.mem.write_u32(positions + 8 * i + 4, event)?;
    }
    check("SetNotificationPositions", method(process, cpu, notify, 3, &[4, positions])?)?;

    // 1.5 s: pan from left to right while the pitch rises an octave.
    check("Play", method(process, cpu, buffer, 12, &[0, 0, 1])?)?;
    let start = Instant::now();
    let cursor = scratch.alloc(8)?;
    let mut travelled = 0u64;
    let mut last = 0u32;
    let mut notifications = 0;
    let mut freq = RATE;
    while start.elapsed() < Duration::from_millis(1_500) {
        let t = start.elapsed().as_secs_f64() / 1.5;
        let pan = (-10_000.0 + 20_000.0 * t) as i32;
        check("SetPan", method(process, cpu, buffer, 16, &[pan as u32])?)?;
        freq = (f64::from(RATE) * 2f64.powf(t)) as u32;
        check("SetFrequency", method(process, cpu, buffer, 17, &[freq])?)?;
        check("GetCurrentPosition", method(process, cpu, buffer, 4, &[cursor, cursor + 4])?)?;
        let play = process.mem.read_u32(cursor)?;
        travelled += u64::from((play + bytes - last) % bytes);
        last = play;
        if call_import(cpu, "kernel32", "WaitForSingleObject", &[event, 10]) == 0 {
            notifications += 1;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    check("Stop", method(process, cpu, buffer, 18, &[])?)?;
    // The rate rises as RATE * 2^(t / T): RATE * T / ln 2 frames in all.
    let expected = f64::from(RATE) * elapsed / std::f64::consts::LN_2;
    println!(
        "audio-test: DirectSound: play cursor travelled {} frames in {elapsed:.3} s (about {expected:.0} expected for the 1x-2x frequency ramp), {notifications} position notifications (about {:.0} expected), final frequency {freq} Hz",
        travelled / 2,
        expected / (f64::from(frames) / 4.0)
    );
    for object in [notify, buffer, primary, ds] {
        method(process, cpu, object, 2, &[])?;
    }
    let voices = sound::system(process).engine.mixer.voice_count();
    if voices != 0 {
        bail!("{voices} voices left after releasing every buffer");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Test builds always use the null sink, so this plays nothing.
    #[test]
    fn audio_test_runs_on_the_null_sink() {
        super::run().unwrap();
    }
}
