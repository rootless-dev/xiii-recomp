//! `IDirectSoundBuffer8` and `IDirectSoundNotify`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use super::spatial;
use super::*;
use crate::audio::{SampleKind, Voice};
use crate::cpu::Cpu;
use crate::mem::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE};
use crate::win32::heap::HEAP_ZERO_MEMORY;
use crate::win32::com::{E_NOINTERFACE, IID_IUNKNOWN, S_OK};
use crate::win32::guest_call;
use crate::win32::sound::{ServiceClient, WAVEFORMATEX_SIZE, read_wave_format, write_wave_format};

const DSBSIZE_MIN: u32 = 4;
const DSBSIZE_MAX: u32 = 0x0FFF_FFFF;
/// `sizeof(DSBUFFERDESC)` of DirectX 7 and later, and of DirectX 3.
const DSBUFFERDESC_SIZE: u32 = 36;
const DSBUFFERDESC1_SIZE: u32 = 20;
/// `sizeof(DSBCAPS)`.
const DSBCAPS_SIZE: u32 = 20;

const DSBLOCK_FROMWRITECURSOR: u32 = 0x1;
const DSBLOCK_ENTIREBUFFER: u32 = 0x2;
const DSBPLAY_LOOPING: u32 = 0x1;
pub const DSBSTATUS_PLAYING: u32 = 0x1;
pub const DSBSTATUS_LOOPING: u32 = 0x4;
const DSBSTATUS_LOCSOFTWARE: u32 = 0x10;
pub const DSBPN_OFFSETSTOP: u32 = 0xFFFF_FFFF;
const DSBVOLUME_MIN: i32 = -10_000;
const DSBPAN_RIGHT: i32 = 10_000;

/// Flags a primary buffer may be created with.
const PRIMARY_FLAGS: u32 = DSBCAPS_PRIMARYBUFFER
    | DSBCAPS_CTRL3D
    | DSBCAPS_CTRLPAN
    | DSBCAPS_CTRLVOLUME
    | DSBCAPS_LOCHARDWARE
    | DSBCAPS_LOCSOFTWARE
    | DSBCAPS_STICKYFOCUS
    | DSBCAPS_GLOBALFOCUS
    | DSBCAPS_GETCURRENTPOSITION2
    | DSBCAPS_STATIC;

pub fn register(t: &mut HostTable) {
    let i = &IDIRECTSOUNDBUFFER8;
    i.register(t, "QueryInterface", stdcall!(query_interface));
    i.register(t, "AddRef", stdcall!(crate::win32::com::add_ref));
    i.register(t, "Release", stdcall!(crate::win32::com::release));
    i.register(t, "GetCaps", stdcall!(get_caps));
    i.register(t, "GetCurrentPosition", stdcall!(get_current_position));
    i.register(t, "GetFormat", stdcall!(get_format));
    i.register(t, "GetVolume", stdcall!(get_volume));
    i.register(t, "GetPan", stdcall!(get_pan));
    i.register(t, "GetFrequency", stdcall!(get_frequency));
    i.register(t, "GetStatus", stdcall!(get_status));
    i.register(t, "Initialize", stdcall!(initialize));
    i.register(t, "Lock", stdcall!(lock));
    i.register(t, "Play", stdcall!(play));
    i.register(t, "SetCurrentPosition", stdcall!(set_current_position));
    i.register(t, "SetFormat", stdcall!(set_format));
    i.register(t, "SetVolume", stdcall!(set_volume));
    i.register(t, "SetPan", stdcall!(set_pan));
    i.register(t, "SetFrequency", stdcall!(set_frequency));
    i.register(t, "Stop", stdcall!(stop));
    i.register(t, "Unlock", stdcall!(unlock));
    i.register(t, "Restore", stdcall!(restore));
    i.register(t, "SetFX", stdcall!(set_fx));
    i.register(t, "AcquireResources", stdcall!(acquire_resources));
    i.register(t, "GetObjectInPath", stdcall!(get_object_in_path));
    let n = &IDIRECTSOUNDNOTIFY;
    n.register(t, "QueryInterface", stdcall!(notify_query_interface));
    n.register(t, "AddRef", stdcall!(crate::win32::com::add_ref));
    n.register(t, "Release", stdcall!(crate::win32::com::release));
    n.register(t, "SetNotificationPositions", stdcall!(set_notification_positions));
}

/// Host state of an `IDirectSoundBuffer8` object.
pub enum BufferCom {
    Primary { device: Arc<Device>, flags: u32 },
    Secondary(Arc<Secondary>),
}

/// Host state of an `IDirectSoundNotify` object.
pub struct NotifyCom(pub Arc<Secondary>);

/// Buffers smaller than this come from the process heap; larger ones get
/// pages of their own.
const HEAP_LIMIT: u32 = 0x1_0000;

/// Guest memory holding a buffer's samples, shared by duplicates.
struct GuestBlock {
    process: Weak<Process>,
    addr: u32,
    from_heap: bool,
}

impl GuestBlock {
    /// Zeroed guest memory for `bytes` bytes.
    fn alloc(process: &Process, bytes: u32) -> Option<GuestBlock> {
        let (addr, from_heap) = if bytes < HEAP_LIMIT {
            let mut heaps = process.heaps.lock().unwrap();
            (heaps.get_mut(process.process_heap)?.alloc(&process.mem, bytes, HEAP_ZERO_MEMORY)?, true)
        } else {
            (process.mem.alloc(0, bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).ok()?, false)
        };
        Some(GuestBlock { process: Arc::downgrade(&process.arc()), addr, from_heap })
    }
}

impl Drop for GuestBlock {
    fn drop(&mut self) {
        let Some(process) = self.process.upgrade() else { return };
        if self.from_heap {
            if let Some(heap) = process.heaps.lock().unwrap().get_mut(process.process_heap) {
                heap.free(&process.mem, self.addr);
            }
        } else {
            let _ = process.mem.free(self.addr, 0, MEM_RELEASE);
        }
    }
}

/// A secondary buffer.
pub struct Secondary {
    pub(super) device: Arc<Device>,
    // Dropped before `memory`: the mixer stops reading before it is freed.
    voice: Voice,
    memory: Arc<GuestBlock>,
    pub(super) format: PcmFormat,
    pub(super) flags: u32,
    pub(super) bytes: u32,
    pub(super) params: Mutex<Params>,
    notify: Mutex<Notify>,
    service_registered: AtomicBool,
    self_ref: Weak<Secondary>,
}

pub(super) struct Params {
    volume: i32,
    pan: i32,
    /// 0 plays at the format's rate.
    frequency: u32,
    pub(super) spatial: Option<spatial::Source>,
}

#[derive(Default)]
struct Notify {
    /// (frame, event) pairs; `None` frames notify on stop.
    positions: Vec<(Option<u64>, u32)>,
    /// Play position when last checked.
    last: u64,
    was_playing: bool,
    events: u64,
}

impl Secondary {
    fn new(device: &Arc<Device>, memory: Arc<GuestBlock>, format: PcmFormat, flags: u32, bytes: u32, params: Params) -> Option<Arc<Secondary>> {
        let process = device.process.upgrade()?;
        let ptr = process.mem.host_ptr(memory.addr);
        // The voice is dropped before the memory it reads (field order).
        let voice = unsafe { device.system.engine.mixer.new_ring(format, ptr, bytes)? };
        let buffer = Arc::new_cyclic(|weak| Secondary {
            device: device.clone(),
            voice,
            memory,
            format,
            flags,
            bytes,
            params: Mutex::new(params),
            notify: Mutex::new(Notify::default()),
            service_registered: AtomicBool::new(false),
            self_ref: weak.clone(),
        });
        if buffer.flags & DSBCAPS_CTRL3D != 0 {
            device.spatial.lock().unwrap().buffers.push(Arc::downgrade(&buffer));
        }
        buffer.apply();
        Some(buffer)
    }

    fn frames(&self) -> u64 {
        u64::from(self.bytes / self.format.block_align())
    }

    /// Pushes volume, pan, frequency and 3D effects to the voice.
    pub(super) fn apply(&self) {
        let listener = self.device.spatial.lock().unwrap().listener();
        let params = self.params.lock().unwrap();
        let base = if params.frequency == 0 { self.format.rate } else { params.frequency };
        let (mut gains, mut ratio) = (volume_pan_gains(params.volume, params.pan), 1.0f32);
        if let Some(source) = &params.spatial {
            let effect = spatial::render(&source.current, &listener, self.flags & DSBCAPS_MUTE3DATMAXDISTANCE != 0);
            gains = [gains[0] * effect.gains[0], gains[1] * effect.gains[1]];
            ratio = effect.pitch;
        }
        drop(params);
        self.voice.set_gain(gains);
        self.voice.set_frequency(((base as f32 * ratio).round() as u32).clamp(1, DSBFREQUENCY_MAX * 4));
    }

    /// Events whose positions the play cursor passed since the last check,
    /// and the stop events when playback stopped.
    fn crossed(&self, n: &mut Notify, stopping: bool) -> Vec<u32> {
        let frames = self.frames();
        let status = self.voice.status();
        let events = self.voice.events();
        let (pos, _) = self.voice.ring_position();
        let mut fire = Vec::new();
        if n.was_playing {
            let ended = events != n.events;
            let advance = if ended { frames - 1 - n.last.min(frames - 1) } else { (pos + frames - n.last) % frames };
            for &(at, event) in &n.positions {
                if let Some(at) = at {
                    let distance = (at + frames - n.last) % frames;
                    if advance > 0 && (1..=advance).contains(&distance) {
                        fire.push(event);
                    }
                }
            }
            if ended || stopping || !status.playing {
                fire.extend(n.positions.iter().filter(|(at, _)| at.is_none()).map(|&(_, event)| event));
            }
        }
        n.last = pos;
        n.was_playing = status.playing && !stopping;
        n.events = events;
        fire
    }

    fn restart_notifications(&self) {
        let mut n = self.notify.lock().unwrap();
        n.last = self.voice.ring_position().0;
        n.was_playing = self.voice.status().playing;
        n.events = self.voice.events();
    }
}

impl ServiceClient for Secondary {
    fn service(&self, cpu: &mut Cpu, _process: &Process) {
        let fire = {
            let mut n = self.notify.lock().unwrap();
            if n.positions.is_empty() || !n.was_playing {
                return;
            }
            self.crossed(&mut n, false)
        };
        for event in fire {
            guest_call::call_import(cpu, "kernel32", "SetEvent", &[event]);
        }
    }
}

fn buffer(ctx: &Ctx, this: u32) -> Option<Arc<BufferCom>> {
    ctx.process.com.get::<BufferCom>(this)
}

fn secondary(ctx: &Ctx, this: u32) -> Option<Arc<Secondary>> {
    match &*buffer(ctx, this)? {
        BufferCom::Secondary(s) => Some(s.clone()),
        BufferCom::Primary { .. } => None,
    }
}

fn new_com(ctx: &mut Ctx, interface: &'static Interface, host: Arc<dyn std::any::Any + Send + Sync>, out: u32) -> Result<u32, Fault> {
    let Some(this) = ctx.process.com.create(ctx.process, interface, host) else { return Ok(DSERR_OUTOFMEMORY) };
    ctx.mem().write_u32(out, this)?;
    Ok(DS_OK)
}

/// `IDirectSound8::CreateSoundBuffer`.
pub(super) fn create(ctx: &mut Ctx, device: &Arc<Device>, desc: u32, out: u32) -> Result<u32, Fault> {
    let size = ctx.mem().read_u32(desc)?;
    if size != DSBUFFERDESC_SIZE && size != DSBUFFERDESC1_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let flags = ctx.mem().read_u32(desc + 4)?;
    let bytes = ctx.mem().read_u32(desc + 8)?;
    let wfx = ctx.mem().read_u32(desc + 16)?;
    if flags & DSBCAPS_LOCHARDWARE != 0 && flags & DSBCAPS_LOCSOFTWARE != 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    if flags & DSBCAPS_PRIMARYBUFFER != 0 {
        if bytes != 0 || wfx != 0 || flags & !PRIMARY_FLAGS != 0 {
            return Ok(DSERR_INVALIDPARAM);
        }
        return new_com(ctx, &IDIRECTSOUNDBUFFER8, Arc::new(BufferCom::Primary { device: device.clone(), flags }), out);
    }
    if wfx == 0 || !(DSBSIZE_MIN..=DSBSIZE_MAX).contains(&bytes) {
        return Ok(DSERR_INVALIDPARAM);
    }
    if flags & DSBCAPS_CTRL3D != 0 && flags & DSBCAPS_CTRLPAN != 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    // No hardware voices exist (GetCaps reports none).
    if flags & DSBCAPS_LOCHARDWARE != 0 {
        return Ok(DSERR_INVALIDCALL);
    }
    let Some(format) = read_wave_format(ctx.mem(), wfx)? else { return Ok(DSERR_BADFORMAT) };
    if flags & DSBCAPS_CTRL3D != 0 && format.channels != 1 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let block = format.block_align();
    let bytes = (bytes - bytes % block).max(block);
    let Some(memory) = GuestBlock::alloc(ctx.process, bytes) else { return Ok(DSERR_OUTOFMEMORY) };
    if format.kind == SampleKind::U8 {
        ctx.mem().fill(memory.addr, bytes, 0x80)?;
    }
    let memory = Arc::new(memory);
    let spatial = (flags & DSBCAPS_CTRL3D != 0).then(spatial::Source::default);
    let params = Params { volume: 0, pan: 0, frequency: 0, spatial };
    let Some(secondary) = Secondary::new(device, memory, format, flags, bytes, params) else { return Ok(DSERR_ALLOCATED) };
    new_com(ctx, &IDIRECTSOUNDBUFFER8, Arc::new(BufferCom::Secondary(secondary)), out)
}

/// `IDirectSound8::DuplicateSoundBuffer`: a new voice over the same
/// samples, with the original's settings, stopped at position 0.
pub(super) fn duplicate(ctx: &mut Ctx, device: &Arc<Device>, original: u32, out: u32) -> Result<u32, Fault> {
    let Some(source) = secondary(ctx, original) else { return Ok(DSERR_INVALIDCALL) };
    let params = {
        let p = source.params.lock().unwrap();
        Params { volume: p.volume, pan: p.pan, frequency: p.frequency, spatial: p.spatial.clone() }
    };
    let Some(copy) = Secondary::new(device, source.memory.clone(), source.format, source.flags, source.bytes, params) else {
        return Ok(DSERR_ALLOCATED);
    };
    new_com(ctx, &IDIRECTSOUNDBUFFER8, Arc::new(BufferCom::Secondary(copy)), out)
}

fn query_interface(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    let mut iid = [0u8; 16];
    ctx.mem().read_into(riid, &mut iid)?;
    ctx.mem().write_u32(out, 0)?;
    if iid == IID_IUNKNOWN || iid == IID_IDIRECTSOUNDBUFFER || iid == IID_IDIRECTSOUNDBUFFER8 {
        ctx.process.com.add_ref(this);
        ctx.mem().write_u32(out, this)?;
        return Ok(S_OK);
    }
    match (&*com, iid) {
        (BufferCom::Secondary(s), IID_IDIRECTSOUNDNOTIFY) if s.flags & DSBCAPS_CTRLPOSITIONNOTIFY != 0 => {
            new_com(ctx, &IDIRECTSOUNDNOTIFY, Arc::new(NotifyCom(s.clone())), out)
        }
        (BufferCom::Secondary(s), IID_IDIRECTSOUND3DBUFFER) if s.flags & DSBCAPS_CTRL3D != 0 => {
            new_com(ctx, &IDIRECTSOUND3DBUFFER, Arc::new(spatial::Buffer3DCom(s.clone())), out)
        }
        (BufferCom::Primary { device, flags }, IID_IDIRECTSOUND3DLISTENER) if flags & DSBCAPS_CTRL3D != 0 => {
            new_com(ctx, &IDIRECTSOUND3DLISTENER, Arc::new(spatial::ListenerCom(device.clone())), out)
        }
        // IKsPropertySet (EAX) and everything else.
        _ => Ok(E_NOINTERFACE),
    }
}

fn get_caps(ctx: &mut Ctx, this: u32, caps: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if caps == 0 || ctx.mem().read_u32(caps)? != DSBCAPS_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let (flags, bytes) = match &*com {
        BufferCom::Primary { device, flags } => (*flags, primary_bytes(&device.primary.lock().unwrap().format)),
        BufferCom::Secondary(s) => (s.flags, s.bytes),
    };
    let flags = (flags & !DSBCAPS_LOCDEFER) | DSBCAPS_LOCSOFTWARE;
    for (i, value) in [DSBCAPS_SIZE, flags, bytes, 0, 0].iter().enumerate() {
        ctx.mem().write_u32(caps + 4 * i as u32, *value)?;
    }
    Ok(DS_OK)
}

/// Size reported for the primary buffer: a tenth of a second.
fn primary_bytes(format: &PcmFormat) -> u32 {
    (format.rate / 10).max(1) * format.block_align()
}

fn get_current_position(ctx: &mut Ctx, this: u32, play: u32, write: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    let (play_bytes, write_bytes) = match &*com {
        BufferCom::Primary { device, .. } => {
            let format = device.primary.lock().unwrap().format;
            let mixer = &device.system.engine.mixer;
            let frames = mixer.rendered_frames() * u64::from(format.rate) / u64::from(mixer.rate());
            let at = (frames * u64::from(format.block_align())) % u64::from(primary_bytes(&format));
            (at as u32, at as u32)
        }
        BufferCom::Secondary(s) => {
            let (p, w) = s.voice.ring_position();
            let block = u64::from(s.format.block_align());
            ((p * block) as u32, (w * block) as u32)
        }
    };
    if play != 0 {
        ctx.mem().write_u32(play, play_bytes)?;
    }
    if write != 0 {
        ctx.mem().write_u32(write, write_bytes)?;
    }
    Ok(DS_OK)
}

fn get_format(ctx: &mut Ctx, this: u32, wfx: u32, size: u32, written: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    let format = match &*com {
        BufferCom::Primary { device, .. } => device.primary.lock().unwrap().format,
        BufferCom::Secondary(s) => s.format,
    };
    if wfx == 0 {
        if written == 0 {
            return Ok(DSERR_INVALIDPARAM);
        }
        ctx.mem().write_u32(written, WAVEFORMATEX_SIZE)?;
        return Ok(DS_OK);
    }
    if size < WAVEFORMATEX_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    write_wave_format(ctx.mem(), wfx, &format)?;
    if written != 0 {
        ctx.mem().write_u32(written, WAVEFORMATEX_SIZE)?;
    }
    Ok(DS_OK)
}

/// The flags the buffer was created with.
fn flags_of(com: &BufferCom) -> u32 {
    match com {
        BufferCom::Primary { flags, .. } => *flags,
        BufferCom::Secondary(s) => s.flags,
    }
}

fn get_volume(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    if flags_of(&com) & DSBCAPS_CTRLVOLUME == 0 {
        return Ok(DSERR_CONTROLUNAVAIL);
    }
    let volume = match &*com {
        BufferCom::Primary { device, .. } => device.primary.lock().unwrap().volume,
        BufferCom::Secondary(s) => s.params.lock().unwrap().volume,
    };
    ctx.mem().write_u32(out, volume as u32)?;
    Ok(DS_OK)
}

fn get_pan(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    if flags_of(&com) & DSBCAPS_CTRLPAN == 0 {
        return Ok(DSERR_CONTROLUNAVAIL);
    }
    let pan = match &*com {
        BufferCom::Primary { device, .. } => device.primary.lock().unwrap().pan,
        BufferCom::Secondary(s) => s.params.lock().unwrap().pan,
    };
    ctx.mem().write_u32(out, pan as u32)?;
    Ok(DS_OK)
}

fn get_frequency(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let BufferCom::Secondary(s) = &*com else { return Ok(DSERR_CONTROLUNAVAIL) };
    if s.flags & DSBCAPS_CTRLFREQUENCY == 0 {
        return Ok(DSERR_CONTROLUNAVAIL);
    }
    let frequency = s.params.lock().unwrap().frequency;
    ctx.mem().write_u32(out, if frequency == 0 { s.format.rate } else { frequency })?;
    Ok(DS_OK)
}

fn get_status(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let status = match &*com {
        BufferCom::Primary { device, .. } => {
            if device.primary.lock().unwrap().playing { DSBSTATUS_PLAYING | DSBSTATUS_LOOPING } else { 0 }
        }
        BufferCom::Secondary(s) => {
            let st = s.voice.status();
            let mut status = 0;
            if st.playing {
                status |= DSBSTATUS_PLAYING;
                if st.looping {
                    status |= DSBSTATUS_LOOPING;
                }
            }
            if s.flags & DSBCAPS_LOCDEFER != 0 && st.playing {
                status |= DSBSTATUS_LOCSOFTWARE;
            }
            status
        }
    };
    ctx.mem().write_u32(out, status)?;
    Ok(DS_OK)
}

fn initialize(ctx: &mut Ctx, this: u32, _ds: u32, _desc: u32) -> u32 {
    if buffer(ctx, this).is_some() { DSERR_ALREADYINITIALIZED } else { DSERR_INVALIDPARAM }
}

#[allow(clippy::too_many_arguments)]
fn lock(ctx: &mut Ctx, this: u32, offset: u32, bytes: u32, ptr1: u32, len1: u32, ptr2: u32, len2: u32, flags: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    let s = match &*com {
        BufferCom::Secondary(s) => s,
        BufferCom::Primary { device, .. } => {
            // Writing the primary buffer directly is not offered.
            let level = device.cooperative_level.load(Ordering::Relaxed);
            return Ok(if level < DSSCL_WRITEPRIMARY { DSERR_PRIORITYLEVELNEEDED } else { DSERR_INVALIDCALL });
        }
    };
    if ptr1 == 0 || len1 == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let size = s.bytes;
    let offset = if flags & DSBLOCK_FROMWRITECURSOR != 0 {
        (s.voice.ring_position().1 * u64::from(s.format.block_align())) as u32
    } else {
        offset
    };
    let bytes = if flags & DSBLOCK_ENTIREBUFFER != 0 { size } else { bytes };
    if bytes == 0 || bytes > size || offset >= size {
        return Ok(DSERR_INVALIDPARAM);
    }
    let first = bytes.min(size - offset);
    let second = if ptr2 != 0 { bytes - first } else { 0 };
    let base = s.memory.addr;
    ctx.mem().write_u32(ptr1, base + offset)?;
    ctx.mem().write_u32(len1, first)?;
    if ptr2 != 0 {
        ctx.mem().write_u32(ptr2, if second > 0 { base } else { 0 })?;
    }
    if len2 != 0 {
        ctx.mem().write_u32(len2, second)?;
    }
    Ok(DS_OK)
}

/// The samples are read in place, so there is nothing to copy; the
/// pointers are only checked.
fn unlock(ctx: &mut Ctx, this: u32, ptr1: u32, len1: u32, ptr2: u32, len2: u32) -> u32 {
    let Some(s) = secondary(ctx, this) else {
        return if buffer(ctx, this).is_some() { DSERR_INVALIDCALL } else { DSERR_INVALIDPARAM };
    };
    let (base, end) = (s.memory.addr, s.memory.addr + s.bytes);
    let inside = |ptr: u32, len: u32| ptr == 0 || (ptr >= base && u64::from(ptr) + u64::from(len) <= u64::from(end));
    if !inside(ptr1, len1) || !inside(ptr2, len2) {
        return DSERR_INVALIDPARAM;
    }
    DS_OK
}

fn play(ctx: &mut Ctx, this: u32, _reserved: u32, _priority: u32, flags: u32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    match &*com {
        BufferCom::Primary { device, .. } => device.primary.lock().unwrap().playing = true,
        BufferCom::Secondary(s) => {
            s.voice.play(flags & DSBPLAY_LOOPING != 0);
            s.restart_notifications();
        }
    }
    DS_OK
}

fn set_current_position(ctx: &mut Ctx, this: u32, position: u32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    let BufferCom::Secondary(s) = &*com else { return DSERR_INVALIDCALL };
    if position >= s.bytes {
        return DSERR_INVALIDPARAM;
    }
    s.voice.set_position(u64::from(position / s.format.block_align()));
    s.restart_notifications();
    DS_OK
}

fn set_format(ctx: &mut Ctx, this: u32, wfx: u32) -> Result<u32, Fault> {
    let Some(com) = buffer(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    let BufferCom::Primary { device, .. } = &*com else { return Ok(DSERR_INVALIDCALL) };
    if device.cooperative_level.load(Ordering::Relaxed) < DSSCL_PRIORITY {
        return Ok(DSERR_PRIORITYLEVELNEEDED);
    }
    if wfx == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let Some(format) = read_wave_format(ctx.mem(), wfx)? else { return Ok(DSERR_BADFORMAT) };
    device.primary.lock().unwrap().format = format;
    Ok(DS_OK)
}

fn set_volume(ctx: &mut Ctx, this: u32, volume: i32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    if flags_of(&com) & DSBCAPS_CTRLVOLUME == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if !(DSBVOLUME_MIN..=0).contains(&volume) {
        return DSERR_INVALIDPARAM;
    }
    match &*com {
        BufferCom::Primary { device, .. } => {
            let mut primary = device.primary.lock().unwrap();
            primary.volume = volume;
            device.apply_master(&primary);
        }
        BufferCom::Secondary(s) => {
            s.params.lock().unwrap().volume = volume;
            s.apply();
        }
    }
    DS_OK
}

fn set_pan(ctx: &mut Ctx, this: u32, pan: i32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    if flags_of(&com) & DSBCAPS_CTRLPAN == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if !(-DSBPAN_RIGHT..=DSBPAN_RIGHT).contains(&pan) {
        return DSERR_INVALIDPARAM;
    }
    match &*com {
        BufferCom::Primary { device, .. } => {
            let mut primary = device.primary.lock().unwrap();
            primary.pan = pan;
            device.apply_master(&primary);
        }
        BufferCom::Secondary(s) => {
            s.params.lock().unwrap().pan = pan;
            s.apply();
        }
    }
    DS_OK
}

fn set_frequency(ctx: &mut Ctx, this: u32, frequency: u32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    let BufferCom::Secondary(s) = &*com else { return DSERR_CONTROLUNAVAIL };
    if s.flags & DSBCAPS_CTRLFREQUENCY == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if frequency != 0 && !(DSBFREQUENCY_MIN..=DSBFREQUENCY_MAX).contains(&frequency) {
        return DSERR_INVALIDPARAM;
    }
    s.params.lock().unwrap().frequency = frequency;
    s.apply();
    DS_OK
}

fn stop(ctx: &mut Ctx, this: u32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    match &*com {
        BufferCom::Primary { device, .. } => device.primary.lock().unwrap().playing = false,
        BufferCom::Secondary(s) => {
            let fire = {
                let mut n = s.notify.lock().unwrap();
                let fire = if n.positions.is_empty() { Vec::new() } else { s.crossed(&mut n, true) };
                s.voice.stop();
                n.last = s.voice.ring_position().0;
                n.was_playing = false;
                fire
            };
            for event in fire {
                guest_call::call_import(ctx.cpu, "kernel32", "SetEvent", &[event]);
            }
        }
    }
    DS_OK
}

fn restore(ctx: &mut Ctx, this: u32) -> u32 {
    if buffer(ctx, this).is_some() { DS_OK } else { DSERR_INVALIDPARAM }
}

fn set_fx(ctx: &mut Ctx, this: u32, count: u32, _descs: u32, _results: u32) -> u32 {
    let Some(com) = buffer(ctx, this) else { return DSERR_INVALIDPARAM };
    if flags_of(&com) & DSBCAPS_CTRLFX == 0 {
        return DSERR_CONTROLUNAVAIL;
    }
    if count == 0 { DS_OK } else { DSERR_FXUNAVAILABLE }
}

fn acquire_resources(ctx: &mut Ctx, this: u32, _flags: u32, _count: u32, _results: u32) -> u32 {
    if buffer(ctx, this).is_some() { DS_OK } else { DSERR_INVALIDPARAM }
}

fn get_object_in_path(ctx: &mut Ctx, this: u32, _guid: u32, _index: u32, _iid: u32, out: u32) -> Result<u32, Fault> {
    if buffer(ctx, this).is_none() {
        return Ok(DSERR_INVALIDPARAM);
    }
    if out != 0 {
        ctx.mem().write_u32(out, 0)?;
    }
    Ok(DSERR_OBJECTNOTFOUND)
}

fn notify_query_interface(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let Some(notify) = ctx.process.com.get::<NotifyCom>(this) else { return Ok(DSERR_INVALIDPARAM) };
    let mut iid = [0u8; 16];
    ctx.mem().read_into(riid, &mut iid)?;
    ctx.mem().write_u32(out, 0)?;
    if iid == IID_IUNKNOWN || iid == IID_IDIRECTSOUNDNOTIFY {
        ctx.process.com.add_ref(this);
        ctx.mem().write_u32(out, this)?;
        return Ok(S_OK);
    }
    if iid == IID_IDIRECTSOUNDBUFFER || iid == IID_IDIRECTSOUNDBUFFER8 {
        return new_com(ctx, &IDIRECTSOUNDBUFFER8, Arc::new(BufferCom::Secondary(notify.0.clone())), out);
    }
    Ok(E_NOINTERFACE)
}

/// `SetNotificationPositions(count, DSBPOSITIONNOTIFY*)`.
fn set_notification_positions(ctx: &mut Ctx, this: u32, count: u32, positions: u32) -> Result<u32, Fault> {
    let Some(notify) = ctx.process.com.get::<NotifyCom>(this) else { return Ok(DSERR_INVALIDPARAM) };
    let s = &notify.0;
    if s.voice.status().playing {
        return Ok(DSERR_INVALIDCALL);
    }
    if count > 0 && positions == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mut list = Vec::with_capacity(count as usize);
    for i in 0..count {
        let offset = ctx.mem().read_u32(positions + 8 * i)?;
        let event = ctx.mem().read_u32(positions + 8 * i + 4)?;
        if offset == DSBPN_OFFSETSTOP {
            list.push((None, event));
        } else if offset < s.bytes {
            list.push((Some(u64::from(offset / s.format.block_align())), event));
        } else {
            return Ok(DSERR_INVALIDPARAM);
        }
    }
    s.notify.lock().unwrap().positions = list;
    if count > 0 && !s.service_registered.swap(true, Ordering::AcqRel) {
        let client: Weak<dyn ServiceClient> = s.self_ref.clone();
        s.device.system.register(client);
    }
    Ok(DS_OK)
}
