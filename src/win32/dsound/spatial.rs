//! DirectSound 3D: `IDirectSound3DBuffer` and `IDirectSound3DListener`,
//! rendered in software as per-channel gains and a pitch ratio.
//!
//! Distance attenuation follows DirectSound's rolloff model, gain =
//! min / (min + rolloff * (distance - min)) with the distance clamped to
//! [min, max]; sound cones interpolate the outside volume in decibels
//! between the inside and outside angles; panning is constant-power from
//! the source's direction relative to the listener's orientation
//! (left-handed: x right, y up, z forward); Doppler shifts the pitch by the
//! source's and listener's speeds along the line between them. Settings
//! made with `DS3D_DEFERRED` wait for `CommitDeferredSettings`.

use std::f32::consts::{FRAC_PI_4, SQRT_2};
use std::sync::{Arc, Weak};

use super::buffer::Secondary;
use super::*;
use crate::win32::com::{E_NOINTERFACE, IID_IUNKNOWN, S_OK};

pub const DS3DMODE_NORMAL: u32 = 0;
pub const DS3DMODE_HEADRELATIVE: u32 = 1;
pub const DS3DMODE_DISABLE: u32 = 2;
pub const DS3D_DEFERRED: u32 = 1;
/// `sizeof(DS3DBUFFER)` and `sizeof(DS3DLISTENER)`.
pub const DS3DBUFFER_SIZE: u32 = 64;
pub const DS3DLISTENER_SIZE: u32 = 64;
const SPEED_OF_SOUND: f32 = 343.3;
const DS3D_MAXDOPPLERFACTOR: f32 = 10.0;
const DS3D_MAXROLLOFFFACTOR: f32 = 10.0;

pub fn register(t: &mut HostTable) {
    let b = &IDIRECTSOUND3DBUFFER;
    b.register(t, "QueryInterface", stdcall!(buffer_query_interface));
    b.register(t, "AddRef", stdcall!(crate::win32::com::add_ref));
    b.register(t, "Release", stdcall!(crate::win32::com::release));
    b.register(t, "GetAllParameters", stdcall!(buffer_get_all));
    b.register(t, "GetConeAngles", stdcall!(get_cone_angles));
    b.register(t, "GetConeOrientation", stdcall!(get_cone_orientation));
    b.register(t, "GetConeOutsideVolume", stdcall!(get_cone_outside_volume));
    b.register(t, "GetMaxDistance", stdcall!(get_max_distance));
    b.register(t, "GetMinDistance", stdcall!(get_min_distance));
    b.register(t, "GetMode", stdcall!(get_mode));
    b.register(t, "GetPosition", stdcall!(buffer_get_position));
    b.register(t, "GetVelocity", stdcall!(buffer_get_velocity));
    b.register(t, "SetAllParameters", stdcall!(buffer_set_all));
    b.register(t, "SetConeAngles", stdcall!(set_cone_angles));
    b.register(t, "SetConeOrientation", stdcall!(set_cone_orientation));
    b.register(t, "SetConeOutsideVolume", stdcall!(set_cone_outside_volume));
    b.register(t, "SetMaxDistance", stdcall!(set_max_distance));
    b.register(t, "SetMinDistance", stdcall!(set_min_distance));
    b.register(t, "SetMode", stdcall!(set_mode));
    b.register(t, "SetPosition", stdcall!(buffer_set_position));
    b.register(t, "SetVelocity", stdcall!(buffer_set_velocity));
    let l = &IDIRECTSOUND3DLISTENER;
    l.register(t, "QueryInterface", stdcall!(listener_query_interface));
    l.register(t, "AddRef", stdcall!(crate::win32::com::add_ref));
    l.register(t, "Release", stdcall!(crate::win32::com::release));
    l.register(t, "GetAllParameters", stdcall!(listener_get_all));
    l.register(t, "GetDistanceFactor", stdcall!(get_distance_factor));
    l.register(t, "GetDopplerFactor", stdcall!(get_doppler_factor));
    l.register(t, "GetOrientation", stdcall!(get_orientation));
    l.register(t, "GetPosition", stdcall!(listener_get_position));
    l.register(t, "GetRolloffFactor", stdcall!(get_rolloff_factor));
    l.register(t, "GetVelocity", stdcall!(listener_get_velocity));
    l.register(t, "SetAllParameters", stdcall!(listener_set_all));
    l.register(t, "SetDistanceFactor", stdcall!(set_distance_factor));
    l.register(t, "SetDopplerFactor", stdcall!(set_doppler_factor));
    l.register(t, "SetOrientation", stdcall!(set_orientation));
    l.register(t, "SetPosition", stdcall!(listener_set_position));
    l.register(t, "SetRolloffFactor", stdcall!(set_rolloff_factor));
    l.register(t, "SetVelocity", stdcall!(listener_set_velocity));
    l.register(t, "CommitDeferredSettings", stdcall!(commit_deferred_settings));
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Vec3 { x, y, z }
    }

    fn sub(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }

    fn scale(self, k: f32) -> Vec3 {
        Vec3::new(self.x * k, self.y * k, self.z * k)
    }

    fn dot(self, o: Vec3) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }

    fn cross(self, o: Vec3) -> Vec3 {
        Vec3::new(self.y * o.z - self.z * o.y, self.z * o.x - self.x * o.z, self.x * o.y - self.y * o.x)
    }

    fn len(self) -> f32 {
        self.dot(self).sqrt()
    }

    fn normalized_or(self, fallback: Vec3) -> Vec3 {
        let len = self.len();
        if len > 1e-9 { self.scale(1.0 / len) } else { fallback }
    }

    fn read(mem: &crate::mem::GuestMemory, addr: u32) -> Result<Vec3, Fault> {
        let f = |o: u32| mem.read_u32(addr + o).map(f32::from_bits);
        Ok(Vec3::new(f(0)?, f(4)?, f(8)?))
    }

    fn write(self, mem: &crate::mem::GuestMemory, addr: u32) -> Result<(), Fault> {
        mem.write_u32(addr, self.x.to_bits())?;
        mem.write_u32(addr + 4, self.y.to_bits())?;
        mem.write_u32(addr + 8, self.z.to_bits())
    }
}

/// Settings of a 3D source (`DS3DBUFFER`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceParams {
    pub position: Vec3,
    pub velocity: Vec3,
    pub inside_cone: u32,
    pub outside_cone: u32,
    pub cone_orientation: Vec3,
    pub cone_outside_volume: i32,
    pub min_distance: f32,
    pub max_distance: f32,
    pub mode: u32,
}

impl Default for SourceParams {
    fn default() -> Self {
        SourceParams {
            position: Vec3::default(),
            velocity: Vec3::default(),
            inside_cone: 360,
            outside_cone: 360,
            cone_orientation: Vec3::new(0.0, 0.0, 1.0),
            cone_outside_volume: 0,
            min_distance: 1.0,
            max_distance: 1_000_000_000.0,
            mode: DS3DMODE_NORMAL,
        }
    }
}

/// Settings of the listener (`DS3DLISTENER`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListenerParams {
    pub position: Vec3,
    pub velocity: Vec3,
    pub front: Vec3,
    pub top: Vec3,
    pub distance_factor: f32,
    pub rolloff_factor: f32,
    pub doppler_factor: f32,
}

impl Default for ListenerParams {
    fn default() -> Self {
        ListenerParams {
            position: Vec3::default(),
            velocity: Vec3::default(),
            front: Vec3::new(0.0, 0.0, 1.0),
            top: Vec3::new(0.0, 1.0, 0.0),
            distance_factor: 1.0,
            rolloff_factor: 1.0,
            doppler_factor: 1.0,
        }
    }
}

/// A source's applied settings and those waiting for a commit.
#[derive(Clone, Debug, Default)]
pub struct Source {
    pub current: SourceParams,
    pub deferred: Option<SourceParams>,
}

/// The listener of a device and the 3D buffers it hears.
#[derive(Default)]
pub struct Scene {
    current: ListenerParams,
    deferred: Option<ListenerParams>,
    pub buffers: Vec<Weak<Secondary>>,
}

impl Scene {
    pub fn listener(&self) -> ListenerParams {
        self.current
    }
}

/// What 3D processing does to a voice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Effect {
    pub gains: [f32; 2],
    pub pitch: f32,
}

pub fn render(src: &SourceParams, listener: &ListenerParams, mute_at_max: bool) -> Effect {
    if src.mode == DS3DMODE_DISABLE {
        return Effect { gains: [1.0; 2], pitch: 1.0 };
    }
    let front = listener.front.normalized_or(Vec3::new(0.0, 0.0, 1.0));
    let up = listener.top.sub(front.scale(listener.top.dot(front))).normalized_or(Vec3::new(0.0, 1.0, 0.0));
    let right = up.cross(front);
    // Source position in listener space, and the direction from the
    // source to the listener in the space the cone and velocities use.
    let (rel, to_listener) = if src.mode == DS3DMODE_HEADRELATIVE {
        (src.position, src.position.scale(-1.0))
    } else {
        let d = src.position.sub(listener.position);
        (Vec3::new(d.dot(right), d.dot(up), d.dot(front)), d.scale(-1.0))
    };
    let distance = rel.len();

    let min = src.min_distance.max(1e-6);
    let max = src.max_distance.max(min);
    let mut gain = if listener.rolloff_factor <= 0.0 {
        1.0
    } else {
        min / (min + listener.rolloff_factor * (distance.clamp(min, max) - min))
    };
    if mute_at_max && distance > max {
        gain = 0.0;
    }
    if (src.inside_cone < 360 || src.outside_cone < 360) && distance > 1e-6 {
        let axis = src.cone_orientation.normalized_or(Vec3::new(0.0, 0.0, 1.0));
        let cos = axis.dot(to_listener.scale(1.0 / distance)).clamp(-1.0, 1.0);
        let angle = 2.0 * cos.acos().to_degrees();
        let (inside, outside) = (src.inside_cone as f32, src.outside_cone as f32);
        let db = if angle <= inside {
            0.0
        } else if angle >= outside {
            src.cone_outside_volume as f32
        } else {
            src.cone_outside_volume as f32 * (angle - inside) / (outside - inside)
        };
        gain *= db_gain(db as i32);
    }

    let pan = if distance > 1e-6 { (rel.x / distance).clamp(-1.0, 1.0) } else { 0.0 };
    let theta = (pan + 1.0) * FRAC_PI_4;
    let gains = [gain * (SQRT_2 * theta.cos()).min(1.0), gain * (SQRT_2 * theta.sin()).min(1.0)];

    let pitch = if listener.doppler_factor > 0.0 && distance > 1e-6 {
        let dir = to_listener.normalized_or(Vec3::default());
        let scale = listener.distance_factor * listener.doppler_factor;
        let source_speed = src.velocity.dot(dir) * scale;
        let listener_speed = if src.mode == DS3DMODE_HEADRELATIVE { 0.0 } else { listener.velocity.dot(dir) * scale };
        ((SPEED_OF_SOUND - listener_speed) / (SPEED_OF_SOUND - source_speed).max(1.0)).clamp(0.25, 4.0)
    } else {
        1.0
    };
    Effect { gains, pitch }
}

/// Host state of an `IDirectSound3DBuffer` object.
pub struct Buffer3DCom(pub Arc<Secondary>);

/// Host state of an `IDirectSound3DListener` object.
pub struct ListenerCom(pub Arc<Device>);

fn source_of(ctx: &Ctx, this: u32) -> Option<Arc<Secondary>> {
    Some(ctx.process.com.get::<Buffer3DCom>(this)?.0.clone())
}

fn device_of(ctx: &Ctx, this: u32) -> Option<Arc<Device>> {
    Some(ctx.process.com.get::<ListenerCom>(this)?.0.clone())
}

/// The latest settings of a source, deferred ones included.
fn read_source(ctx: &Ctx, this: u32) -> Option<SourceParams> {
    let s = source_of(ctx, this)?;
    let p = s.params.lock().unwrap();
    let source = p.spatial.as_ref()?;
    Some(source.deferred.unwrap_or(source.current))
}

/// Changes a source's settings now or at the next commit. `edit` returns
/// false for invalid values.
fn edit_source(ctx: &Ctx, this: u32, apply: u32, edit: impl Fn(&mut SourceParams) -> bool) -> u32 {
    let Some(s) = source_of(ctx, this) else { return DSERR_INVALIDPARAM };
    {
        let mut p = s.params.lock().unwrap();
        let Some(source) = p.spatial.as_mut() else { return DSERR_INVALIDPARAM };
        let mut probe = source.deferred.unwrap_or(source.current);
        if !edit(&mut probe) {
            return DSERR_INVALIDPARAM;
        }
        if apply == DS3D_DEFERRED {
            source.deferred = Some(probe);
        } else {
            edit(&mut source.current);
            if let Some(deferred) = source.deferred.as_mut() {
                edit(deferred);
            }
        }
    }
    if apply != DS3D_DEFERRED {
        s.apply();
    }
    DS_OK
}

fn read_listener(ctx: &Ctx, this: u32) -> Option<ListenerParams> {
    let device = device_of(ctx, this)?;
    let scene = device.spatial.lock().unwrap();
    Some(scene.deferred.unwrap_or(scene.current))
}

/// Recomputes every 3D buffer of `device`.
fn apply_scene(device: &Device) {
    let buffers: Vec<Arc<Secondary>> = {
        let mut scene = device.spatial.lock().unwrap();
        scene.buffers.retain(|b| b.strong_count() > 0);
        scene.buffers.iter().filter_map(Weak::upgrade).collect()
    };
    for buffer in buffers {
        buffer.apply();
    }
}

fn edit_listener(ctx: &Ctx, this: u32, apply: u32, edit: impl Fn(&mut ListenerParams) -> bool) -> u32 {
    let Some(device) = device_of(ctx, this) else { return DSERR_INVALIDPARAM };
    {
        let mut scene = device.spatial.lock().unwrap();
        let mut probe = scene.deferred.unwrap_or(scene.current);
        if !edit(&mut probe) {
            return DSERR_INVALIDPARAM;
        }
        if apply == DS3D_DEFERRED {
            scene.deferred = Some(probe);
        } else {
            edit(&mut scene.current);
            if let Some(deferred) = scene.deferred.as_mut() {
                edit(deferred);
            }
        }
    }
    if apply != DS3D_DEFERRED {
        apply_scene(&device);
    }
    DS_OK
}

fn query(ctx: &mut Ctx, this: u32, riid: u32, out: u32, own: Guid, live: bool) -> Result<u32, Fault> {
    if out == 0 || !live {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mut iid = [0u8; 16];
    ctx.mem().read_into(riid, &mut iid)?;
    if iid == IID_IUNKNOWN || iid == own {
        ctx.process.com.add_ref(this);
        ctx.mem().write_u32(out, this)?;
        return Ok(S_OK);
    }
    ctx.mem().write_u32(out, 0)?;
    Ok(E_NOINTERFACE)
}

fn buffer_query_interface(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    let live = source_of(ctx, this).is_some();
    query(ctx, this, riid, out, IID_IDIRECTSOUND3DBUFFER, live)
}

fn listener_query_interface(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    let live = device_of(ctx, this).is_some();
    query(ctx, this, riid, out, IID_IDIRECTSOUND3DLISTENER, live)
}

// ------------------------------------------------------------ 3D buffer

fn buffer_get_all(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 || ctx.mem().read_u32(out)? != DS3DBUFFER_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mem = ctx.mem();
    p.position.write(mem, out + 4)?;
    p.velocity.write(mem, out + 16)?;
    mem.write_u32(out + 28, p.inside_cone)?;
    mem.write_u32(out + 32, p.outside_cone)?;
    p.cone_orientation.write(mem, out + 36)?;
    mem.write_u32(out + 48, p.cone_outside_volume as u32)?;
    mem.write_u32(out + 52, p.min_distance.to_bits())?;
    mem.write_u32(out + 56, p.max_distance.to_bits())?;
    mem.write_u32(out + 60, p.mode)?;
    Ok(DS_OK)
}

fn buffer_set_all(ctx: &mut Ctx, this: u32, params: u32, apply: u32) -> Result<u32, Fault> {
    if params == 0 || ctx.mem().read_u32(params)? != DS3DBUFFER_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mem = ctx.mem();
    let p = SourceParams {
        position: Vec3::read(mem, params + 4)?,
        velocity: Vec3::read(mem, params + 16)?,
        inside_cone: mem.read_u32(params + 28)?,
        outside_cone: mem.read_u32(params + 32)?,
        cone_orientation: Vec3::read(mem, params + 36)?,
        cone_outside_volume: mem.read_u32(params + 48)? as i32,
        min_distance: f32::from_bits(mem.read_u32(params + 52)?),
        max_distance: f32::from_bits(mem.read_u32(params + 56)?),
        mode: mem.read_u32(params + 60)?,
    };
    let valid = valid_cone(p.inside_cone, p.outside_cone) && p.mode <= DS3DMODE_DISABLE && p.min_distance > 0.0 && p.max_distance > 0.0;
    Ok(edit_source(ctx, this, apply, |s| {
        *s = p;
        valid
    }))
}

fn valid_cone(inside: u32, outside: u32) -> bool {
    inside <= 360 && outside <= 360 && inside <= outside
}

fn get_cone_angles(ctx: &mut Ctx, this: u32, inside: u32, outside: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if inside != 0 {
        ctx.mem().write_u32(inside, p.inside_cone)?;
    }
    if outside != 0 {
        ctx.mem().write_u32(outside, p.outside_cone)?;
    }
    Ok(DS_OK)
}

fn get_cone_orientation(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    p.cone_orientation.write(ctx.mem(), out)?;
    Ok(DS_OK)
}

fn get_cone_outside_volume(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, p.cone_outside_volume as u32)?;
    Ok(DS_OK)
}

fn write_source_f32(ctx: &mut Ctx, this: u32, out: u32, field: fn(&SourceParams) -> f32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, field(&p).to_bits())?;
    Ok(DS_OK)
}

fn get_max_distance(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    write_source_f32(ctx, this, out, |p| p.max_distance)
}

fn get_min_distance(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    write_source_f32(ctx, this, out, |p| p.min_distance)
}

fn get_mode(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, p.mode)?;
    Ok(DS_OK)
}

fn buffer_get_position(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    p.position.write(ctx.mem(), out)?;
    Ok(DS_OK)
}

fn buffer_get_velocity(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(p) = read_source(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    p.velocity.write(ctx.mem(), out)?;
    Ok(DS_OK)
}

fn set_cone_angles(ctx: &mut Ctx, this: u32, inside: u32, outside: u32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.inside_cone = inside;
        p.outside_cone = outside;
        valid_cone(inside, outside)
    })
}

fn set_cone_orientation(ctx: &mut Ctx, this: u32, x: f32, y: f32, z: f32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.cone_orientation = Vec3::new(x, y, z);
        true
    })
}

fn set_cone_outside_volume(ctx: &mut Ctx, this: u32, volume: i32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.cone_outside_volume = volume;
        (-10_000..=0).contains(&volume)
    })
}

fn set_max_distance(ctx: &mut Ctx, this: u32, distance: f32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.max_distance = distance;
        distance > 0.0
    })
}

fn set_min_distance(ctx: &mut Ctx, this: u32, distance: f32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.min_distance = distance;
        distance > 0.0
    })
}

fn set_mode(ctx: &mut Ctx, this: u32, mode: u32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.mode = mode;
        mode <= DS3DMODE_DISABLE
    })
}

fn buffer_set_position(ctx: &mut Ctx, this: u32, x: f32, y: f32, z: f32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.position = Vec3::new(x, y, z);
        true
    })
}

fn buffer_set_velocity(ctx: &mut Ctx, this: u32, x: f32, y: f32, z: f32, apply: u32) -> u32 {
    edit_source(ctx, this, apply, |p| {
        p.velocity = Vec3::new(x, y, z);
        true
    })
}

// ------------------------------------------------------------- listener

fn listener_get_all(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(l) = read_listener(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 || ctx.mem().read_u32(out)? != DS3DLISTENER_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mem = ctx.mem();
    l.position.write(mem, out + 4)?;
    l.velocity.write(mem, out + 16)?;
    l.front.write(mem, out + 28)?;
    l.top.write(mem, out + 40)?;
    mem.write_u32(out + 52, l.distance_factor.to_bits())?;
    mem.write_u32(out + 56, l.rolloff_factor.to_bits())?;
    mem.write_u32(out + 60, l.doppler_factor.to_bits())?;
    Ok(DS_OK)
}

fn valid_factors(l: &ListenerParams) -> bool {
    l.distance_factor > 0.0
        && (0.0..=DS3D_MAXROLLOFFFACTOR).contains(&l.rolloff_factor)
        && (0.0..=DS3D_MAXDOPPLERFACTOR).contains(&l.doppler_factor)
}

fn listener_set_all(ctx: &mut Ctx, this: u32, params: u32, apply: u32) -> Result<u32, Fault> {
    if params == 0 || ctx.mem().read_u32(params)? != DS3DLISTENER_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let mem = ctx.mem();
    let l = ListenerParams {
        position: Vec3::read(mem, params + 4)?,
        velocity: Vec3::read(mem, params + 16)?,
        front: Vec3::read(mem, params + 28)?,
        top: Vec3::read(mem, params + 40)?,
        distance_factor: f32::from_bits(mem.read_u32(params + 52)?),
        rolloff_factor: f32::from_bits(mem.read_u32(params + 56)?),
        doppler_factor: f32::from_bits(mem.read_u32(params + 60)?),
    };
    let valid = valid_factors(&l);
    Ok(edit_listener(ctx, this, apply, |p| {
        *p = l;
        valid
    }))
}

fn write_listener_f32(ctx: &mut Ctx, this: u32, out: u32, field: fn(&ListenerParams) -> f32) -> Result<u32, Fault> {
    let Some(l) = read_listener(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem().write_u32(out, field(&l).to_bits())?;
    Ok(DS_OK)
}

fn get_distance_factor(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    write_listener_f32(ctx, this, out, |l| l.distance_factor)
}

fn get_doppler_factor(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    write_listener_f32(ctx, this, out, |l| l.doppler_factor)
}

fn get_rolloff_factor(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    write_listener_f32(ctx, this, out, |l| l.rolloff_factor)
}

fn get_orientation(ctx: &mut Ctx, this: u32, front: u32, top: u32) -> Result<u32, Fault> {
    let Some(l) = read_listener(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if front == 0 || top == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    l.front.write(ctx.mem(), front)?;
    l.top.write(ctx.mem(), top)?;
    Ok(DS_OK)
}

fn listener_get_position(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(l) = read_listener(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    l.position.write(ctx.mem(), out)?;
    Ok(DS_OK)
}

fn listener_get_velocity(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(l) = read_listener(ctx, this) else { return Ok(DSERR_INVALIDPARAM) };
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    l.velocity.write(ctx.mem(), out)?;
    Ok(DS_OK)
}

fn set_distance_factor(ctx: &mut Ctx, this: u32, factor: f32, apply: u32) -> u32 {
    edit_listener(ctx, this, apply, |l| {
        l.distance_factor = factor;
        valid_factors(l)
    })
}

fn set_doppler_factor(ctx: &mut Ctx, this: u32, factor: f32, apply: u32) -> u32 {
    edit_listener(ctx, this, apply, |l| {
        l.doppler_factor = factor;
        valid_factors(l)
    })
}

fn set_rolloff_factor(ctx: &mut Ctx, this: u32, factor: f32, apply: u32) -> u32 {
    edit_listener(ctx, this, apply, |l| {
        l.rolloff_factor = factor;
        valid_factors(l)
    })
}

#[allow(clippy::too_many_arguments)]
fn set_orientation(ctx: &mut Ctx, this: u32, fx: f32, fy: f32, fz: f32, tx: f32, ty: f32, tz: f32, apply: u32) -> u32 {
    edit_listener(ctx, this, apply, |l| {
        l.front = Vec3::new(fx, fy, fz);
        l.top = Vec3::new(tx, ty, tz);
        true
    })
}

fn listener_set_position(ctx: &mut Ctx, this: u32, x: f32, y: f32, z: f32, apply: u32) -> u32 {
    edit_listener(ctx, this, apply, |l| {
        l.position = Vec3::new(x, y, z);
        true
    })
}

fn listener_set_velocity(ctx: &mut Ctx, this: u32, x: f32, y: f32, z: f32, apply: u32) -> u32 {
    edit_listener(ctx, this, apply, |l| {
        l.velocity = Vec3::new(x, y, z);
        true
    })
}

/// Applies the deferred settings of the listener and of every 3D buffer
/// of the device.
fn commit_deferred_settings(ctx: &mut Ctx, this: u32) -> u32 {
    let Some(device) = device_of(ctx, this) else { return DSERR_INVALIDPARAM };
    let buffers: Vec<Arc<Secondary>> = {
        let mut scene = device.spatial.lock().unwrap();
        if let Some(l) = scene.deferred.take() {
            scene.current = l;
        }
        scene.buffers.retain(|b| b.strong_count() > 0);
        scene.buffers.iter().filter_map(Weak::upgrade).collect()
    };
    for buffer in &buffers {
        let mut p = buffer.params.lock().unwrap();
        if let Some(source) = p.spatial.as_mut()
            && let Some(deferred) = source.deferred.take()
        {
            source.current = deferred;
        }
    }
    for buffer in buffers {
        buffer.apply();
    }
    DS_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn distance_rolloff_and_clamping() {
        let listener = ListenerParams::default();
        let mut src = SourceParams { position: Vec3::new(0.0, 0.0, 4.0), min_distance: 1.0, max_distance: 8.0, ..Default::default() };
        let e = render(&src, &listener, false);
        assert!(close(e.gains[0], 0.25) && close(e.gains[1], 0.25), "{e:?}");
        src.position.z = 100.0;
        assert!(close(render(&src, &listener, false).gains[0], 0.125), "clamped at max distance");
        assert_eq!(render(&src, &listener, true).gains, [0.0, 0.0], "muted past max distance");
        let half_rolloff = ListenerParams { rolloff_factor: 0.5, ..listener };
        src.position.z = 3.0;
        assert!(close(render(&src, &half_rolloff, false).gains[0], 0.5));
        src.mode = DS3DMODE_DISABLE;
        assert_eq!(render(&src, &listener, false).gains, [1.0, 1.0]);
    }

    #[test]
    fn panning_follows_the_listener_orientation() {
        let mut listener = ListenerParams::default();
        let src = SourceParams { position: Vec3::new(1.0, 0.0, 0.0), ..Default::default() };
        let e = render(&src, &listener, false);
        assert!(close(e.gains[0], 0.0) && close(e.gains[1], 1.0), "to the right: {e:?}");
        // Turned to face +x, the source is straight ahead.
        listener.front = Vec3::new(1.0, 0.0, 0.0);
        let e = render(&src, &listener, false);
        assert!(close(e.gains[0], 1.0) && close(e.gains[1], 1.0), "ahead: {e:?}");
        // Facing -z, +x is on the left.
        listener.front = Vec3::new(0.0, 0.0, -1.0);
        let e = render(&src, &listener, false);
        assert!(close(e.gains[0], 1.0) && close(e.gains[1], 0.0), "to the left: {e:?}");
        let head = SourceParams { position: Vec3::new(-2.0, 0.0, 0.0), mode: DS3DMODE_HEADRELATIVE, ..Default::default() };
        let e = render(&head, &listener, false);
        assert!(close(e.gains[0], 0.5) && close(e.gains[1], 0.0), "head-relative left: {e:?}");
    }

    #[test]
    fn cones_and_doppler() {
        let listener = ListenerParams::default();
        // The source at z=1 points away from the listener at the origin.
        let mut src = SourceParams {
            position: Vec3::new(0.0, 0.0, 1.0),
            inside_cone: 90,
            outside_cone: 180,
            cone_orientation: Vec3::new(0.0, 0.0, 1.0),
            cone_outside_volume: -2000,
            ..Default::default()
        };
        assert!(close(render(&src, &listener, false).gains[0], 0.1), "outside the cone: -20 dB");
        src.cone_orientation = Vec3::new(0.0, 0.0, -1.0);
        assert!(close(render(&src, &listener, false).gains[0], 1.0), "inside the cone");
        // 67.5 degrees off the axis: a 135-degree cone, halfway from 90 to 180.
        src.cone_orientation = Vec3::new(0.0, 0.923_88, -0.382_68);
        assert!(close(render(&src, &listener, false).gains[0], db_gain(-1000)), "halfway between the cone angles");

        let approaching = SourceParams { position: Vec3::new(0.0, 0.0, 10.0), velocity: Vec3::new(0.0, 0.0, -34.33), ..Default::default() };
        assert!(close(render(&approaching, &listener, false).pitch, 343.3 / (343.3 - 34.33)));
        let no_doppler = ListenerParams { doppler_factor: 0.0, ..listener };
        assert_eq!(render(&approaching, &no_doppler, false).pitch, 1.0);
    }
}
