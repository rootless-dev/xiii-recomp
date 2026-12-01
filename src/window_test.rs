//! `window-test`: opens a real window through the Win32 layer (USER32,
//! GDI32, DINPUT8) with a Rust window procedure standing in for guest
//! code, draws a test pattern through a DIB section and `BitBlt`, prints
//! the input it receives, and exits by itself.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::cpu::Cpu;
use crate::host;
use crate::mem::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};
use crate::win32::guest_call::{CallConv, ClosureGuest, call, call_import};
use crate::win32::user32::{self as u, Msg};
use crate::win32::{Process, ProcessConfig, dinput8};

const WNDPROC: u32 = 0x7000_0000;
const WIDTH: i32 = 640;
const HEIGHT: i32 = 480;

pub fn run(seconds: u64) -> Result<()> {
    host::run(move || match drive(seconds) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("window-test: {error:#}");
            1
        }
    })
}

/// Bump allocator over a block of guest memory.
struct Scratch {
    next: u32,
    end: u32,
}

impl Scratch {
    fn alloc(&mut self, size: u32) -> u32 {
        let at = self.next;
        self.next += size.next_multiple_of(8);
        assert!(self.next <= self.end, "scratch exhausted");
        at
    }
}

/// The test pattern: colour bars, a grey ramp and a checkerboard.
fn pattern(x: i32, y: i32) -> u32 {
    const BARS: [u32; 8] = [0xFFFFFF, 0xFFFF00, 0x00FFFF, 0x00FF00, 0xFF00FF, 0xFF0000, 0x0000FF, 0x000000];
    if y < HEIGHT / 2 {
        BARS[(x * 8 / WIDTH) as usize]
    } else if y < HEIGHT * 3 / 4 {
        (x * 255 / WIDTH) as u32 * 0x01_0101
    } else if ((x / 32) + (y / 32)) % 2 == 0 {
        0x20_2020
    } else {
        0xE0_E0E0
    }
}

fn message_name(msg: u32) -> Option<&'static str> {
    Some(match msg {
        u::WM_CREATE => "WM_CREATE",
        u::WM_SIZE => "WM_SIZE",
        u::WM_MOVE => "WM_MOVE",
        u::WM_ACTIVATE => "WM_ACTIVATE",
        u::WM_ACTIVATEAPP => "WM_ACTIVATEAPP",
        u::WM_SETFOCUS => "WM_SETFOCUS",
        u::WM_KILLFOCUS => "WM_KILLFOCUS",
        u::WM_PAINT => "WM_PAINT",
        u::WM_CLOSE => "WM_CLOSE",
        u::WM_DESTROY => "WM_DESTROY",
        u::WM_KEYDOWN => "WM_KEYDOWN",
        u::WM_KEYUP => "WM_KEYUP",
        u::WM_SYSKEYDOWN => "WM_SYSKEYDOWN",
        u::WM_SYSKEYUP => "WM_SYSKEYUP",
        u::WM_CHAR => "WM_CHAR",
        u::WM_LBUTTONDOWN => "WM_LBUTTONDOWN",
        u::WM_LBUTTONUP => "WM_LBUTTONUP",
        u::WM_RBUTTONDOWN => "WM_RBUTTONDOWN",
        u::WM_RBUTTONUP => "WM_RBUTTONUP",
        u::WM_MBUTTONDOWN => "WM_MBUTTONDOWN",
        u::WM_MBUTTONUP => "WM_MBUTTONUP",
        u::WM_MOUSEWHEEL => "WM_MOUSEWHEEL",
        u::WM_SHOWWINDOW => "WM_SHOWWINDOW",
        _ => return None,
    })
}

fn drive(seconds: u64) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("xiii-recomp-window-test-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("System"))?;
    let result = drive_in(&dir, seconds);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn drive_in(dir: &std::path::Path, seconds: u64) -> Result<()> {
    let process = Process::new(ProcessConfig::new(dir))?;
    let mut cpu = process.main_thread()?;
    let base = process
        .mem
        .alloc(0, 0x10000, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        .map_err(|e| anyhow!("scratch allocation failed ({e})"))?;
    let mut scratch = Scratch { next: base, end: base + 0x10000 };
    let mem = &process.mem;
    let cstr = |scratch: &mut Scratch, s: &str| -> Result<u32> {
        let at = scratch.alloc(s.len() as u32 + 1);
        mem.write_cstr(at, s.as_bytes())?;
        Ok(at)
    };

    // A 32-bit top-down DIB section holding the test pattern.
    let bmi = scratch.alloc(40);
    let header: Vec<u8> = [40u32, WIDTH as u32, (-HEIGHT) as u32]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .chain([1, 0, 32, 0])
        .chain([0u8; 24])
        .collect();
    mem.write_bytes(bmi, &header)?;
    let bits_out = scratch.alloc(4);
    let dib = call_import(&mut cpu, "gdi32", "CreateDIBSection", &[0, bmi, 0, bits_out, 0, 0]);
    let bits = mem.read_u32(bits_out)?;
    if dib == 0 || bits == 0 {
        bail!("CreateDIBSection failed");
    }
    let pixels: Vec<u8> = (0..HEIGHT).flat_map(|y| (0..WIDTH).flat_map(move |x| pattern(x, y).to_le_bytes())).collect();
    mem.write_bytes(bits, &pixels)?;
    let memdc = call_import(&mut cpu, "gdi32", "CreateCompatibleDC", &[0]);
    call_import(&mut cpu, "gdi32", "SelectObject", &[memdc, dib]);

    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let moves = Arc::new(AtomicU32::new(0));
    let guest = ClosureGuest::new();
    {
        let events = events.clone();
        let moves = moves.clone();
        guest.bind(WNDPROC, 4, CallConv::Stdcall, move |cpu: &mut Cpu, a| {
            let (hwnd, msg, wparam, lparam) = (a[0], a[1], a[2], a[3]);
            match msg {
                u::WM_MOUSEMOVE => {
                    moves.fetch_add(1, Ordering::Relaxed);
                }
                _ => {
                    if let Some(name) = message_name(msg) {
                        let line = match msg {
                            u::WM_CHAR => format!("{name} {:?}", char::from(wparam as u8)),
                            u::WM_KEYDOWN | u::WM_KEYUP | u::WM_SYSKEYDOWN | u::WM_SYSKEYUP => {
                                format!("{name} vk={wparam:#04x} scan={:#04x}", (lparam >> 16) & 0x1FF)
                            }
                            _ => format!("{name} wParam={wparam:#x} lParam={lparam:#x}"),
                        };
                        events.lock().unwrap().push(line);
                    }
                }
            }
            match msg {
                u::WM_PAINT => {
                    // The PAINTSTRUCT lives in this "function's" stack frame.
                    let esp = cpu.regs[crate::cpu::ESP];
                    let ps = esp - 0x80;
                    cpu.regs[crate::cpu::ESP] = ps;
                    let hdc = call_import(cpu, "user32", "BeginPaint", &[hwnd, ps]);
                    call_import(cpu, "gdi32", "BitBlt", &[hdc, 0, 0, WIDTH as u32, HEIGHT as u32, memdc, 0, 0, 0x00CC_0020]);
                    call_import(cpu, "user32", "EndPaint", &[hwnd, ps]);
                    cpu.regs[crate::cpu::ESP] = esp;
                    0
                }
                u::WM_DESTROY => {
                    call_import(cpu, "user32", "PostQuitMessage", &[0]);
                    0
                }
                _ => call_import(cpu, "user32", "DefWindowProcA", a),
            }
        });
    }
    process.set_guest_invoker(guest);

    let class_name = cstr(&mut scratch, "XiiiRecompWindowTest")?;
    let title = cstr(&mut scratch, "xiii-recomp window-test")?;
    let wc = scratch.alloc(40);
    let arrow = call_import(&mut cpu, "user32", "LoadCursorA", &[0, 32512]);
    let fields = [u::CS_DBLCLKS, WNDPROC, 0, 0, 0, 0, arrow, 0, 0, class_name];
    mem.write_bytes(wc, &fields.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>())?;
    if call_import(&mut cpu, "user32", "RegisterClassA", &[wc]) == 0 {
        bail!("RegisterClassA failed");
    }
    let rect = scratch.alloc(16);
    mem.write_bytes(rect, &[0u32, 0, WIDTH as u32, HEIGHT as u32].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>())?;
    let style = u::WS_OVERLAPPEDWINDOW;
    call_import(&mut cpu, "user32", "AdjustWindowRect", &[rect, style, 0]);
    let r = u::Rect::read(mem, rect)?;
    let hwnd = call_import(
        &mut cpu,
        "user32",
        "CreateWindowExA",
        &[0, class_name, title, style | u::WS_VISIBLE, 120, 120, r.width() as u32, r.height() as u32, 0, 0, 0, 0],
    );
    if hwnd == 0 {
        bail!("CreateWindowExA failed");
    }
    call_import(&mut cpu, "user32", "UpdateWindow", &[hwnd]);
    std::thread::sleep(Duration::from_millis(100));
    match host::window_number(hwnd) {
        Some(n) => println!("window-test: window {hwnd:#x} created ({WIDTH}x{HEIGHT} client area), host window number {n}"),
        None => println!("window-test: window {hwnd:#x} created, but no host window exists"),
    }

    // DirectInput mouse, as WinDrv sets it up: buffered relative axes.
    let device = dinput_mouse(&process, &mut cpu, &mut scratch, hwnd).context("DirectInput setup")?;

    let msg = scratch.alloc(28);
    let data = scratch.alloc(20 * 64);
    let count = scratch.alloc(4);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(seconds);
    let (mut dx, mut dy, mut buttons) = (0i64, 0i64, 0u32);
    let mut last_report = Instant::now();
    let mut quit = false;
    while Instant::now() < deadline && !quit {
        while call_import(&mut cpu, "user32", "PeekMessageA", &[msg, 0, 0, 0, u::PM_REMOVE]) != 0 {
            let m = Msg::read(mem, msg)?;
            if m.message == u::WM_QUIT {
                quit = true;
                break;
            }
            call_import(&mut cpu, "user32", "TranslateMessage", &[msg]);
            call_import(&mut cpu, "user32", "DispatchMessageA", &[msg]);
        }
        if let Some(device) = device {
            let vtable = mem.read_u32(device)?;
            mem.write_u32(count, 64)?;
            let get_data = mem.read_u32(vtable + 4 * 10)?;
            let hr = call(&process, &mut cpu, get_data, &[device, 20, data, count, 0], CallConv::Stdcall);
            if hr == dinput8::DI_OK || hr == dinput8::DI_BUFFEROVERFLOW {
                for i in 0..mem.read_u32(count)? {
                    let at = data + 20 * i;
                    let (ofs, value) = (mem.read_u32(at)?, mem.read_u32(at + 4)? as i32);
                    match ofs {
                        0 => dx += i64::from(value),
                        4 => dy += i64::from(value),
                        12..=15 => buttons += 1,
                        _ => {}
                    }
                }
            } else if hr == dinput8::DIERR_INPUTLOST || hr == dinput8::DIERR_NOTACQUIRED {
                let acquire = mem.read_u32(vtable + 4 * 7)?;
                call(&process, &mut cpu, acquire, &[device], CallConv::Stdcall);
            }
        }
        for line in events.lock().unwrap().drain(..) {
            println!("[{:6.3}s] {line}", start.elapsed().as_secs_f64());
        }
        if last_report.elapsed() >= Duration::from_millis(500) {
            let n = moves.swap(0, Ordering::Relaxed);
            if n > 0 || dx != 0 || dy != 0 || buttons > 0 {
                println!(
                    "[{:6.3}s] {n} WM_MOUSEMOVE; DirectInput mouse dx={dx} dy={dy} button events={buttons}",
                    start.elapsed().as_secs_f64()
                );
                (dx, dy, buttons) = (0, 0, 0);
            }
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("window-test: {} GDI frame(s) shown in the host window", host::presented_frames(hwnd));
    if !quit {
        call_import(&mut cpu, "user32", "DestroyWindow", &[hwnd]);
    }
    for line in events.lock().unwrap().drain(..) {
        println!("[{:6.3}s] {line}", start.elapsed().as_secs_f64());
    }
    println!("window-test: done after {:.1}s", start.elapsed().as_secs_f64());
    Ok(())
}

/// Creates and acquires a buffered DirectInput mouse; `None` when it
/// cannot be acquired (the window is not in front).
fn dinput_mouse(process: &Arc<Process>, cpu: &mut Cpu, scratch: &mut Scratch, hwnd: u32) -> Result<Option<u32>> {
    let mem = &process.mem;
    let iid = scratch.alloc(16);
    mem.write_bytes(iid, &dinput8::IID_IDIRECTINPUT8A)?;
    let out = scratch.alloc(4);
    if call_import(cpu, "dinput8", "DirectInput8Create", &[0, 0x0800, iid, out, 0]) != 0 {
        bail!("DirectInput8Create failed");
    }
    let di = mem.read_u32(out)?;
    let method = |obj: u32, index: u32| -> Result<u32> { Ok(mem.read_u32(mem.read_u32(obj)? + 4 * index)?) };
    let guid = scratch.alloc(16);
    mem.write_bytes(guid, &dinput8::GUID_SYSMOUSE)?;
    if call(process, cpu, method(di, 3)?, &[di, guid, out, 0], CallConv::Stdcall) != 0 {
        bail!("CreateDevice(GUID_SysMouse) failed");
    }
    let device = mem.read_u32(out)?;
    // c_dfDIMouse: X, Y, Z axes and four buttons, any instance.
    let objects = scratch.alloc(7 * 16);
    for i in 0..7u32 {
        let (ofs, kind) = if i < 3 { (4 * i, 0x00FF_FF03) } else { (12 + (i - 3), 0x80FF_FF0C) };
        let entry: Vec<u8> = [0u32, ofs, kind, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        mem.write_bytes(objects + 16 * i, &entry)?;
    }
    let format = scratch.alloc(24);
    let df: Vec<u8> = [24u32, 16, 2, 16, 7, objects].iter().flat_map(|v| v.to_le_bytes()).collect();
    mem.write_bytes(format, &df)?;
    if call(process, cpu, method(device, 11)?, &[device, format], CallConv::Stdcall) != 0 {
        bail!("SetDataFormat failed");
    }
    let prop = scratch.alloc(20);
    let header: Vec<u8> = [20u32, 16, 0, 0, 64].iter().flat_map(|v| v.to_le_bytes()).collect();
    mem.write_bytes(prop, &header)?;
    call(process, cpu, method(device, 6)?, &[device, 1, prop], CallConv::Stdcall);
    call(process, cpu, method(device, 13)?, &[device, hwnd, 6], CallConv::Stdcall);
    let hr = call(process, cpu, method(device, 7)?, &[device], CallConv::Stdcall);
    println!("window-test: DirectInput mouse acquire -> {hr:#x}");
    Ok(Some(device))
}
