use std::sync::{Arc, Mutex};

use super::*;
use crate::cpu::{Cpu, ESP};
use crate::host::{HostEvent, keymap};
use crate::win32::guest_call::{CallConv, ClosureGuest, call};
use crate::win32::testing::TestEnv;

/// Calls vtable slot `index` of a COM object as guest code does.
fn method(env: &mut TestEnv, this: u32, index: u32, args: &[u32]) -> u32 {
    let vtable = env.u32_at(this);
    let f = env.u32_at(vtable + 4 * index);
    let mut full = vec![this];
    full.extend_from_slice(args);
    let process = env.process.clone();
    let esp = env.cpu.regs[ESP];
    let r = call(&process, &mut env.cpu, f, &full, CallConv::Stdcall);
    assert_eq!(env.cpu.regs[ESP], esp, "method {index} stack cleanup");
    r
}

fn create(env: &mut TestEnv) -> u32 {
    let iid = env.alloc(16);
    env.mem().write_bytes(iid, &IID_IDIRECTINPUT8A).unwrap();
    let out = env.alloc(4);
    assert_eq!(env.call("dinput8", "DirectInput8Create", &[0x40_0000, 0x0800, iid, out, 0]), DI_OK);
    env.u32_at(out)
}

fn device(env: &mut TestEnv, di: u32, g: &Guid) -> u32 {
    let guid = env.alloc(16);
    env.mem().write_bytes(guid, g).unwrap();
    let out = env.alloc(4);
    assert_eq!(method(env, di, 3, &[guid, out, 0]), DI_OK);
    env.u32_at(out)
}

/// `c_dfDIMouse`: three axes and four optional buttons, any instance.
fn mouse_format(env: &mut TestEnv) -> u32 {
    let objects = env.alloc(7 * 16);
    let guids = env.alloc(48);
    for (i, g) in AXIS_GUIDS.iter().enumerate() {
        env.mem().write_bytes(guids + 16 * i as u32, g).unwrap();
    }
    for i in 0..7u32 {
        let (guid, ofs, ty) = if i < 3 { (guids + 16 * i, 4 * i, 0x00FF_FF03) } else { (0, 12 + i - 3, 0x80FF_FF0C) };
        let entry: Vec<u8> = [guid, ofs, ty, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        env.mem().write_bytes(objects + 16 * i, &entry).unwrap();
    }
    let df = env.alloc(24);
    let header: Vec<u8> = [24u32, 16, 2, 16, 7, objects].iter().flat_map(|v| v.to_le_bytes()).collect();
    env.mem().write_bytes(df, &header).unwrap();
    df
}

/// `c_dfDIKeyboard`: 256 one-byte buttons, one per key.
fn keyboard_format(env: &mut TestEnv) -> u32 {
    let objects = env.alloc(256 * 16);
    let key = env.alloc(16);
    env.mem().write_bytes(key, &GUID_KEY).unwrap();
    for i in 0..256u32 {
        let entry: Vec<u8> = [key, i, 0x8000_000C | (i << 8), 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        env.mem().write_bytes(objects + 16 * i, &entry).unwrap();
    }
    let df = env.alloc(24);
    let header: Vec<u8> = [24u32, 16, 2, 256, 256, objects].iter().flat_map(|v| v.to_le_bytes()).collect();
    env.mem().write_bytes(df, &header).unwrap();
    df
}

fn dword_property(env: &mut TestEnv, value: u32) -> u32 {
    let p = env.alloc(20);
    let bytes: Vec<u8> = [20u32, 16, 0, 0, value].iter().flat_map(|v| v.to_le_bytes()).collect();
    env.mem().write_bytes(p, &bytes).unwrap();
    p
}

fn pump(env: &mut TestEnv, events: Vec<HostEvent>) {
    let ctx = unsafe { Ctx::from_raw(&mut *env.cpu as *mut Cpu, "test") };
    user32::input::pump_events(&ctx, events);
}

/// A visible, active top-level window.
fn window(env: &mut TestEnv) -> u32 {
    let class = env.cstr("Static");
    let title = env.cstr("");
    env.call(
        "user32",
        "CreateWindowExA",
        &[0, class, title, user32::WS_POPUP | user32::WS_VISIBLE, 0, 0, 50, 50, 0, 0, 0, 0],
    )
}

#[test]
fn creation_and_enumeration() {
    let mut env = TestEnv::new();
    let iid = env.alloc(16);
    env.mem().write_bytes(iid, &[0; 16]).unwrap();
    let out = env.alloc(4);
    assert_eq!(env.call("dinput8", "DirectInput8Create", &[0, 0x0800, iid, out, 0]), com::E_NOINTERFACE);
    let di = create(&mut env);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let guest = ClosureGuest::new();
    guest.bind(0x7400_0000, 2, CallConv::Stdcall, move |cpu, a| {
        let process = unsafe { &*cpu.process.cast::<crate::win32::Process>() };
        let dev_type = process.mem.read_u32(a[0] + 36).unwrap();
        let name = String::from_utf8(process.mem.read_cstr(a[0] + 40).unwrap()).unwrap();
        s.lock().unwrap().push((dev_type & 0xFF, name, a[1]));
        1
    });
    env.process.set_guest_invoker(guest);
    assert_eq!(method(&mut env, di, 4, &[0, 0x7400_0000, 0x77, 1]), DI_OK);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(0x13, "Keyboard".to_string(), 0x77), (0x12, "Mouse".to_string(), 0x77)]
    );
    seen.lock().unwrap().clear();
    // Game controllers: none attached.
    assert_eq!(method(&mut env, di, 4, &[4, 0x7400_0000, 0, 1]), DI_OK);
    assert!(seen.lock().unwrap().is_empty());
    let joystick = env.alloc(16);
    env.mem().write_bytes(joystick, &[7; 16]).unwrap();
    assert_eq!(method(&mut env, di, 3, &[joystick, out, 0]), DIERR_DEVICENOTREG);
    let mouse = device(&mut env, di, &GUID_SYSMOUSE);
    let caps = env.alloc(44);
    env.mem().write_u32(caps, 44).unwrap();
    assert_eq!(method(&mut env, mouse, 3, &[caps]), DI_OK);
    assert_eq!((env.u32_at(caps + 12), env.u32_at(caps + 16)), (3, 5));
    assert_eq!(method(&mut env, mouse, 2, &[]), 0);
    assert!(!env.process.ui.dinput.lock().unwrap().devices.contains_key(&mouse));
    assert_eq!(method(&mut env, di, 2, &[]), 0);
}

#[test]
fn buffered_mouse_follows_raw_motion() {
    let mut env = TestEnv::new();
    let di = create(&mut env);
    let mouse = device(&mut env, di, &GUID_SYSMOUSE);
    let hwnd = window(&mut env);
    let df = mouse_format(&mut env);
    assert_eq!(method(&mut env, mouse, 7, &[]), DIERR_INVALIDPARAM, "no data format yet");
    assert_eq!(method(&mut env, mouse, 11, &[df]), DI_OK);
    let size = dword_property(&mut env, 4);
    assert_eq!(method(&mut env, mouse, 6, &[1, size]), DI_OK);
    let rel = dword_property(&mut env, 1);
    assert_eq!(method(&mut env, mouse, 6, &[2, rel]), DI_OK);
    assert_eq!(method(&mut env, mouse, 13, &[hwnd, 6]), DI_OK);
    assert_eq!(method(&mut env, mouse, 13, &[hwnd, 3]), DIERR_INVALIDPARAM);
    // Foreground access needs the window in front.
    env.call("user32", "SetActiveWindow", &[0]);
    assert_eq!(method(&mut env, mouse, 7, &[]), DIERR_OTHERAPPHASPRIO);
    env.call("user32", "SetForegroundWindow", &[hwnd]);
    assert_eq!(method(&mut env, mouse, 7, &[]), DI_OK);
    assert_eq!(method(&mut env, mouse, 7, &[]), DI_NOEFFECT);
    assert_eq!(method(&mut env, mouse, 11, &[df]), DIERR_ACQUIRED);

    pump(
        &mut env,
        vec![
            HostEvent::MouseMove { hwnd, x: 0.0, y: 0.0, dx: 3.6, dy: -2.0 },
            HostEvent::MouseMove { hwnd, x: 0.0, y: 0.0, dx: 0.6, dy: 0.0 },
            HostEvent::MouseButton { hwnd, button: 1, down: true, x: 0.0, y: 0.0 },
        ],
    );
    let data = env.alloc(20 * 8);
    let count = env.alloc(4);
    env.mem().write_u32(count, 8).unwrap();
    assert_eq!(method(&mut env, mouse, 10, &[20, data, count, 0]), DI_OK);
    assert_eq!(env.u32_at(count), 4);
    let item = |env: &TestEnv, i: u32| (env.u32_at(data + 20 * i), env.u32_at(data + 20 * i + 4));
    assert_eq!(item(&env, 0), (0, 3));
    assert_eq!(item(&env, 1), (4, (-2i32) as u32));
    assert_eq!(item(&env, 2), (0, 1), "fractions carry over");
    assert_eq!(item(&env, 3), (13, 0x80));
    // X and Y of one motion share a sequence number.
    assert_eq!(env.u32_at(data + 12), env.u32_at(data + 20 + 12));
    assert!(env.u32_at(data + 40 + 12) > env.u32_at(data + 12));
    // Immediate state accumulates relative motion since the last read.
    let state = env.alloc(16);
    assert_eq!(method(&mut env, mouse, 9, &[16, state]), DI_OK);
    assert_eq!((env.u32_at(state), env.u32_at(state + 4)), (4, (-2i32) as u32));
    assert_eq!(env.mem().read_u8(state + 13).unwrap(), 0x80);
    assert_eq!(method(&mut env, mouse, 9, &[16, state]), DI_OK);
    assert_eq!(env.u32_at(state), 0);
    assert_eq!(method(&mut env, mouse, 9, &[12, state]), DIERR_INVALIDPARAM);
    // Overflow keeps the newest events and reports it once.
    let moves = (0..6).map(|_| HostEvent::MouseMove { hwnd, x: 0.0, y: 0.0, dx: 1.0, dy: 0.0 }).collect();
    pump(&mut env, moves);
    env.mem().write_u32(count, 8).unwrap();
    assert_eq!(method(&mut env, mouse, 10, &[16, data, count, 0]), DI_BUFFEROVERFLOW);
    assert_eq!(env.u32_at(count), 4);
    env.mem().write_u32(count, 8).unwrap();
    assert_eq!(method(&mut env, mouse, 10, &[16, data, count, 0]), DI_OK);
    assert_eq!(env.u32_at(count), 0);
    // Losing the foreground loses the device: input lost, then not acquired.
    pump(&mut env, vec![HostEvent::Focus { hwnd, active: false }]);
    assert_eq!(method(&mut env, mouse, 10, &[16, data, count, 0]), DIERR_INPUTLOST);
    assert_eq!(method(&mut env, mouse, 10, &[16, data, count, 0]), DIERR_NOTACQUIRED);
    assert_eq!(method(&mut env, mouse, 8, &[]), DI_NOEFFECT);
    let prop = dword_property(&mut env, 0);
    assert_eq!(method(&mut env, mouse, 5, &[1, prop]), DI_OK);
    assert_eq!(env.u32_at(prop + 16), 4);
}

#[test]
fn keyboard_state_and_buffer() {
    let mut env = TestEnv::new();
    let di = create(&mut env);
    let keyboard = device(&mut env, di, &GUID_SYSKEYBOARD);
    let hwnd = window(&mut env);
    let df = keyboard_format(&mut env);
    assert_eq!(method(&mut env, keyboard, 11, &[df]), DI_OK);
    let size = dword_property(&mut env, 16);
    method(&mut env, keyboard, 6, &[1, size]);
    method(&mut env, keyboard, 13, &[hwnd, 5]);
    assert_eq!(method(&mut env, keyboard, 7, &[]), DI_OK);
    let w = keymap::from_mac(0x0D).unwrap();
    let up = keymap::from_mac(0x7E).unwrap();
    pump(
        &mut env,
        vec![
            HostEvent::Key { hwnd, key: w, down: true, repeat: false, text: "w".into() },
            HostEvent::Key { hwnd, key: up, down: true, repeat: false, text: String::new() },
            HostEvent::Key { hwnd, key: up, down: false, repeat: false, text: String::new() },
        ],
    );
    let state = env.alloc(256);
    assert_eq!(method(&mut env, keyboard, 9, &[256, state]), DI_OK);
    assert_eq!(env.mem().read_u8(state + 0x11).unwrap(), 0x80, "DIK_W down");
    assert_eq!(env.mem().read_u8(state + 0xC8).unwrap(), 0, "DIK_UP released");
    let data = env.alloc(16 * 8);
    let count = env.alloc(4);
    env.mem().write_u32(count, 8).unwrap();
    assert_eq!(method(&mut env, keyboard, 10, &[16, data, count, 1]), DI_OK);
    assert_eq!(env.u32_at(count), 3);
    env.mem().write_u32(count, 8).unwrap();
    assert_eq!(method(&mut env, keyboard, 10, &[16, data, count, 0]), DI_OK);
    let events: Vec<(u32, u32)> = (0..3).map(|i| (env.u32_at(data + 16 * i), env.u32_at(data + 16 * i + 4))).collect();
    assert_eq!(events, vec![(0x11, 0x80), (0xC8, 0x80), (0xC8, 0)]);
    // A null buffer with INFINITE flushes.
    pump(&mut env, vec![HostEvent::Key { hwnd, key: w, down: false, repeat: false, text: String::new() }]);
    env.mem().write_u32(count, u32::MAX).unwrap();
    assert_eq!(method(&mut env, keyboard, 10, &[16, 0, count, 0]), DI_OK);
    assert_eq!(env.u32_at(count), 1);
    assert_eq!(method(&mut env, keyboard, 25, &[]), DI_NOEFFECT);
    let info = env.alloc(580);
    assert_eq!(method(&mut env, keyboard, 15, &[info]), DI_OK);
    assert_eq!(env.mem().read_bytes(info + 4, 16).unwrap(), GUID_SYSKEYBOARD.to_vec());
}
