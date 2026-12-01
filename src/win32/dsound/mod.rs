//! DSOUND: DirectSound 8 on the host mixer.
//!
//! `DirectSoundCreate(8)` returns an `IDirectSound8` whose buffers are
//! software buffers: the primary buffer stands for the mix (its volume and
//! pan are the master gains, its format is recorded), and every secondary
//! buffer is a ring of guest memory read in place by a mixer voice, so
//! `Lock` hands out pointers into it and `Unlock` has nothing to copy.
//! Play and write cursors move in real time with the output (or the null
//! sink). Position notifications are raised by the audio service thread
//! (see `sound`), which signals the guest's events with `SetEvent`.
//! `IDirectSound3DBuffer` and `IDirectSound3DListener` are mixed in
//! software (see `spatial`). No property sets are offered: `IKsPropertySet`
//! (EAX) is refused with `E_NOINTERFACE`, which is how DirectSound answers
//! on a device without them.

mod buffer;
mod spatial;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use super::Process;
use super::abi::{Ctx, stdcall};
use super::com::{Guid, Interface, guid};
use super::sound::{self, SoundSystem};
use super::table::HostTable;
use crate::audio::PcmFormat;
use crate::mem::Fault;

const DLL: &str = "dsound";

pub const DS_OK: u32 = 0;
pub const DSERR_ALLOCATED: u32 = 0x8878_000A;
pub const DSERR_CONTROLUNAVAIL: u32 = 0x8878_001E;
pub const DSERR_INVALIDPARAM: u32 = 0x8007_0057;
pub const DSERR_INVALIDCALL: u32 = 0x8878_0032;
pub const DSERR_PRIORITYLEVELNEEDED: u32 = 0x8878_0046;
pub const DSERR_OUTOFMEMORY: u32 = 0x8007_000E;
pub const DSERR_BADFORMAT: u32 = 0x8878_0064;
pub const DSERR_NODRIVER: u32 = 0x8878_0078;
pub const DSERR_ALREADYINITIALIZED: u32 = 0x8878_0082;
pub const DSERR_NOAGGREGATION: u32 = 0x8004_0110;
pub const DSERR_NOINTERFACE: u32 = 0x8000_4002;
pub const DSERR_FXUNAVAILABLE: u32 = 0x8878_00B0;
pub const DSERR_OBJECTNOTFOUND: u32 = 0x8878_1161;

pub const DSSCL_NORMAL: u32 = 1;
pub const DSSCL_PRIORITY: u32 = 2;
pub const DSSCL_WRITEPRIMARY: u32 = 4;

pub const DSBCAPS_PRIMARYBUFFER: u32 = 0x1;
pub const DSBCAPS_STATIC: u32 = 0x2;
pub const DSBCAPS_LOCHARDWARE: u32 = 0x4;
pub const DSBCAPS_LOCSOFTWARE: u32 = 0x8;
pub const DSBCAPS_CTRL3D: u32 = 0x10;
pub const DSBCAPS_CTRLFREQUENCY: u32 = 0x20;
pub const DSBCAPS_CTRLPAN: u32 = 0x40;
pub const DSBCAPS_CTRLVOLUME: u32 = 0x80;
pub const DSBCAPS_CTRLPOSITIONNOTIFY: u32 = 0x100;
pub const DSBCAPS_CTRLFX: u32 = 0x200;
pub const DSBCAPS_STICKYFOCUS: u32 = 0x4000;
pub const DSBCAPS_GLOBALFOCUS: u32 = 0x8000;
pub const DSBCAPS_GETCURRENTPOSITION2: u32 = 0x1_0000;
pub const DSBCAPS_MUTE3DATMAXDISTANCE: u32 = 0x2_0000;
pub const DSBCAPS_LOCDEFER: u32 = 0x4_0000;

const DSCAPS_PRIMARYMONO: u32 = 0x1;
const DSCAPS_PRIMARYSTEREO: u32 = 0x2;
const DSCAPS_PRIMARY8BIT: u32 = 0x4;
const DSCAPS_PRIMARY16BIT: u32 = 0x8;
const DSCAPS_CONTINUOUSRATE: u32 = 0x10;
const DSCAPS_CERTIFIED: u32 = 0x40;
const DSCAPS_SECONDARYMONO: u32 = 0x100;
const DSCAPS_SECONDARYSTEREO: u32 = 0x200;
const DSCAPS_SECONDARY8BIT: u32 = 0x400;
const DSCAPS_SECONDARY16BIT: u32 = 0x800;

pub const DSBFREQUENCY_MIN: u32 = 100;
pub const DSBFREQUENCY_MAX: u32 = 200_000;
/// `sizeof(DSCAPS)`.
pub const DSCAPS_SIZE: u32 = 96;
const DSSPEAKER_STEREO: u32 = 4;
const DSSPEAKER_GEOMETRY_WIDE: u32 = 20;

pub const IID_IDIRECTSOUND: Guid = guid(0x279A_FA83, 0x4981, 0x11CE, [0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60]);
pub const IID_IDIRECTSOUND8: Guid = guid(0xC50A_7E93, 0xF395, 0x4834, [0x9E, 0xF6, 0x7F, 0xA9, 0x9D, 0xE5, 0x09, 0x66]);
pub const IID_IDIRECTSOUNDBUFFER: Guid = guid(0x279A_FA85, 0x4981, 0x11CE, [0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60]);
pub const IID_IDIRECTSOUNDBUFFER8: Guid = guid(0x6825_A449, 0x7524, 0x4D82, [0x92, 0x0F, 0x50, 0xE3, 0x6A, 0xB3, 0xAB, 0x1E]);
pub const IID_IDIRECTSOUND3DLISTENER: Guid = guid(0x279A_FA84, 0x4981, 0x11CE, [0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60]);
pub const IID_IDIRECTSOUND3DBUFFER: Guid = guid(0x279A_FA86, 0x4981, 0x11CE, [0xA5, 0x21, 0x00, 0x20, 0xAF, 0x0B, 0xE5, 0x60]);
pub const IID_IDIRECTSOUNDNOTIFY: Guid = guid(0xB021_0783, 0x89CD, 0x11D0, [0xAF, 0x08, 0x00, 0xA0, 0xC9, 0x25, 0xCD, 0x16]);
pub const IID_IKSPROPERTYSET: Guid = guid(0x31EF_AC30, 0x515C, 0x11D0, [0xA9, 0xAA, 0x00, 0xAA, 0x00, 0x61, 0xBE, 0x93]);
const DSDEVID_DEFAULT_PLAYBACK: Guid = guid(0xDEF0_0000, 0x9C6D, 0x47ED, [0xAA, 0xF1, 0x4D, 0xDA, 0x8F, 0x2B, 0x5C, 0x03]);
const DSDEVID_DEFAULT_VOICE_PLAYBACK: Guid = guid(0xDEF0_0002, 0x9C6D, 0x47ED, [0xAA, 0xF1, 0x4D, 0xDA, 0x8F, 0x2B, 0x5C, 0x03]);

pub static IDIRECTSOUND8: Interface = Interface {
    name: "IDirectSound8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "CreateSoundBuffer", "GetCaps", "DuplicateSoundBuffer",
        "SetCooperativeLevel", "Compact", "GetSpeakerConfig", "SetSpeakerConfig", "Initialize", "VerifyCertification",
    ],
    iids: &[IID_IDIRECTSOUND, IID_IDIRECTSOUND8],
};

pub static IDIRECTSOUNDBUFFER8: Interface = Interface {
    name: "IDirectSoundBuffer8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetCaps", "GetCurrentPosition", "GetFormat", "GetVolume", "GetPan",
        "GetFrequency", "GetStatus", "Initialize", "Lock", "Play", "SetCurrentPosition", "SetFormat", "SetVolume",
        "SetPan", "SetFrequency", "Stop", "Unlock", "Restore", "SetFX", "AcquireResources", "GetObjectInPath",
    ],
    iids: &[IID_IDIRECTSOUNDBUFFER, IID_IDIRECTSOUNDBUFFER8],
};

pub static IDIRECTSOUNDNOTIFY: Interface = Interface {
    name: "IDirectSoundNotify",
    dll: DLL,
    methods: &["QueryInterface", "AddRef", "Release", "SetNotificationPositions"],
    iids: &[IID_IDIRECTSOUNDNOTIFY],
};

pub static IDIRECTSOUND3DBUFFER: Interface = Interface {
    name: "IDirectSound3DBuffer",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetAllParameters", "GetConeAngles", "GetConeOrientation",
        "GetConeOutsideVolume", "GetMaxDistance", "GetMinDistance", "GetMode", "GetPosition", "GetVelocity",
        "SetAllParameters", "SetConeAngles", "SetConeOrientation", "SetConeOutsideVolume", "SetMaxDistance",
        "SetMinDistance", "SetMode", "SetPosition", "SetVelocity",
    ],
    iids: &[IID_IDIRECTSOUND3DBUFFER],
};

pub static IDIRECTSOUND3DLISTENER: Interface = Interface {
    name: "IDirectSound3DListener",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetAllParameters", "GetDistanceFactor", "GetDopplerFactor",
        "GetOrientation", "GetPosition", "GetRolloffFactor", "GetVelocity", "SetAllParameters", "SetDistanceFactor",
        "SetDopplerFactor", "SetOrientation", "SetPosition", "SetRolloffFactor", "SetVelocity",
        "CommitDeferredSettings",
    ],
    iids: &[IID_IDIRECTSOUND3DLISTENER],
};

pub fn register(t: &mut HostTable) {
    t.add(DLL, "DirectSoundCreate", stdcall!(direct_sound_create));
    t.add(DLL, "DirectSoundCreate8", stdcall!(direct_sound_create));
    let i = &IDIRECTSOUND8;
    i.register_unknown(t);
    i.register(t, "CreateSoundBuffer", stdcall!(create_sound_buffer));
    i.register(t, "GetCaps", stdcall!(get_caps));
    i.register(t, "DuplicateSoundBuffer", stdcall!(duplicate_sound_buffer));
    i.register(t, "SetCooperativeLevel", stdcall!(set_cooperative_level));
    i.register(t, "Compact", stdcall!(compact));
    i.register(t, "GetSpeakerConfig", stdcall!(get_speaker_config));
    i.register(t, "SetSpeakerConfig", stdcall!(set_speaker_config));
    i.register(t, "Initialize", stdcall!(initialize));
    i.register(t, "VerifyCertification", stdcall!(verify_certification));
    buffer::register(t);
    spatial::register(t);
}

/// Host state of an `IDirectSound8` object.
pub struct Device {
    system: Arc<SoundSystem>,
    process: Weak<Process>,
    cooperative_level: AtomicU32,
    primary: Mutex<PrimaryState>,
    spatial: Mutex<spatial::Scene>,
}

/// What the primary buffer stands for: the mix.
struct PrimaryState {
    format: PcmFormat,
    volume: i32,
    pan: i32,
    playing: bool,
}

impl Device {
    fn apply_master(&self, state: &PrimaryState) {
        self.system.engine.mixer.set_master_gain(volume_pan_gains(state.volume, state.pan));
    }
}

/// Linear gains of a DirectSound volume and pan (hundredths of a decibel).
pub fn volume_pan_gains(volume: i32, pan: i32) -> [f32; 2] {
    let left = volume - pan.max(0);
    let right = volume + pan.min(0);
    [db_gain(left), db_gain(right)]
}

/// Linear gain of an attenuation in hundredths of a decibel; -100 dB and
/// below is silence.
pub fn db_gain(hundredths: i32) -> f32 {
    if hundredths <= -10_000 { 0.0 } else { 10f32.powf(hundredths.min(0) as f32 / 2000.0) }
}

fn device(ctx: &Ctx, this: u32) -> Option<Arc<Device>> {
    ctx.process.com.get::<Device>(this)
}

fn direct_sound_create(ctx: &mut Ctx, device_guid: u32, out: u32, outer: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, 0)?;
    if outer != 0 {
        return Ok(DSERR_NOAGGREGATION);
    }
    if device_guid != 0 {
        let mut id = [0u8; 16];
        ctx.mem().read_into(device_guid, &mut id)?;
        if id != [0; 16] && id != DSDEVID_DEFAULT_PLAYBACK && id != DSDEVID_DEFAULT_VOICE_PLAYBACK {
            return Ok(DSERR_NODRIVER);
        }
    }
    let system = sound::system(ctx.process);
    let device = Arc::new(Device {
        system,
        process: Arc::downgrade(&ctx.process.arc()),
        cooperative_level: AtomicU32::new(0),
        primary: Mutex::new(PrimaryState { format: PcmFormat::new(22_050, 2, crate::audio::SampleKind::U8), volume: 0, pan: 0, playing: false }),
        spatial: Mutex::new(spatial::Scene::default()),
    });
    let Some(this) = ctx.process.com.create(ctx.process, &IDIRECTSOUND8, device) else { return Ok(DSERR_OUTOFMEMORY) };
    ctx.mem().write_u32(out, this)?;
    Ok(DS_OK)
}

fn create_sound_buffer(ctx: &mut Ctx, this: u32, desc: u32, out: u32, outer: u32) -> Result<u32, Fault> {
    let Some(device) = device(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if desc == 0 || out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, 0)?;
    if outer != 0 {
        return Ok(DSERR_NOAGGREGATION);
    }
    buffer::create(ctx, &device, desc, out)
}

fn get_caps(ctx: &mut Ctx, this: u32, caps: u32) -> Result<u32, Fault> {
    if device(ctx, this).is_none() || caps == 0 || ctx.mem().read_u32(caps)? != DSCAPS_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mut fields = [0u32; 24];
    fields[0] = DSCAPS_SIZE;
    fields[1] = DSCAPS_PRIMARYMONO
        | DSCAPS_PRIMARYSTEREO
        | DSCAPS_PRIMARY8BIT
        | DSCAPS_PRIMARY16BIT
        | DSCAPS_CONTINUOUSRATE
        | DSCAPS_CERTIFIED
        | DSCAPS_SECONDARYMONO
        | DSCAPS_SECONDARYSTEREO
        | DSCAPS_SECONDARY8BIT
        | DSCAPS_SECONDARY16BIT;
    fields[2] = DSBFREQUENCY_MIN;
    fields[3] = DSBFREQUENCY_MAX;
    fields[4] = 1;
    // Every buffer is mixed in software: no hardware voices or memory.
    for (i, value) in fields.iter().enumerate() {
        ctx.mem().write_u32(caps + 4 * i as u32, *value)?;
    }
    Ok(DS_OK)
}

fn duplicate_sound_buffer(ctx: &mut Ctx, this: u32, original: u32, out: u32) -> Result<u32, Fault> {
    let Some(device) = device(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if original == 0 || out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, 0)?;
    buffer::duplicate(ctx, &device, original, out)
}

fn set_cooperative_level(ctx: &mut Ctx, this: u32, _hwnd: u32, level: u32) -> u32 {
    let Some(device) = device(ctx, this) else { return DSERR_INVALIDPARAM };
    if !(DSSCL_NORMAL..=DSSCL_WRITEPRIMARY).contains(&level) {
        return DSERR_INVALIDPARAM;
    }
    device.cooperative_level.store(level, Ordering::Relaxed);
    DS_OK
}

fn compact(ctx: &mut Ctx, this: u32) -> u32 {
    if device(ctx, this).is_some() { DS_OK } else { DSERR_INVALIDPARAM }
}

fn get_speaker_config(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    if device(ctx, this).is_none() || out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, DSSPEAKER_STEREO | DSSPEAKER_GEOMETRY_WIDE << 16)?;
    Ok(DS_OK)
}

fn set_speaker_config(ctx: &mut Ctx, this: u32, _config: u32) -> u32 {
    if device(ctx, this).is_some() { DS_OK } else { DSERR_INVALIDPARAM }
}

/// Objects from `DirectSoundCreate` are initialized already.
fn initialize(ctx: &mut Ctx, this: u32, _guid: u32) -> u32 {
    if device(ctx, this).is_some() { DSERR_ALREADYINITIALIZED } else { DSERR_INVALIDPARAM }
}

/// Reports the driver as certified (`DS_CERTIFIED`).
fn verify_certification(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    if device(ctx, this).is_none() || out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, 0)?;
    Ok(DS_OK)
}
