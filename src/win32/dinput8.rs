//! DINPUT8: `DirectInput8Create`, `IDirectInput8A` and
//! `IDirectInputDevice8A` for the system keyboard and mouse. No joystick
//! is ever enumerated.
//!
//! Devices get their input from the host event pump (`user32::input`):
//! key presses as `DIK_*` codes, raw mouse motion (unaffected by the
//! cursor, so mouse-look keeps working while the cursor is captured),
//! buttons and the wheel.

use std::collections::{HashMap, VecDeque};

use std::sync::Arc;

use super::abi::{Ctx, stdcall};
use super::com::{self, Guid, Interface, guid, read_guid};
use super::guest_call::CallConv;
use super::kernel32::{Enc, write_u32s};
use super::table::{HostFn, HostTable};
use super::user32;
use crate::mem::Fault;

pub static IDIRECTINPUT8: Interface = Interface {
    dll: "dinput8",
    name: "IDirectInput8A",
    iids: &[IID_IDIRECTINPUT8A, IID_IDIRECTINPUT8W],
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "CreateDevice",
        "EnumDevices",
        "GetDeviceStatus",
        "RunControlPanel",
        "Initialize",
        "FindDevice",
        "EnumDevicesBySemantics",
        "ConfigureDevices",
    ],
};

pub static IDIRECTINPUTDEVICE8: Interface = Interface {
    dll: "dinput8",
    name: "IDirectInputDevice8A",
    iids: &[IID_IDIRECTINPUTDEVICE8A],
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetCapabilities",
        "EnumObjects",
        "GetProperty",
        "SetProperty",
        "Acquire",
        "Unacquire",
        "GetDeviceState",
        "GetDeviceData",
        "SetDataFormat",
        "SetEventNotification",
        "SetCooperativeLevel",
        "GetObjectInfo",
        "GetDeviceInfo",
        "RunControlPanel",
        "Initialize",
        "CreateEffect",
        "EnumEffects",
        "GetEffectInfo",
        "GetForceFeedbackState",
        "SendForceFeedbackCommand",
        "EnumCreatedEffectObjects",
        "Escape",
        "Poll",
        "SendDeviceData",
        "EnumEffectsInFile",
        "WriteEffectToFile",
        "BuildActionMap",
        "SetActionMap",
        "GetImageInfo",
    ],
};

/// Registers one implementation per method of `interface`, in vtable
/// order.
fn register_methods(t: &mut HostTable, interface: &Interface, impls: &[HostFn]) {
    assert_eq!(interface.methods.len(), impls.len(), "{}: one implementation per method", interface.name);
    for (method, f) in interface.methods.iter().zip(impls) {
        interface.register(t, method, *f);
    }
}

pub fn register(t: &mut HostTable) {
    t.add("dinput8", "DirectInput8Create", stdcall!(direct_input8_create));
    register_methods(
        t,
        &IDIRECTINPUT8,
        &[
            stdcall!(com::query_interface),
            stdcall!(com::add_ref),
            stdcall!(com::release),
            stdcall!(create_device),
            stdcall!(enum_devices),
            stdcall!(get_device_status),
            stdcall!(run_control_panel),
            stdcall!(initialize),
            stdcall!(find_device),
            stdcall!(enum_devices_by_semantics),
            stdcall!(configure_devices),
        ],
    );
    register_methods(
        t,
        &IDIRECTINPUTDEVICE8,
        &[
            stdcall!(com::query_interface),
            stdcall!(com::add_ref),
            stdcall!(device_release),
            stdcall!(get_capabilities),
            stdcall!(enum_objects),
            stdcall!(get_property),
            stdcall!(set_property),
            stdcall!(acquire),
            stdcall!(unacquire),
            stdcall!(get_device_state),
            stdcall!(get_device_data),
            stdcall!(set_data_format),
            stdcall!(set_event_notification),
            stdcall!(set_cooperative_level),
            stdcall!(get_object_info),
            stdcall!(get_device_info),
            stdcall!(device_run_control_panel),
            stdcall!(device_initialize),
            stdcall!(not_implemented4),
            stdcall!(enum_effects),
            stdcall!(not_implemented2),
            stdcall!(not_implemented1),
            stdcall!(not_implemented1),
            stdcall!(enum_effects),
            stdcall!(not_implemented1),
            stdcall!(poll),
            stdcall!(not_implemented4),
            stdcall!(not_implemented4),
            stdcall!(not_implemented4),
            stdcall!(not_implemented3),
            stdcall!(not_implemented3),
            stdcall!(not_implemented1),
        ],
    );
}

pub const DI_OK: u32 = 0;
pub const DI_NOEFFECT: u32 = 1;
pub const DI_BUFFEROVERFLOW: u32 = 1;
pub const DIERR_INVALIDPARAM: u32 = 0x8007_0057;
pub const DIERR_NOTACQUIRED: u32 = 0x8007_000C;
pub const DIERR_INPUTLOST: u32 = 0x8007_001E;
pub const DIERR_ACQUIRED: u32 = 0x8007_00AA;
pub const DIERR_OTHERAPPHASPRIO: u32 = 0x8007_0005;
pub const DIERR_NOTBUFFERED: u32 = 0x8004_0207;
pub const DIERR_DEVICENOTREG: u32 = 0x8004_0154;
pub const DIERR_UNSUPPORTED: u32 = com::E_NOTIMPL;

pub const IID_IDIRECTINPUT8A: Guid = guid(0xBF79_8030, 0x483A, 0x4DA2, [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00]);
pub const IID_IDIRECTINPUT8W: Guid = guid(0xBF79_8031, 0x483A, 0x4DA2, [0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00]);
pub const IID_IDIRECTINPUTDEVICE8A: Guid = guid(0x54D4_1080, 0xDC15, 0x4833, [0xA4, 0x1B, 0x74, 0x8F, 0x73, 0xA3, 0x81, 0x79]);
pub const GUID_SYSMOUSE: Guid = guid(0x6F1D_2B60, 0xD5A0, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]);
pub const GUID_SYSKEYBOARD: Guid = guid(0x6F1D_2B61, 0xD5A0, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]);
const AXIS_GUIDS: [Guid; 3] = [
    guid(0xA36D_02E0, 0xC9F3, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]),
    guid(0xA36D_02E1, 0xC9F3, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]),
    guid(0xA36D_02E2, 0xC9F3, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]),
];
const GUID_BUTTON: Guid = guid(0xA36D_02F0, 0xC9F3, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]);
const GUID_KEY: Guid = guid(0x5572_8220, 0xD33C, 0x11CF, [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00]);

const DIDFT_AXIS: u32 = 0x0000_0003;
const DIDFT_BUTTON: u32 = 0x0000_000C;
const DIDFT_ANYINSTANCE: u32 = 0x00FF_FF00;
const DISCL_FOREGROUND: u32 = 0x0000_0004;
const DIGDD_PEEK: u32 = 0x0000_0001;
const DIPROPAXISMODE_REL: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Keyboard,
    Mouse,
}

/// A device object a data format refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obj {
    Key(u8),
    Axis(u8),
    Button(u8),
}

#[derive(Clone, Debug)]
pub struct Device {
    pub kind: DeviceKind,
    pub acquired: bool,
    /// Lost to another application since the last call.
    pub lost: bool,
    pub coop_hwnd: u32,
    pub coop_flags: u32,
    /// Data format size and object offsets.
    pub format: Option<(u32, Vec<(Obj, u32)>)>,
    pub buffer_size: u32,
    pub buffer: VecDeque<[u32; 4]>,
    pub overflow: bool,
    pub relative: bool,
    pub keys: [u8; 256],
    /// Mouse axes: accumulated motion (relative) or position (absolute).
    pub axes: [i32; 3],
    pub buttons: [u8; 8],
    pub event: u32,
}

impl Device {
    fn new(kind: DeviceKind) -> Device {
        Device {
            kind,
            acquired: false,
            lost: false,
            coop_hwnd: 0,
            coop_flags: 0,
            format: None,
            buffer_size: 0,
            buffer: VecDeque::new(),
            overflow: false,
            relative: true,
            keys: [0; 256],
            axes: [0; 3],
            buttons: [0; 8],
            event: 0,
        }
    }

    fn offset_of(&self, obj: Obj) -> Option<u32> {
        self.format.as_ref()?.1.iter().find(|(o, _)| *o == obj).map(|(_, ofs)| *ofs)
    }

    fn push(&mut self, obj: Obj, data: u32, time: u32, seq: u32) {
        if !self.acquired || self.buffer_size == 0 {
            return;
        }
        let Some(ofs) = self.offset_of(obj) else { return };
        if self.buffer.len() as u32 >= self.buffer_size {
            self.buffer.pop_front();
            self.overflow = true;
        }
        self.buffer.push_back([ofs, data, time, seq]);
    }
}

/// Every DirectInput device of the process, keyed by object address.
#[derive(Default)]
pub struct DInputState {
    pub devices: HashMap<u32, Device>,
    seq: u32,
    /// Sub-unit mouse motion carried to the next event.
    remainder: (f64, f64),
}

impl DInputState {
    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    pub fn key(&mut self, dik: u8, down: bool, time: u32) {
        let seq = self.next_seq();
        for d in self.devices.values_mut().filter(|d| d.kind == DeviceKind::Keyboard && d.acquired) {
            d.keys[usize::from(dik)] = if down { 0x80 } else { 0 };
            d.push(Obj::Key(dik), if down { 0x80 } else { 0 }, time, seq);
        }
    }

    pub fn mouse_motion(&mut self, dx: f64, dy: f64, time: u32) {
        let (fx, fy) = (dx + self.remainder.0, dy + self.remainder.1);
        let (ix, iy) = (fx.trunc() as i32, fy.trunc() as i32);
        self.remainder = (fx - f64::from(ix), fy - f64::from(iy));
        if ix == 0 && iy == 0 {
            return;
        }
        let seq = self.next_seq();
        for d in self.devices.values_mut().filter(|d| d.kind == DeviceKind::Mouse && d.acquired) {
            d.axes[0] += ix;
            d.axes[1] += iy;
            if ix != 0 {
                d.push(Obj::Axis(0), ix as u32, time, seq);
            }
            if iy != 0 {
                d.push(Obj::Axis(1), iy as u32, time, seq);
            }
        }
    }

    pub fn mouse_button(&mut self, button: u8, down: bool, time: u32) {
        let seq = self.next_seq();
        for d in self.devices.values_mut().filter(|d| d.kind == DeviceKind::Mouse && d.acquired) {
            if let Some(b) = d.buttons.get_mut(usize::from(button)) {
                *b = if down { 0x80 } else { 0 };
            }
            d.push(Obj::Button(button), if down { 0x80 } else { 0 }, time, seq);
        }
    }

    pub fn mouse_wheel(&mut self, delta: i32, time: u32) {
        let seq = self.next_seq();
        for d in self.devices.values_mut().filter(|d| d.kind == DeviceKind::Mouse && d.acquired) {
            d.axes[2] += delta;
            d.push(Obj::Axis(2), delta as u32, time, seq);
        }
    }

    /// Foreground devices lose acquisition when the application does.
    pub fn focus_lost(&mut self) {
        for d in self.devices.values_mut().filter(|d| d.acquired && d.coop_flags & DISCL_FOREGROUND != 0) {
            d.acquired = false;
            d.lost = true;
            d.buffer.clear();
        }
    }
}

fn dinput<'a>(ctx: &Ctx<'a>) -> std::sync::MutexGuard<'a, DInputState> {
    ctx.process.ui.dinput.lock().unwrap()
}

/// Root object state (nothing to keep).
struct Root;

fn direct_input8_create(ctx: &mut Ctx, _instance: u32, version: u32, riid: u32, out: u32, outer: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(DIERR_INVALIDPARAM);
    }
    let iid = read_guid(ctx, riid)?;
    if outer != 0 || (iid != IID_IDIRECTINPUT8A && iid != IID_IDIRECTINPUT8W) || version < 0x0800 {
        ctx.mem().write_u32(out, 0)?;
        return Ok(com::E_NOINTERFACE);
    }
    let process = ctx.process;
    let Some(this) = process.com.create(process, &IDIRECTINPUT8, Arc::new(Root)) else {
        return Ok(com::E_OUTOFMEMORY);
    };
    ctx.mem().write_u32(out, this)?;
    Ok(DI_OK)
}

fn create_device(ctx: &mut Ctx, _this: u32, rguid: u32, out: u32, _outer: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(DIERR_INVALIDPARAM);
    }
    let g = read_guid(ctx, rguid)?;
    let kind = if g == GUID_SYSKEYBOARD {
        DeviceKind::Keyboard
    } else if g == GUID_SYSMOUSE {
        DeviceKind::Mouse
    } else {
        ctx.mem().write_u32(out, 0)?;
        return Ok(DIERR_DEVICENOTREG);
    };
    let process = ctx.process;
    let Some(device) = process.com.create(process, &IDIRECTINPUTDEVICE8, Arc::new(kind)) else {
        return Ok(com::E_OUTOFMEMORY);
    };
    dinput(ctx).devices.insert(device, Device::new(kind));
    ctx.mem().write_u32(out, device)?;
    Ok(DI_OK)
}

const DIDEVICEINSTANCE_SIZE: u32 = 580;

/// Fills a `DIDEVICEINSTANCEA` for a device.
fn write_instance(ctx: &Ctx, at: u32, kind: DeviceKind) -> Result<(), Fault> {
    let mem = ctx.mem();
    mem.fill(at, DIDEVICEINSTANCE_SIZE, 0)?;
    let (g, dev_type, name, usage) = match kind {
        DeviceKind::Keyboard => (GUID_SYSKEYBOARD, 0x0413u32, "Keyboard", 6u16),
        DeviceKind::Mouse => (GUID_SYSMOUSE, 0x0212, "Mouse", 2),
    };
    mem.write_u32(at, DIDEVICEINSTANCE_SIZE)?;
    mem.write_bytes(at + 4, &g)?;
    mem.write_bytes(at + 20, &g)?;
    mem.write_u32(at + 36, dev_type)?;
    Enc::A.write(mem, at + 40, name)?;
    Enc::A.write(mem, at + 300, name)?;
    mem.write_u16(at + 576, 1)?;
    mem.write_u16(at + 578, usage)?;
    Ok(())
}

fn enum_devices(ctx: &mut Ctx, _this: u32, class: u32, callback: u32, reference: u32, _flags: u32) -> Result<u32, Fault> {
    let kinds: &[DeviceKind] = match class {
        0 => &[DeviceKind::Keyboard, DeviceKind::Mouse],
        2 | 0x12 => &[DeviceKind::Mouse],
        3 | 0x13 => &[DeviceKind::Keyboard],
        _ => &[],
    };
    for &kind in kinds {
        let more = ctx.with_stack_bytes(DIDEVICEINSTANCE_SIZE, |ctx, at| -> Result<u32, Fault> {
            write_instance(ctx, at, kind)?;
            Ok(ctx.call_guest(callback, &[at, reference], CallConv::Stdcall))
        })?;
        if more == 0 {
            break;
        }
    }
    Ok(DI_OK)
}

fn get_device_status(ctx: &mut Ctx, _this: u32, rguid: u32) -> Result<u32, Fault> {
    let g = read_guid(ctx, rguid)?;
    Ok(if g == GUID_SYSKEYBOARD || g == GUID_SYSMOUSE { DI_OK } else { DIERR_DEVICENOTREG })
}

fn run_control_panel(_ctx: &mut Ctx, _this: u32, _hwnd: u32, _flags: u32) -> u32 {
    DI_OK
}

fn initialize(_ctx: &mut Ctx, _this: u32, _instance: u32, _version: u32) -> u32 {
    DI_OK
}

fn find_device(_ctx: &mut Ctx, _this: u32, _class: u32, _name: u32, _out: u32) -> u32 {
    DIERR_DEVICENOTREG
}

fn enum_devices_by_semantics(_ctx: &mut Ctx, _this: u32, _user: u32, _format: u32, _cb: u32, _ref: u32, _flags: u32) -> u32 {
    DI_OK
}

fn configure_devices(_ctx: &mut Ctx, _this: u32, _cb: u32, _params: u32, _flags: u32, _ref: u32) -> u32 {
    DIERR_UNSUPPORTED
}

fn device_release(ctx: &mut Ctx, this: u32) -> u32 {
    let com = &ctx.process.com;
    if !com.is_live(this) {
        return 0;
    }
    let remaining = com.release(ctx.process, this);
    if remaining == 0 {
        dinput(ctx).devices.remove(&this);
    }
    remaining
}

fn with_device<R>(ctx: &Ctx, this: u32, f: impl FnOnce(&mut Device) -> R) -> Option<R> {
    dinput(ctx).devices.get_mut(&this).map(f)
}

fn get_capabilities(ctx: &mut Ctx, this: u32, caps: u32) -> Result<u32, Fault> {
    let Some(kind) = with_device(ctx, this, |d| d.kind) else { return Ok(DIERR_INVALIDPARAM) };
    let (dev_type, axes, buttons) = match kind {
        DeviceKind::Keyboard => (0x0413u32, 0u32, 128u32),
        DeviceKind::Mouse => (0x0212, 3, 5),
    };
    let size = ctx.mem().read_u32(caps)?.clamp(4, 44);
    let fields = [size, 1, dev_type, axes, buttons, 0, 0, 0, 0, 0, 0];
    write_u32s(ctx.mem(), caps, &fields[..(size / 4) as usize])?;
    Ok(DI_OK)
}

/// Objects of a device in enumeration order: (object, type, name).
fn objects(kind: DeviceKind) -> Vec<(Obj, u32, String)> {
    match kind {
        DeviceKind::Mouse => {
            let mut v: Vec<(Obj, u32, String)> = ["X-axis", "Y-axis", "Wheel"]
                .iter()
                .enumerate()
                .map(|(i, n)| (Obj::Axis(i as u8), 0x01 | ((i as u32) << 8), n.to_string()))
                .collect();
            v.extend((0..5u8).map(|i| (Obj::Button(i), 0x04 | (u32::from(i) << 8), format!("Button {i}"))));
            v
        }
        DeviceKind::Keyboard => (1..=0xEDu8)
            .filter(|&k| crate::host::keymap::scan_to_vk(k & 0x7F, k & 0x80 != 0).is_some())
            .map(|k| (Obj::Key(k), 0x04 | (u32::from(k) << 8), format!("Key {k:#04x}")))
            .collect(),
    }
}

fn object_guid(obj: Obj) -> Guid {
    match obj {
        Obj::Key(_) => GUID_KEY,
        Obj::Axis(i) => AXIS_GUIDS[usize::from(i).min(2)],
        Obj::Button(_) => GUID_BUTTON,
    }
}

const OBJECT_INSTANCE_SIZE: u32 = 316;

fn write_object_instance(ctx: &Ctx, at: u32, obj: Obj, kind: u32, ofs: u32, name: &str) -> Result<(), Fault> {
    let mem = ctx.mem();
    mem.fill(at, OBJECT_INSTANCE_SIZE, 0)?;
    mem.write_u32(at, OBJECT_INSTANCE_SIZE)?;
    mem.write_bytes(at + 4, &object_guid(obj))?;
    write_u32s(mem, at + 20, &[ofs, kind, 0])?;
    Enc::A.write(mem, at + 32, name)
}

fn enum_objects(ctx: &mut Ctx, this: u32, callback: u32, reference: u32, flags: u32) -> Result<u32, Fault> {
    let Some((kind, format)) = with_device(ctx, this, |d| (d.kind, d.format.clone())) else { return Ok(DIERR_INVALIDPARAM) };
    for (index, (obj, ty, name)) in objects(kind).into_iter().enumerate() {
        let wanted = flags == 0 || (flags & DIDFT_AXIS != 0 && ty & DIDFT_AXIS != 0) || (flags & DIDFT_BUTTON != 0 && ty & DIDFT_BUTTON != 0);
        if !wanted {
            continue;
        }
        let ofs = format.as_ref().and_then(|(_, m)| m.iter().find(|(o, _)| *o == obj).map(|(_, ofs)| *ofs)).unwrap_or(index as u32 * 4);
        let more = ctx.with_stack_bytes(OBJECT_INSTANCE_SIZE, |ctx, at| -> Result<u32, Fault> {
            write_object_instance(ctx, at, obj, ty, ofs, &name)?;
            Ok(ctx.call_guest(callback, &[at, reference], CallConv::Stdcall))
        })?;
        if more == 0 {
            break;
        }
    }
    Ok(DI_OK)
}

fn get_object_info(ctx: &mut Ctx, this: u32, out: u32, object: u32, how: u32) -> Result<u32, Fault> {
    let Some((kind, format)) = with_device(ctx, this, |d| (d.kind, d.format.clone())) else { return Ok(DIERR_INVALIDPARAM) };
    let list = objects(kind);
    let found = list.iter().find(|(obj, ty, _)| match how {
        1 => format.as_ref().is_some_and(|(_, m)| m.iter().any(|(o, ofs)| o == obj && *ofs == object)),
        2 => *ty == object || (*ty & 0xFFFF_FF00) == (object & 0xFFFF_FF00),
        _ => false,
    });
    let Some((obj, ty, name)) = found else { return Ok(0x8007_0002) };
    write_object_instance(ctx, out, *obj, *ty, object, name)?;
    Ok(DI_OK)
}

fn get_device_info(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let Some(kind) = with_device(ctx, this, |d| d.kind) else { return Ok(DIERR_INVALIDPARAM) };
    write_instance(ctx, out, kind)?;
    Ok(DI_OK)
}

/// A `MAKEDIPROP` property id.
fn property_id(rguid: u32) -> u32 {
    if rguid < 0x1_0000 { rguid } else { 0 }
}

fn get_property(ctx: &mut Ctx, this: u32, rguid: u32, header: u32) -> Result<u32, Fault> {
    let Some((buffer, relative, kind)) = with_device(ctx, this, |d| (d.buffer_size, d.relative, d.kind)) else {
        return Ok(DIERR_INVALIDPARAM);
    };
    let value = match property_id(rguid) {
        1 => buffer,
        2 => u32::from(relative),
        3 => {
            if kind == DeviceKind::Mouse && ctx.mem().read_u32(header + 8)? == 8 { 120 } else { 1 }
        }
        _ => return Ok(DIERR_UNSUPPORTED),
    };
    ctx.mem().write_u32(header + 16, value)?;
    Ok(DI_OK)
}

fn set_property(ctx: &mut Ctx, this: u32, rguid: u32, header: u32) -> Result<u32, Fault> {
    let value = ctx.mem().read_u32(header + 16)?;
    let id = property_id(rguid);
    let result = with_device(ctx, this, |d| match id {
        1 => {
            d.buffer_size = value;
            while d.buffer.len() as u32 > value {
                d.buffer.pop_front();
            }
            DI_OK
        }
        2 => {
            if d.acquired {
                return DIERR_ACQUIRED;
            }
            d.relative = value == DIPROPAXISMODE_REL;
            DI_OK
        }
        _ => DI_NOEFFECT,
    });
    Ok(result.unwrap_or(DIERR_INVALIDPARAM))
}

/// Whether a window (or its top-level window) is the active window.
fn window_is_foreground(ctx: &Ctx, hwnd: u32) -> bool {
    let u = user32::user(ctx);
    hwnd == 0 || (u.input.active != 0 && u.input.active == u.top_level(hwnd))
}

fn acquire(ctx: &mut Ctx, this: u32) -> u32 {
    let Some((acquired, format, flags, hwnd)) = with_device(ctx, this, |d| (d.acquired, d.format.is_some(), d.coop_flags, d.coop_hwnd))
    else {
        return DIERR_INVALIDPARAM;
    };
    if acquired {
        return DI_NOEFFECT;
    }
    if !format {
        return DIERR_INVALIDPARAM;
    }
    if flags & DISCL_FOREGROUND != 0 && !window_is_foreground(ctx, hwnd) {
        return DIERR_OTHERAPPHASPRIO;
    }
    let keys = {
        let u = user32::user(ctx);
        let mut keys = [0u8; 256];
        for scan in 1..=0xFFu8 {
            if let Some(k) = crate::host::keymap::scan_to_vk(scan & 0x7F, scan & 0x80 != 0)
                && k.dik() == scan
                && u.input.async_keys[usize::from(k.side_vk)] & 0x80 != 0
            {
                keys[usize::from(scan)] = 0x80;
            }
        }
        keys
    };
    with_device(ctx, this, |d| {
        d.acquired = true;
        d.lost = false;
        d.axes = [0; 3];
        d.buffer.clear();
        d.overflow = false;
        if d.kind == DeviceKind::Keyboard {
            d.keys = keys;
        }
    });
    DI_OK
}

fn unacquire(ctx: &mut Ctx, this: u32) -> u32 {
    with_device(ctx, this, |d| {
        let was = d.acquired;
        d.acquired = false;
        if was { DI_OK } else { DI_NOEFFECT }
    })
    .unwrap_or(DIERR_INVALIDPARAM)
}

/// Error for a device that is not acquired: input lost once, then not
/// acquired.
fn not_acquired(d: &mut Device) -> u32 {
    if std::mem::take(&mut d.lost) { DIERR_INPUTLOST } else { DIERR_NOTACQUIRED }
}

fn get_device_state(ctx: &mut Ctx, this: u32, size: u32, data: u32) -> Result<u32, Fault> {
    user32::input::pump_host(ctx);
    let snapshot = with_device(ctx, this, |d| {
        if !d.acquired {
            return Err(not_acquired(d));
        }
        let Some((format_size, map)) = d.format.clone() else { return Err(DIERR_INVALIDPARAM) };
        if size != format_size {
            return Err(DIERR_INVALIDPARAM);
        }
        let mut out = vec![0u8; size as usize];
        for (obj, ofs) in map {
            let o = ofs as usize;
            match obj {
                Obj::Key(k) => {
                    if let Some(b) = out.get_mut(o) {
                        *b = d.keys[usize::from(k)];
                    }
                }
                Obj::Button(b) => {
                    if let Some(slot) = out.get_mut(o) {
                        *slot = d.buttons.get(usize::from(b)).copied().unwrap_or(0);
                    }
                }
                Obj::Axis(a) => {
                    if let Some(slot) = out.get_mut(o..o + 4) {
                        slot.copy_from_slice(&d.axes[usize::from(a)].to_le_bytes());
                    }
                }
            }
        }
        if d.relative {
            d.axes = [0; 3];
        }
        Ok(out)
    });
    match snapshot {
        None => Ok(DIERR_INVALIDPARAM),
        Some(Err(e)) => Ok(e),
        Some(Ok(bytes)) => {
            ctx.mem().write_bytes(data, &bytes)?;
            Ok(DI_OK)
        }
    }
}

const INFINITE: u32 = u32::MAX;

fn get_device_data(ctx: &mut Ctx, this: u32, object_size: u32, data: u32, inout: u32, flags: u32) -> Result<u32, Fault> {
    user32::input::pump_host(ctx);
    if inout == 0 || (object_size != 16 && object_size != 20) {
        return Ok(DIERR_INVALIDPARAM);
    }
    let want = ctx.mem().read_u32(inout)?;
    let taken = with_device(ctx, this, |d| {
        if !d.acquired {
            return Err(not_acquired(d));
        }
        if d.buffer_size == 0 {
            return Err(DIERR_NOTBUFFERED);
        }
        let n = if data == 0 && want == INFINITE { d.buffer.len() } else { (want as usize).min(d.buffer.len()) };
        let items: Vec<[u32; 4]> = if flags & DIGDD_PEEK != 0 {
            d.buffer.iter().take(n).copied().collect()
        } else {
            d.buffer.drain(..n).collect()
        };
        let overflow = std::mem::take(&mut d.overflow);
        Ok((items, overflow))
    });
    let (items, overflow) = match taken {
        None => return Ok(DIERR_INVALIDPARAM),
        Some(Err(e)) => return Ok(e),
        Some(Ok(v)) => v,
    };
    if data != 0 {
        for (i, item) in items.iter().enumerate() {
            let at = data + i as u32 * object_size;
            write_u32s(ctx.mem(), at, item)?;
            if object_size == 20 {
                ctx.mem().write_u32(at + 16, 0)?;
            }
        }
    }
    ctx.mem().write_u32(inout, items.len() as u32)?;
    Ok(if overflow { DI_BUFFEROVERFLOW } else { DI_OK })
}

/// Maps the objects of a `DIDATAFORMAT` onto the device.
fn parse_format(ctx: &Ctx, kind: DeviceKind, df: u32) -> Result<Option<(u32, Vec<(Obj, u32)>)>, Fault> {
    let mem = ctx.mem();
    let object_size = mem.read_u32(df + 4)?;
    let data_size = mem.read_u32(df + 12)?;
    let count = mem.read_u32(df + 16)?;
    let table = mem.read_u32(df + 20)?;
    if object_size < 16 || count > 1024 {
        return Ok(None);
    }
    let mut map: Vec<(Obj, u32)> = Vec::new();
    let mut next_axis = 0u8;
    let mut next_button = 0u8;
    let mut next_key = 0u32;
    for i in 0..count {
        let at = table + i * object_size;
        let pguid = mem.read_u32(at)?;
        let ofs = mem.read_u32(at + 4)?;
        let ty = mem.read_u32(at + 8)?;
        let g = if pguid != 0 { Some(read_guid(ctx, pguid)?) } else { None };
        let any = ty & DIDFT_ANYINSTANCE == DIDFT_ANYINSTANCE;
        let instance = (ty >> 8) & 0xFFFF;
        let obj = match kind {
            DeviceKind::Keyboard => {
                if g.is_some_and(|g| g != GUID_KEY) || ty & DIDFT_BUTTON == 0 {
                    None
                } else if any {
                    while next_key < 256 && map.iter().any(|(o, _)| *o == Obj::Key(next_key as u8)) {
                        next_key += 1;
                    }
                    (next_key < 256).then(|| Obj::Key(next_key as u8))
                } else {
                    (instance < 256).then_some(Obj::Key(instance as u8))
                }
            }
            DeviceKind::Mouse => {
                let axis_guid = g.and_then(|g| AXIS_GUIDS.iter().position(|a| *a == g));
                if let Some(a) = axis_guid {
                    Some(Obj::Axis(a as u8))
                } else if g.is_none_or(|g| g == GUID_BUTTON) && ty & DIDFT_BUTTON != 0 {
                    let b = if any {
                        while map.iter().any(|(o, _)| *o == Obj::Button(next_button)) {
                            next_button += 1;
                        }
                        next_button
                    } else {
                        instance as u8
                    };
                    (b < 8).then_some(Obj::Button(b))
                } else if g.is_none() && ty & DIDFT_AXIS != 0 {
                    let a = if any {
                        while map.iter().any(|(o, _)| *o == Obj::Axis(next_axis)) {
                            next_axis += 1;
                        }
                        next_axis
                    } else {
                        instance as u8
                    };
                    (a < 3).then_some(Obj::Axis(a))
                } else {
                    None
                }
            }
        };
        if let Some(obj) = obj
            && !map.iter().any(|(o, _)| *o == obj)
        {
            map.push((obj, ofs));
        }
    }
    Ok(Some((data_size, map)))
}

fn set_data_format(ctx: &mut Ctx, this: u32, df: u32) -> Result<u32, Fault> {
    let Some((kind, acquired)) = with_device(ctx, this, |d| (d.kind, d.acquired)) else { return Ok(DIERR_INVALIDPARAM) };
    if acquired {
        return Ok(DIERR_ACQUIRED);
    }
    let Some(format) = parse_format(ctx, kind, df)? else { return Ok(DIERR_INVALIDPARAM) };
    with_device(ctx, this, |d| d.format = Some(format));
    Ok(DI_OK)
}

fn set_event_notification(ctx: &mut Ctx, this: u32, event: u32) -> u32 {
    with_device(ctx, this, |d| {
        d.event = event;
        DI_OK
    })
    .unwrap_or(DIERR_INVALIDPARAM)
}

fn set_cooperative_level(ctx: &mut Ctx, this: u32, hwnd: u32, flags: u32) -> u32 {
    let exclusive = flags & 1 != 0;
    let nonexclusive = flags & 2 != 0;
    let foreground = flags & 4 != 0;
    let background = flags & 8 != 0;
    if exclusive == nonexclusive || foreground == background {
        return DIERR_INVALIDPARAM;
    }
    with_device(ctx, this, |d| {
        d.coop_hwnd = hwnd;
        d.coop_flags = flags;
        DI_OK
    })
    .unwrap_or(DIERR_INVALIDPARAM)
}

fn device_run_control_panel(_ctx: &mut Ctx, _this: u32, _hwnd: u32, _flags: u32) -> u32 {
    DI_OK
}

fn device_initialize(_ctx: &mut Ctx, _this: u32, _instance: u32, _version: u32, _guid: u32) -> u32 {
    DI_OK
}

fn enum_effects(_ctx: &mut Ctx, _this: u32, _cb: u32, _ref: u32, _flags: u32) -> u32 {
    DI_OK
}

fn poll(ctx: &mut Ctx, this: u32) -> u32 {
    user32::input::pump_host(ctx);
    with_device(ctx, this, |d| if d.acquired { DI_NOEFFECT } else { not_acquired(d) }).unwrap_or(DIERR_INVALIDPARAM)
}

fn not_implemented1(_ctx: &mut Ctx, _this: u32, _a: u32) -> u32 {
    DIERR_UNSUPPORTED
}

fn not_implemented2(_ctx: &mut Ctx, _this: u32, _a: u32, _b: u32) -> u32 {
    DIERR_UNSUPPORTED
}

fn not_implemented3(_ctx: &mut Ctx, _this: u32, _a: u32, _b: u32, _c: u32) -> u32 {
    DIERR_UNSUPPORTED
}

fn not_implemented4(_ctx: &mut Ctx, _this: u32, _a: u32, _b: u32, _c: u32, _d: u32) -> u32 {
    DIERR_UNSUPPORTED
}

#[cfg(test)]
mod tests;
