//! The audio engine of a process, shared by DirectSound and `waveOut`, and
//! the audio service thread.
//!
//! Notifications to guest code never come from the audio thread. The mixer
//! wakes the service thread after every mixed piece; that thread has a
//! guest thread context of its own and runs the clients that turn mixer
//! progress into guest-visible effects: `waveOut` header flags and
//! callbacks, DirectSound position notifications. It plays the part of the
//! Windows audio driver's notification thread.

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use super::Process;
use super::thread::ThreadState;
use crate::audio::format::MAX_CHANNELS;
use crate::audio::{Engine, PcmFormat, SampleKind};
use crate::cpu::Cpu;

/// Bytes of a `WAVEFORMATEX` up to and including `cbSize`.
pub const WAVEFORMATEX_SIZE: u32 = 18;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_*` GUIDs end with these bytes after the format tag.
const KSDATAFORMAT_SUBTYPE_TAIL: [u8; 14] = [0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

/// Reads a `WAVEFORMATEX` (or `WAVEFORMATEXTENSIBLE`). `Ok(None)` for
/// formats the mixer cannot play: anything but 8/16/24/32-bit integer or
/// 32-bit float PCM in one or two channels with a consistent block size.
pub fn read_wave_format(mem: &crate::mem::GuestMemory, addr: u32) -> Result<Option<PcmFormat>, crate::mem::Fault> {
    let tag = mem.read_u16(addr)?;
    let channels = mem.read_u16(addr + 2)?;
    let rate = mem.read_u32(addr + 4)?;
    let block_align = mem.read_u16(addr + 12)?;
    let bits = mem.read_u16(addr + 14)?;
    let tag = if tag == WAVE_FORMAT_EXTENSIBLE {
        if mem.read_u16(addr + 16)? < 22 {
            return Ok(None);
        }
        let mut guid = [0u8; 16];
        mem.read_into(addr + 24, &mut guid)?;
        if guid[2..] != KSDATAFORMAT_SUBTYPE_TAIL {
            return Ok(None);
        }
        u16::from_le_bytes([guid[0], guid[1]])
    } else {
        tag
    };
    let kind = match (tag, bits) {
        (WAVE_FORMAT_PCM, 8) => SampleKind::U8,
        (WAVE_FORMAT_PCM, 16) => SampleKind::I16,
        (WAVE_FORMAT_PCM, 24) => SampleKind::I24,
        (WAVE_FORMAT_PCM, 32) => SampleKind::I32,
        (WAVE_FORMAT_IEEE_FLOAT, 32) => SampleKind::F32,
        _ => return Ok(None),
    };
    if !(1..=MAX_CHANNELS).contains(&channels) || !(100..=384_000).contains(&rate) {
        return Ok(None);
    }
    let format = PcmFormat::new(rate, channels, kind);
    Ok((u32::from(block_align) == format.block_align()).then_some(format))
}

/// Writes a plain `WAVEFORMATEX` describing `format` (18 bytes).
pub fn write_wave_format(mem: &crate::mem::GuestMemory, addr: u32, format: &PcmFormat) -> Result<(), crate::mem::Fault> {
    let tag = if format.kind == SampleKind::F32 { WAVE_FORMAT_IEEE_FLOAT } else { WAVE_FORMAT_PCM };
    let block = format.block_align();
    mem.write_u16(addr, tag)?;
    mem.write_u16(addr + 2, format.channels)?;
    mem.write_u32(addr + 4, format.rate)?;
    mem.write_u32(addr + 8, format.rate * block)?;
    mem.write_u16(addr + 12, block as u16)?;
    mem.write_u16(addr + 14, (format.kind.bytes() * 8) as u16)?;
    mem.write_u16(addr + 16, 0)
}

/// Work done on the service thread.
pub trait ServiceClient: Send + Sync {
    fn service(&self, cpu: &mut Cpu, process: &Process);
}

/// Longest the service thread sleeps when the mixer does not wake it.
const IDLE_WAKE: Duration = Duration::from_millis(20);

pub struct SoundSystem {
    pub engine: Engine,
    process: Weak<Process>,
    service: Mutex<Service>,
}

#[derive(Default)]
struct Service {
    thread: Option<std::thread::Thread>,
    clients: Vec<Weak<dyn ServiceClient>>,
}

type Registry = Mutex<Vec<(Weak<Process>, Arc<SoundSystem>)>>;

fn registry() -> &'static Registry {
    static SYSTEMS: OnceLock<Registry> = OnceLock::new();
    SYSTEMS.get_or_init(Default::default)
}

fn find(systems: &mut Vec<(Weak<Process>, Arc<SoundSystem>)>, process: &Process) -> Option<Arc<SoundSystem>> {
    systems.retain(|(p, _)| p.strong_count() > 0);
    systems.iter().find(|(p, _)| std::ptr::eq(p.as_ptr(), process)).map(|(_, s)| s.clone())
}

/// The sound system of `process`, opening the audio output on first use.
pub fn system(process: &Process) -> Arc<SoundSystem> {
    let mut systems = registry().lock().unwrap();
    if let Some(system) = find(&mut systems, process) {
        return system;
    }
    let engine = Engine::open_default();
    eprintln!("xiii-recomp: audio output: {}", engine.description());
    let system = Arc::new(SoundSystem { engine, process: Arc::downgrade(&process.arc()), service: Default::default() });
    systems.push((Arc::downgrade(&process.arc()), system.clone()));
    system
}

/// Gives `process` a specific engine (tests drive a manual one).
#[cfg(test)]
pub fn install(process: &Process, engine: Engine) -> Arc<SoundSystem> {
    let mut systems = registry().lock().unwrap();
    systems.retain(|(p, _)| p.strong_count() > 0 && !std::ptr::eq(p.as_ptr(), process));
    let system = Arc::new(SoundSystem { engine, process: Arc::downgrade(&process.arc()), service: Default::default() });
    systems.push((Arc::downgrade(&process.arc()), system.clone()));
    system
}

impl SoundSystem {
    /// Runs `client` on the service thread until it is dropped.
    pub fn register(self: &Arc<Self>, client: Weak<dyn ServiceClient>) {
        let mut service = self.service.lock().unwrap();
        service.clients.push(client);
        if service.thread.is_none() {
            service.thread = self.start_service();
        }
        if let Some(thread) = &service.thread {
            thread.unpark();
        }
    }

    /// Wakes the service thread now.
    pub fn wake(&self) {
        if let Some(thread) = &self.service.lock().unwrap().thread {
            thread.unpark();
        }
    }

    fn start_service(self: &Arc<Self>) -> Option<std::thread::Thread> {
        let process = self.process.upgrade()?;
        let (id, cpu) = process.new_thread(0, 0, 0x1_0000, false).ok()?;
        if let Some(record) = process.threads.lock().unwrap().records.get_mut(&id) {
            record.state = ThreadState::Running;
        }
        let cpu = ServiceCpu(cpu);
        let system = Arc::downgrade(self);
        let weak_process = self.process.clone();
        let handle = std::thread::Builder::new()
            .name("audio-service".into())
            .spawn(move || {
                let mut cpu = cpu;
                run_service(&system, &mut cpu.0);
                if let Some(process) = weak_process.upgrade() {
                    process.thread_exited(id, 0);
                }
            })
            .ok()?;
        self.engine.mixer.add_listener(handle.thread().clone());
        Some(handle.thread().clone())
    }
}

/// The service thread's guest CPU, moved to it once.
struct ServiceCpu(Box<Cpu>);

unsafe impl Send for ServiceCpu {}

fn run_service(system: &Weak<SoundSystem>, cpu: &mut Cpu) {
    loop {
        let Some(sys) = system.upgrade() else { return };
        let Some(process) = sys.process.upgrade() else { return };
        let clients: Vec<Arc<dyn ServiceClient>> = {
            let mut service = sys.service.lock().unwrap();
            service.clients.retain(|c| c.strong_count() > 0);
            service.clients.iter().filter_map(Weak::upgrade).collect()
        };
        drop(sys);
        for client in &clients {
            client.service(cpu, &process);
        }
        drop(clients);
        drop(process);
        std::thread::park_timeout(IDLE_WAKE);
    }
}
