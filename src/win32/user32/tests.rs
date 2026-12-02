use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::cpu::Cpu;
use crate::host::{HostEvent, keymap};
use crate::win32::abi::Ctx;
use crate::win32::guest_call::{CallConv, ClosureGuest, call_import};
use crate::win32::testing::TestEnv;
use crate::win32::thread::ThreadState;

type Log = Arc<Mutex<Vec<(u32, u32, u32, u32)>>>;

/// Address of the recording window procedure.
const PROC: u32 = 0x7300_0000;

/// A process whose window procedure at `PROC` records every message and
/// passes it to `DefWindowProcA`.
fn setup() -> (TestEnv, Arc<ClosureGuest>, Log) {
    let env = TestEnv::new();
    let guest = ClosureGuest::new();
    let log: Log = Arc::default();
    let l = log.clone();
    guest.bind(PROC, 4, CallConv::Stdcall, move |cpu, a| {
        l.lock().unwrap().push((a[0], a[1], a[2], a[3]));
        call_import(cpu, "user32", "DefWindowProcA", a)
    });
    env.process.set_guest_invoker(guest.clone());
    (env, guest, log)
}

fn register_class(env: &mut TestEnv, name: &str, proc_: u32, cls_extra: u32, wnd_extra: u32, style: u32) -> u32 {
    let wc = env.alloc(48);
    let name = env.cstr(name);
    let fields = [48, style, proc_, cls_extra, wnd_extra, 0, 0, 0, 6, 0, name, 0];
    let bytes: Vec<u8> = fields.iter().flat_map(|v: &u32| v.to_le_bytes()).collect();
    env.mem().write_bytes(wc, &bytes).unwrap();
    env.call("user32", "RegisterClassExA", &[wc])
}

#[allow(clippy::too_many_arguments)]
fn create(env: &mut TestEnv, class: &str, title: &str, style: u32, rect: (i32, i32, i32, i32), parent: u32, menu: u32, param: u32) -> u32 {
    let class = env.cstr(class);
    let title = env.cstr(title);
    let (x, y, w, h) = rect;
    env.call(
        "user32",
        "CreateWindowExA",
        &[0, class, title, style, x as u32, y as u32, w as u32, h as u32, parent, menu, 0, param],
    )
}

fn messages(log: &Log) -> Vec<u32> {
    log.lock().unwrap().iter().map(|m| m.1).collect()
}

fn take(log: &Log) -> Vec<(u32, u32, u32, u32)> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// Feeds host events as the input pump would.
fn pump(env: &mut TestEnv, events: Vec<HostEvent>) {
    let ctx = unsafe { Ctx::from_raw(&mut *env.cpu as *mut Cpu, "test") };
    input::pump_events(&ctx, events);
}

fn peek(env: &mut TestEnv) -> Option<Msg> {
    let msg = env.alloc(28);
    (env.call("user32", "PeekMessageA", &[msg, 0, 0, 0, PM_REMOVE]) != 0).then(|| Msg::read(env.mem(), msg).unwrap())
}

#[test]
fn classes_and_window_longs() {
    let (mut env, _, _) = setup();
    let atom = register_class(&mut env, "TestClass", PROC, 8, 12, 0);
    assert!(atom >= 0xC000);
    assert_eq!(register_class(&mut env, "testclass", PROC, 0, 0, 0), 0);
    assert_eq!(env.last_error(), ERROR_CLASS_ALREADY_EXISTS);
    let info = env.alloc(48);
    env.mem().write_u32(info, 48).unwrap();
    let name = env.cstr("TESTCLASS");
    assert_eq!(env.call("user32", "GetClassInfoExA", &[0, name, info]), atom);
    assert_eq!(env.u32_at(info + 8), PROC);
    assert_eq!(env.u32_at(info + 16), 12);
    // A system class resolves to a host window procedure.
    let button = env.cstr("BUTTON");
    assert_ne!(env.call("user32", "GetClassInfoExA", &[0, button, info]), 0);
    assert!(env.process.host_fn_at(env.u32_at(info + 8)).is_some());

    let hwnd = create(&mut env, "TestClass", "w", WS_OVERLAPPEDWINDOW, (10, 10, 200, 100), 0, 0, 0);
    assert_ne!(hwnd, 0);
    assert_eq!(env.call("user32", "SetWindowLongA", &[hwnd, 0, 0x1111]), 0);
    assert_eq!(env.call("user32", "SetWindowLongA", &[hwnd, 8, 0x2222]), 0);
    assert_eq!(env.call("user32", "GetWindowLongA", &[hwnd, 0]), 0x1111);
    assert_eq!(env.call("user32", "GetWindowLongA", &[hwnd, 8]), 0x2222);
    assert_eq!(env.call("user32", "GetWindowLongA", &[hwnd, 9]), 0);
    assert_eq!(env.last_error(), ERROR_INVALID_INDEX);
    assert_eq!(env.call("user32", "SetWindowLongA", &[hwnd, GWL_USERDATA as u32, 77]), 0);
    assert_eq!(env.call("user32", "GetWindowLongA", &[hwnd, GWL_USERDATA as u32]), 77);
    assert_eq!(env.call("user32", "GetWindowLongA", &[hwnd, GWL_WNDPROC as u32]), PROC);
    assert_eq!(env.call("user32", "GetClassLongA", &[hwnd, GCL_CBWNDEXTRA as u32]), 12);
    assert_eq!(env.call("user32", "SetClassLongA", &[hwnd, 4, 5]), 0);
    assert_eq!(env.call("user32", "GetClassLongA", &[hwnd, 4]), 5);
    assert_eq!(env.call("user32", "GetClassLongA", &[hwnd, GCW_ATOM as u32]), atom);
    let style = env.call("user32", "GetWindowLongA", &[hwnd, GWL_STYLE as u32]);
    assert_eq!(style & WS_CAPTION, WS_CAPTION);
    let class = env.cstr("TestClass");
    assert_eq!(env.call("user32", "UnregisterClassA", &[class, 0]), 0);
    assert_eq!(env.last_error(), ERROR_CLASS_HAS_WINDOWS);
    assert_eq!(env.call("user32", "DestroyWindow", &[hwnd]), 1);
    assert_eq!(env.call("user32", "UnregisterClassA", &[class, 0]), 1);
}

#[test]
fn creation_sends_messages_in_windows_order() {
    let (mut env, guest, log) = setup();
    register_class(&mut env, "Order", PROC, 0, 0, 0);
    let seen_param = Arc::new(Mutex::new(None));
    let s = seen_param.clone();
    guest.bind(PROC + 0x10, 4, CallConv::Stdcall, move |cpu, a| {
        if a[1] == WM_NCCREATE {
            let process = unsafe { &*cpu.process.cast::<crate::win32::Process>() };
            *s.lock().unwrap() = Some(process.mem.read_u32(a[3]).unwrap());
        }
        call_import(cpu, "user32", "DefWindowProcA", a)
    });
    register_class(&mut env, "Param", PROC + 0x10, 0, 0, 0);
    let hwnd = create(&mut env, "Order", "Title", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (50, 60, 300, 200), 0, 0, 0);
    assert_eq!(
        messages(&log),
        vec![
            WM_GETMINMAXINFO,
            WM_NCCREATE,
            WM_NCCALCSIZE,
            WM_CREATE,
            WM_SIZE,
            WM_MOVE,
            WM_SHOWWINDOW,
            WM_WINDOWPOSCHANGING,
            WM_ACTIVATEAPP,
            WM_NCACTIVATE,
            WM_ACTIVATE,
            WM_SETFOCUS,
            WM_WINDOWPOSCHANGED,
        ]
    );
    let log_now = take(&log);
    let size = log_now.iter().find(|m| m.1 == WM_SIZE).unwrap();
    assert_eq!(size.3, make_long(300 - 8, 200 - 27));
    let mv = log_now.iter().find(|m| m.1 == WM_MOVE).unwrap();
    assert_eq!(mv.3, make_long(54, 60 + 23));
    let text = env.alloc(32);
    assert_eq!(env.call("user32", "GetWindowTextA", &[hwnd, text, 32]), 5);
    assert_eq!(env.read_cstr(text), "Title");
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), hwnd);
    assert_eq!(env.call("user32", "GetFocus", &[]), hwnd);
    assert_eq!(env.call("user32", "IsWindowVisible", &[hwnd]), 1);

    create(&mut env, "Param", "", WS_POPUP, (0, 0, 10, 10), 0, 0, 0xFEED);
    assert_eq!(*seen_param.lock().unwrap(), Some(0xFEED));

    // A hidden child: no activation, WM_PARENTNOTIFY to the parent.
    take(&log);
    let child = create(&mut env, "Order", "", WS_CHILD, (5, 5, 20, 20), hwnd, 42, 0);
    let msgs = take(&log);
    assert_eq!(
        msgs.iter().map(|m| m.1).collect::<Vec<_>>(),
        vec![WM_NCCREATE, WM_NCCALCSIZE, WM_CREATE, WM_SIZE, WM_MOVE, WM_PARENTNOTIFY]
    );
    assert_eq!(msgs.last().unwrap().0, hwnd);
    assert_eq!(env.call("user32", "GetDlgCtrlID", &[child]), 42);
    assert_eq!(env.call("user32", "GetParent", &[child]), hwnd);
    assert_eq!(env.call("user32", "GetWindow", &[hwnd, GW_CHILD]), child);
}

#[test]
fn destruction_order_and_cleanup() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "D", PROC, 0, 0, 0);
    let parent = create(&mut env, "D", "", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (0, 0, 100, 100), 0, 0, 0);
    let child = create(&mut env, "D", "", WS_CHILD | WS_VISIBLE, (0, 0, 10, 10), parent, 1, 0);
    env.call("user32", "SetFocus", &[child]);
    let timer = env.call("user32", "SetTimer", &[child, 7, 1000, 0]);
    assert_eq!(timer, 7);
    take(&log);
    assert_eq!(env.call("user32", "DestroyWindow", &[parent]), 1);
    let msgs: Vec<(u32, u32)> = take(&log).iter().map(|m| (m.0, m.1)).filter(|m| matches!(m.1, WM_DESTROY | WM_NCDESTROY)).collect();
    assert_eq!(msgs, vec![(parent, WM_DESTROY), (child, WM_DESTROY), (child, WM_NCDESTROY), (parent, WM_NCDESTROY)]);
    assert_eq!(env.call("user32", "IsWindow", &[parent]), 0);
    assert_eq!(env.call("user32", "IsWindow", &[child]), 0);
    assert_eq!(env.call("user32", "GetFocus", &[]), 0);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), 0);
    assert_eq!(env.call("user32", "KillTimer", &[child, 7]), 0);
    assert_eq!(env.call("user32", "DestroyWindow", &[parent]), 0);
    assert_eq!(env.last_error(), ERROR_INVALID_WINDOW_HANDLE);
}

#[test]
fn rectangles_and_coordinate_mapping() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "R", PROC, 0, 0, 0);
    let rect = env.alloc(16);
    Rect::new(0, 0, 640, 480).write(env.mem(), rect).unwrap();
    env.call("user32", "AdjustWindowRect", &[rect, WS_OVERLAPPEDWINDOW, 0]);
    assert_eq!(Rect::read(env.mem(), rect).unwrap(), Rect::new(-4, -23, 644, 484));
    Rect::new(0, 0, 640, 480).write(env.mem(), rect).unwrap();
    env.call("user32", "AdjustWindowRectEx", &[rect, WS_POPUP, 0, 0]);
    assert_eq!(Rect::read(env.mem(), rect).unwrap(), Rect::new(0, 0, 640, 480));

    let top = create(&mut env, "R", "", WS_OVERLAPPEDWINDOW, (100, 50, 648, 507), 0, 0, 0);
    env.call("user32", "GetClientRect", &[top, rect]);
    assert_eq!(Rect::read(env.mem(), rect).unwrap(), Rect::new(0, 0, 640, 480));
    env.call("user32", "GetWindowRect", &[top, rect]);
    assert_eq!(Rect::read(env.mem(), rect).unwrap(), Rect::new(100, 50, 748, 557));
    let child = create(&mut env, "R", "", WS_CHILD, (10, 20, 30, 40), top, 1, 0);
    let pt = env.alloc(8);
    env.mem().write_u32(pt, 1).unwrap();
    env.mem().write_u32(pt + 4, 2).unwrap();
    env.call("user32", "ClientToScreen", &[child, pt]);
    assert_eq!((env.u32_at(pt), env.u32_at(pt + 4)), (104 + 10 + 1, 73 + 20 + 2));
    env.call("user32", "ScreenToClient", &[top, pt]);
    assert_eq!((env.u32_at(pt), env.u32_at(pt + 4)), (11, 22));
    assert_eq!(env.call("user32", "MapWindowPoints", &[child, top, pt, 1]), make_long(10, 20));
    assert_eq!((env.u32_at(pt), env.u32_at(pt + 4)), (21, 42));
    // Resizing sends WM_SIZE with the new client size, moving WM_MOVE.
    take(&log);
    env.call("user32", "SetWindowPos", &[top, 0, 0, 0, 408, 327, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE]);
    let msgs = take(&log);
    let size = msgs.iter().find(|m| m.0 == top && m.1 == WM_SIZE).unwrap();
    assert_eq!(size.3, make_long(400, 300));
    assert!(!msgs.iter().any(|m| m.1 == WM_MOVE));
    env.call("user32", "MoveWindow", &[top, 0, 0, 408, 327, 1]);
    let msgs = take(&log);
    assert_eq!(msgs.iter().find(|m| m.1 == WM_MOVE).unwrap().3, make_long(4, 23));
    assert!(!msgs.iter().any(|m| m.1 == WM_SIZE));
    // Maximize fills the screen with the frame outside; restore returns.
    env.call("user32", "ShowWindow", &[top, SW_SHOWMAXIMIZED]);
    env.call("user32", "GetClientRect", &[top, rect]);
    let mode = env.process.ui.user.lock().unwrap().mode;
    assert_eq!(Rect::read(env.mem(), rect).unwrap(), Rect::new(0, 0, mode.width as i32, mode.height as i32));
    assert_eq!(env.call("user32", "IsZoomed", &[top]), 1);
    env.call("user32", "ShowWindow", &[top, SW_RESTORE]);
    env.call("user32", "GetWindowRect", &[top, rect]);
    assert_eq!(Rect::read(env.mem(), rect).unwrap(), Rect::new(0, 0, 408, 327));
    // Rect helpers.
    let a = env.alloc(16);
    Rect::new(0, 0, 10, 10).write(env.mem(), a).unwrap();
    Rect::new(5, 5, 20, 20).write(env.mem(), rect).unwrap();
    let out = env.alloc(16);
    assert_eq!(env.call("user32", "IntersectRect", &[out, a, rect]), 1);
    assert_eq!(Rect::read(env.mem(), out).unwrap(), Rect::new(5, 5, 10, 10));
    env.call("user32", "OffsetRect", &[out, (-5i32) as u32, 2]);
    assert_eq!(Rect::read(env.mem(), out).unwrap(), Rect::new(0, 7, 5, 12));
    env.call("user32", "CopyRect", &[a, out]);
    assert_eq!(env.call("user32", "EqualRect", &[a, out]), 1);
}

#[test]
fn queue_priorities_and_filters() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "Q", PROC, 0, 0, 0);
    let hwnd = create(&mut env, "Q", "", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (0, 0, 100, 100), 0, 0, 0);
    // The window is invalid after showing: WM_PAINT comes after posted messages.
    env.call("user32", "PostMessageA", &[hwnd, WM_USER + 1, 1, 0]);
    env.call("user32", "PostMessageA", &[hwnd, WM_USER + 2, 2, 0]);
    let me = {
        let ctx = unsafe { Ctx::from_raw(&mut *env.cpu as *mut Cpu, "test") };
        ctx.thread_id()
    };
    env.call("user32", "PostThreadMessageA", &[me, WM_APP, 3, 4]);
    let msg = env.alloc(28);
    // Range filter skips WM_USER + 1.
    assert_eq!(env.call("user32", "PeekMessageA", &[msg, 0, WM_USER + 2, WM_USER + 2, PM_REMOVE]), 1);
    assert_eq!(Msg::read(env.mem(), msg).unwrap().wparam, 2);
    // PM_NOREMOVE leaves it.
    assert_eq!(env.call("user32", "PeekMessageA", &[msg, 0, 0, 0, PM_NOREMOVE]), 1);
    assert_eq!(Msg::read(env.mem(), msg).unwrap().message, WM_USER + 1);
    assert_eq!(peek(&mut env).unwrap().message, WM_USER + 1);
    // Thread messages carry no window and pass the -1 filter.
    assert_eq!(env.call("user32", "PeekMessageA", &[msg, 0xFFFF_FFFF, 0, 0, PM_REMOVE]), 1);
    let m = Msg::read(env.mem(), msg).unwrap();
    assert_eq!((m.hwnd, m.message, m.wparam, m.lparam), (0, WM_APP, 3, 4));
    env.call("user32", "PostQuitMessage", &[9]);
    env.call("user32", "PostMessageA", &[hwnd, WM_USER + 3, 0, 0]);
    assert_eq!(peek(&mut env).unwrap().message, WM_USER + 3);
    // WM_QUIT before WM_PAINT; GetMessage returns 0 for it.
    assert_eq!(env.call("user32", "GetMessageA", &[msg, 0, 0, 0]), 0);
    assert_eq!(Msg::read(env.mem(), msg).unwrap().wparam, 9);
    // Then WM_PAINT, until the window is validated by BeginPaint.
    let m = peek(&mut env).unwrap();
    assert_eq!((m.hwnd, m.message), (hwnd, WM_PAINT));
    take(&log);
    let at = msg_with(&mut env, m);
    env.call("user32", "DispatchMessageA", &[at]);
    assert_eq!(messages(&log), vec![WM_PAINT, WM_ERASEBKGND]);
    assert!(peek(&mut env).is_none());
    // InvalidateRect brings it back; ValidateRect removes it.
    let r = env.alloc(16);
    Rect::new(1, 1, 5, 5).write(env.mem(), r).unwrap();
    env.call("user32", "InvalidateRect", &[hwnd, r, 0]);
    let upd = env.alloc(16);
    assert_eq!(env.call("user32", "GetUpdateRect", &[hwnd, upd, 0]), 1);
    assert_eq!(Rect::read(env.mem(), upd).unwrap(), Rect::new(1, 1, 5, 5));
    env.call("user32", "ValidateRect", &[hwnd, 0]);
    assert!(peek(&mut env).is_none());
    env.call("user32", "InvalidateRect", &[hwnd, 0, 1]);
    take(&log);
    env.call("user32", "UpdateWindow", &[hwnd]);
    assert_eq!(messages(&log), vec![WM_PAINT, WM_ERASEBKGND]);
    // Invalid window handles.
    assert_eq!(env.call("user32", "PostMessageA", &[0xDEAD, 1, 0, 0]), 0);
    assert_eq!(env.last_error(), ERROR_INVALID_WINDOW_HANDLE);
    assert_eq!(env.call("user32", "GetMessageA", &[msg, 0xDEAD, 0, 0]), u32::MAX);
}

/// Retrieves and dispatches everything pending (painting validates).
fn drain(env: &mut TestEnv) {
    let msg = env.alloc(28);
    let mut n = 0;
    while env.call("user32", "PeekMessageA", &[msg, 0, 0, 0, PM_REMOVE]) != 0 {
        env.call("user32", "DispatchMessageA", &[msg]);
        n += 1;
        assert!(n < 100, "queue does not drain");
    }
}

fn msg_with(env: &mut TestEnv, m: Msg) -> u32 {
    let at = env.alloc(28);
    m.write(env.mem(), at).unwrap();
    at
}

#[test]
fn timers_fire_in_order_and_call_procedures() {
    let (mut env, guest, log) = setup();
    register_class(&mut env, "T", PROC, 0, 0, 0);
    let hwnd = create(&mut env, "T", "", WS_POPUP, (0, 0, 10, 10), 0, 0, 0);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let c = calls.clone();
    guest.bind(0x7300_1000, 4, CallConv::Stdcall, move |_, a| {
        c.lock().unwrap().push((a[0], a[1], a[2]));
        0
    });
    assert_eq!(env.call("user32", "SetTimer", &[hwnd, 5, 10, 0]), 5);
    let thread_timer = env.call("user32", "SetTimer", &[0, 0, 10, 0x7300_1000]);
    assert_ne!(thread_timer, 0);
    let msg = env.alloc(28);
    let start = Instant::now();
    let mut window_timer = false;
    let mut proc_timer = false;
    while !(window_timer && proc_timer) {
        assert!(start.elapsed() < Duration::from_secs(5), "timers did not fire");
        assert_eq!(env.call("user32", "GetMessageA", &[msg, 0, 0, 0]), 1);
        let m = Msg::read(env.mem(), msg).unwrap();
        assert_eq!(m.message, WM_TIMER);
        env.call("user32", "DispatchMessageA", &[msg]);
        if m.hwnd == hwnd {
            assert_eq!(m.wparam, 5);
            window_timer = true;
        } else {
            assert_eq!(m.lparam, 0x7300_1000);
            proc_timer = true;
        }
    }
    assert!(log.lock().unwrap().iter().any(|m| m.1 == WM_TIMER && m.2 == 5));
    assert_eq!(calls.lock().unwrap()[0].1, WM_TIMER);
    assert_eq!(env.call("user32", "KillTimer", &[hwnd, 5]), 1);
    assert_eq!(env.call("user32", "KillTimer", &[0, thread_timer]), 1);
    std::thread::sleep(Duration::from_millis(30));
    assert!(peek(&mut env).is_none());
}

/// A guest CPU moved to another host thread.
struct SendCpu(Box<Cpu>);
unsafe impl Send for SendCpu {}

fn spawn_thread(env: &TestEnv) -> (u32, SendCpu) {
    let (tid, cpu) = env.process.new_thread(0, 0, 0x2_0000, false).unwrap();
    env.process.threads.lock().unwrap().records.get_mut(&tid).unwrap().state = ThreadState::Running;
    (tid, SendCpu(cpu))
}

#[test]
fn sending_across_threads() {
    let (mut env, guest, _) = setup();
    guest.bind(0x7300_2000, 4, CallConv::Stdcall, move |cpu, a| match a[1] {
        m if m == WM_USER => a[2] * 2,
        _ => call_import(cpu, "user32", "DefWindowProcA", a),
    });
    register_class(&mut env, "X", 0x7300_2000, 0, 0, 0);
    let class = env.cstr("X");
    let (tid, cpu) = spawn_thread(&env);
    let (tx, rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let mut cpu = cpu;
        let hwnd = call_import(&mut cpu.0, "user32", "CreateWindowExA", &[0, class, 0, WS_POPUP, 0, 0, 10, 10, 0, 0, 0, 0]);
        tx.send(hwnd).unwrap();
        // Do not pump until told to, so that a timed send expires.
        go_rx.recv().unwrap();
        let process = unsafe { &*cpu.0.process.cast::<crate::win32::Process>() };
        let msg = process.mem.alloc(0, 0x1000, crate::mem::MEM_COMMIT | crate::mem::MEM_RESERVE, crate::mem::PAGE_READWRITE).unwrap();
        while call_import(&mut cpu.0, "user32", "GetMessageA", &[msg, 0, 0, 0]) != 0 {
            call_import(&mut cpu.0, "user32", "DispatchMessageA", &[msg]);
        }
        process.mem.read_u32(msg + 8).unwrap()
    });
    let hwnd = rx.recv().unwrap();
    assert_ne!(hwnd, 0);
    let result = env.alloc(4);
    assert_eq!(env.call("user32", "SendMessageTimeoutA", &[hwnd, WM_USER, 21, 0, 0, 50, result]), 0);
    assert_eq!(env.last_error(), ERROR_TIMEOUT);
    go_tx.send(()).unwrap();
    assert_eq!(env.call("user32", "SendMessageA", &[hwnd, WM_USER, 21, 0]), 42);
    assert_eq!(env.call("user32", "SendMessageTimeoutA", &[hwnd, WM_USER, 5, 0, 0, 1000, result]), 1);
    assert_eq!(env.u32_at(result), 10);
    // Window text across threads goes through WM_GETTEXT on the owner.
    let text = env.cstr("remote");
    assert_eq!(env.call("user32", "SetWindowTextA", &[hwnd, text]), 1);
    let buf = env.alloc(16);
    assert_eq!(env.call("user32", "GetWindowTextA", &[hwnd, buf, 16]), 6);
    assert_eq!(env.read_cstr(buf), "remote");
    let pid = env.alloc(4);
    assert_eq!(env.call("user32", "GetWindowThreadProcessId", &[hwnd, pid]), tid);
    assert_eq!(env.u32_at(pid), env.call("kernel32", "GetCurrentProcessId", &[]));
    assert_eq!(env.call("user32", "PostThreadMessageA", &[tid, WM_QUIT, 77, 0]), 1);
    assert_eq!(worker.join().unwrap(), 77);
    // When the thread exits its windows go away.
    env.process.thread_exited(tid, 0);
    assert_eq!(env.call("user32", "IsWindow", &[hwnd]), 0);
    assert_eq!(env.call("user32", "PostThreadMessageA", &[0x7777, 1, 0, 0]), 0);
}

fn key(code: u16) -> keymap::Key {
    keymap::from_mac(code).unwrap()
}

#[test]
fn keyboard_messages_and_translation() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "K", PROC, 0, 0, 0);
    let hwnd = create(&mut env, "K", "", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (0, 0, 100, 100), 0, 0, 0);
    drain(&mut env);
    pump(&mut env, vec![HostEvent::Key { hwnd, key: key(0x00), down: true, repeat: false, text: "a".into() }]);
    assert_eq!(env.call("user32", "GetAsyncKeyState", &[0x41]), 0xFFFF_8001);
    assert_eq!(env.call("user32", "GetAsyncKeyState", &[0x41]), 0xFFFF_8000);
    let m = peek(&mut env).unwrap();
    assert_eq!((m.hwnd, m.message, m.wparam, m.lparam), (hwnd, WM_KEYDOWN, 0x41, 0x001E_0001));
    assert_eq!(env.call("user32", "GetKeyState", &[0x41]) & 0x8000, 0x8000);
    let at = msg_with(&mut env, m);
    assert_eq!(env.call("user32", "TranslateMessage", &[at]), 1);
    let c = peek(&mut env).unwrap();
    assert_eq!((c.message, c.wparam), (WM_CHAR, u32::from(b'a')));
    take(&log);
    let at = msg_with(&mut env, c);
    env.call("user32", "DispatchMessageA", &[at]);
    assert_eq!(take(&log)[0], (hwnd, WM_CHAR, 0x61, 0x001E_0001));
    // Auto-repeat sets the previous-state bit.
    pump(&mut env, vec![HostEvent::Key { hwnd, key: key(0x00), down: true, repeat: true, text: "a".into() }]);
    assert_eq!(peek(&mut env).unwrap().lparam, 0x401E_0001);
    pump(&mut env, vec![HostEvent::Key { hwnd, key: key(0x00), down: false, repeat: false, text: String::new() }]);
    let up = peek(&mut env).unwrap();
    assert_eq!((up.message, up.lparam), (WM_KEYUP, 0xC01E_0001));
    assert_eq!(env.call("user32", "GetKeyState", &[0x41]) & 0x8000, 0);
    // Without host text the US layout applies, with shift.
    pump(
        &mut env,
        vec![
            HostEvent::Key { hwnd, key: key(0x38), down: true, repeat: false, text: String::new() },
            HostEvent::Key { hwnd, key: key(0x12), down: true, repeat: false, text: String::new() },
        ],
    );
    let shift = peek(&mut env).unwrap();
    assert_eq!(shift.wparam, u32::from(keymap::VK_SHIFT));
    assert_eq!(env.call("user32", "GetKeyState", &[u32::from(keymap::VK_LSHIFT)]) & 0x8000, 0x8000);
    assert_eq!(env.call("user32", "GetAsyncKeyState", &[u32::from(keymap::VK_RSHIFT)]), 0);
    let one = peek(&mut env).unwrap();
    let at = msg_with(&mut env, one);
    env.call("user32", "TranslateMessage", &[at]);
    assert_eq!(peek(&mut env).unwrap().wparam, u32::from(b'!'));
    // Alt makes system keys; extended keys set bit 24.
    pump(
        &mut env,
        vec![
            HostEvent::Key { hwnd, key: key(0x38), down: false, repeat: false, text: String::new() },
            HostEvent::Key { hwnd, key: key(0x3A), down: true, repeat: false, text: String::new() },
            HostEvent::Key { hwnd, key: key(0x7E), down: true, repeat: false, text: String::new() },
        ],
    );
    peek(&mut env).unwrap();
    let alt = peek(&mut env).unwrap();
    assert_eq!((alt.message, alt.wparam), (WM_SYSKEYDOWN, u32::from(keymap::VK_MENU)));
    let up_arrow = peek(&mut env).unwrap();
    assert_eq!(up_arrow.message, WM_SYSKEYDOWN);
    assert_eq!(up_arrow.lparam, 1 | (0x48 << 16) | (1 << 24) | (1 << 29));
    // Hot keys swallow their key.
    pump(&mut env, vec![HostEvent::Key { hwnd, key: key(0x3A), down: false, repeat: false, text: String::new() }]);
    peek(&mut env).unwrap();
    assert_eq!(env.call("user32", "RegisterHotKey", &[hwnd, 3, 1, 0x1B]), 1);
    assert_eq!(env.call("user32", "RegisterHotKey", &[hwnd, 4, 1, 0x1B]), 0);
    pump(
        &mut env,
        vec![
            HostEvent::Key { hwnd, key: key(0x3A), down: true, repeat: false, text: String::new() },
            HostEvent::Key { hwnd, key: key(0x35), down: true, repeat: false, text: String::new() },
        ],
    );
    peek(&mut env).unwrap();
    let hot = peek(&mut env).unwrap();
    assert_eq!((hot.message, hot.wparam), (WM_HOTKEY, 3));
    assert_eq!(env.call("user32", "UnregisterHotKey", &[hwnd, 3]), 1);
    // Keyboard state round trip and key mapping helpers.
    let state = env.alloc(256);
    env.mem().write_u8(state + 0x14, 1).unwrap();
    env.call("user32", "SetKeyboardState", &[state]);
    assert_eq!(env.call("user32", "GetKeyState", &[0x14]), 1);
    assert_eq!(env.call("user32", "MapVirtualKeyA", &[0x41, 0]), 0x1E);
    assert_eq!(env.call("user32", "MapVirtualKeyA", &[0x1E, 1]), 0x41);
    let out = env.alloc(4);
    assert_eq!(env.call("user32", "ToAscii", &[0x41, 0x1E, state, out, 0]), 1);
    assert_eq!(env.mem().read_u16(out).unwrap(), u16::from(b'A'));
}

#[test]
fn mouse_messages_capture_and_mouse_look() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "M", PROC, 0, 0, CS_DBLCLKS);
    let hwnd = create(&mut env, "M", "", WS_POPUP | WS_VISIBLE, (100, 100, 200, 200), 0, 0, 0);
    let child = create(&mut env, "M", "", WS_CHILD | WS_VISIBLE, (50, 50, 20, 20), hwnd, 1, 0);
    drain(&mut env);
    take(&log);
    pump(&mut env, vec![HostEvent::MouseMove { hwnd, x: 10.0, y: 20.0, dx: 1.0, dy: 1.0 }]);
    let m = peek(&mut env).unwrap();
    assert_eq!((m.hwnd, m.message, m.lparam, m.pt), (hwnd, WM_MOUSEMOVE, make_long(10, 20), (110, 120)));
    // Moves are merged; the child gets its own coordinates.
    pump(
        &mut env,
        vec![
            HostEvent::MouseMove { hwnd, x: 55.0, y: 52.0, dx: 1.0, dy: 1.0 },
            HostEvent::MouseMove { hwnd, x: 56.0, y: 53.0, dx: 1.0, dy: 1.0 },
        ],
    );
    let m = peek(&mut env).unwrap();
    assert_eq!((m.hwnd, m.lparam), (child, make_long(6, 3)));
    assert!(peek(&mut env).is_none());
    // Capture routes to the capturing window even outside it.
    env.call("user32", "SetCapture", &[hwnd]);
    pump(&mut env, vec![HostEvent::MouseButton { hwnd, button: 0, down: true, x: 56.0, y: 53.0 }]);
    let down = peek(&mut env).unwrap();
    assert_eq!((down.hwnd, down.message, down.wparam), (hwnd, WM_LBUTTONDOWN, MK_LBUTTON));
    assert_eq!(env.call("user32", "GetAsyncKeyState", &[1]) & 0x8000, 0x8000);
    pump(
        &mut env,
        vec![
            HostEvent::MouseButton { hwnd, button: 0, down: false, x: 56.0, y: 53.0 },
            HostEvent::MouseButton { hwnd, button: 0, down: true, x: 56.0, y: 53.0 },
        ],
    );
    assert_eq!(peek(&mut env).unwrap().message, WM_LBUTTONUP);
    assert_eq!(peek(&mut env).unwrap().message, WM_LBUTTONDBLCLK);
    assert_eq!(env.call("user32", "GetCapture", &[]), hwnd);
    take(&log);
    env.call("user32", "ReleaseCapture", &[]);
    assert_eq!(take(&log), vec![(hwnd, WM_CAPTURECHANGED, 0, 0)]);
    pump(&mut env, vec![HostEvent::Wheel { hwnd, delta: -120, x: 0.0, y: 0.0 }]);
    let wheel = peek(&mut env).unwrap();
    assert_eq!((wheel.message, hiword(wheel.wparam)), (WM_MOUSEWHEEL, 0xFF88));

    // Mouse-look: hidden, clipped cursor follows raw motion.
    assert_eq!(env.call("user32", "ShowCursor", &[0]), u32::MAX);
    let clip = env.alloc(16);
    Rect::new(100, 100, 300, 300).write(env.mem(), clip).unwrap();
    env.call("user32", "ClipCursor", &[clip]);
    assert!(env.process.ui.user.lock().unwrap().input.host_captured);
    env.call("user32", "SetCursorPos", &[200, 200]);
    pump(&mut env, vec![HostEvent::MouseMove { hwnd, x: 0.0, y: 0.0, dx: 5.0, dy: -3.0 }]);
    let pt = env.alloc(8);
    env.call("user32", "GetCursorPos", &[pt]);
    assert_eq!((env.u32_at(pt), env.u32_at(pt + 4)), (205, 197));
    pump(&mut env, vec![HostEvent::MouseMove { hwnd, x: 0.0, y: 0.0, dx: 500.0, dy: 0.0 }]);
    env.call("user32", "GetCursorPos", &[pt]);
    assert_eq!(env.u32_at(pt), 299, "clamped to the clip rectangle");
    env.call("user32", "ClipCursor", &[0]);
    assert_eq!(env.call("user32", "ShowCursor", &[1]), 0);
    assert!(!env.process.ui.user.lock().unwrap().input.host_captured);
}

#[test]
fn host_notifications_resize_activate_and_close() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "H", PROC, 0, 0, 0);
    let a = create(&mut env, "H", "", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (0, 0, 108, 127), 0, 0, 0);
    let b = create(&mut env, "H", "", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (0, 0, 108, 127), 0, 0, 0);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), b);
    take(&log);
    pump(&mut env, vec![HostEvent::Focus { hwnd: a, active: true }, HostEvent::Resized { hwnd: a, width: 300, height: 200 }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), a);
    let msgs = take(&log);
    let order: Vec<(u32, u32)> = msgs.iter().filter(|m| matches!(m.1, WM_ACTIVATE | WM_KILLFOCUS | WM_SETFOCUS)).map(|m| (m.0, m.1)).collect();
    assert_eq!(order, vec![(b, WM_ACTIVATE), (a, WM_ACTIVATE), (b, WM_KILLFOCUS), (a, WM_SETFOCUS)]);
    assert!(msgs.iter().any(|m| m.0 == a && m.1 == WM_SIZE && m.3 == make_long(300, 200)));
    // A window the guest already deactivated reports its loss of focus
    // late: the window active now stays active.
    pump(&mut env, vec![HostEvent::Focus { hwnd: b, active: false }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), a);
    assert!(!take(&log).iter().any(|m| matches!(m.1, WM_ACTIVATE | WM_KILLFOCUS)));
    assert!(env.process.ui.user.lock().unwrap().input.host_focus, "the application keeps the focus");
    // Losing host focus deactivates the application.
    pump(&mut env, vec![HostEvent::Focus { hwnd: a, active: false }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), 0);
    assert!(take(&log).iter().any(|m| m.0 == a && m.1 == WM_ACTIVATEAPP && m.2 == 0));
    // The close button sends WM_SYSCOMMAND, which closes the window.
    pump(&mut env, vec![HostEvent::Close { hwnd: b }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "IsWindow", &[b]), 0);
    let msgs = messages(&log);
    let close = msgs.iter().position(|&m| m == WM_CLOSE).unwrap();
    assert_eq!(msgs[close - 1], WM_SYSCOMMAND);
}

/// The engine minimises its full-screen window when the application loses
/// the focus; when the user brings the game back, the host asks for the
/// window to be restored, as a click on its taskbar button does: it is
/// shown again, active and with the keyboard focus.
#[test]
fn a_window_minimised_on_focus_loss_is_restored_when_the_user_comes_back() {
    let (mut env, _, log) = setup();
    register_class(&mut env, "H", PROC, 0, 0, 0);
    let a = create(&mut env, "H", "", WS_POPUP | WS_VISIBLE, (0, 0, 640, 480), 0, 0, 0);
    pump(&mut env, vec![HostEvent::Focus { hwnd: a, active: true }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetFocus", &[]), a);

    pump(&mut env, vec![HostEvent::Focus { hwnd: a, active: false }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), 0);
    env.call("user32", "ShowWindow", &[a, SW_SHOWMINNOACTIVE]);
    assert_ne!(env.call("user32", "IsIconic", &[a]), 0);
    take(&log);

    pump(&mut env, vec![HostEvent::Restore { hwnd: a }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "IsIconic", &[a]), 0);
    assert_ne!(env.call("user32", "IsWindowVisible", &[a]), 0);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), a);
    assert_eq!(env.call("user32", "GetFocus", &[]), a);
    let msgs = take(&log);
    assert!(msgs.iter().any(|m| m.1 == WM_SYSCOMMAND && m.2 == SC_RESTORE));
    assert!(msgs.iter().any(|m| m.1 == WM_ACTIVATEAPP && m.2 == 1));
    assert!(msgs.iter().any(|m| m.1 == WM_SETFOCUS));

    // A window that is still visible is just activated again.
    pump(&mut env, vec![HostEvent::Focus { hwnd: a, active: false }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), 0);
    pump(&mut env, vec![HostEvent::Restore { hwnd: a }]);
    peek(&mut env);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), a);
}

/// Builds a `DLGTEMPLATE` with an OK (default) and a Cancel button, an
/// edit and a list box.
fn dialog_template(env: &mut TestEnv, visible: bool) -> u32 {
    let mut t: Vec<u8> = Vec::new();
    let style = 0x80C8_0000u32 | if visible { WS_VISIBLE } else { 0 };
    t.extend_from_slice(&style.to_le_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());
    t.extend_from_slice(&4u16.to_le_bytes());
    for v in [10i16, 10, 200, 100] {
        t.extend_from_slice(&v.to_le_bytes());
    }
    t.extend_from_slice(&[0, 0, 0, 0]);
    for c in "Dlg".encode_utf16().chain([0]) {
        t.extend_from_slice(&c.to_le_bytes());
    }
    let items: [(u32, u16, u16, &str); 4] = [
        (0x5001_0001, 1, 0x80, "OK"),
        (0x5001_0000, 2, 0x80, "Cancel"),
        (0x5081_0080, 100, 0x81, "edit"),
        (0x5081_0001, 101, 0x83, ""),
    ];
    for (style, id, class, title) in items {
        while t.len() % 4 != 0 {
            t.push(0);
        }
        t.extend_from_slice(&style.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        for v in [5i16, 5, 40, 14] {
            t.extend_from_slice(&v.to_le_bytes());
        }
        t.extend_from_slice(&id.to_le_bytes());
        t.extend_from_slice(&0xFFFFu16.to_le_bytes());
        t.extend_from_slice(&class.to_le_bytes());
        for c in title.encode_utf16().chain([0]) {
            t.extend_from_slice(&c.to_le_bytes());
        }
        t.extend_from_slice(&0u16.to_le_bytes());
    }
    let at = env.alloc(t.len() as u32);
    env.mem().write_bytes(at, &t).unwrap();
    at
}

#[test]
fn dialogs_controls_and_modal_answers() {
    let (mut env, guest, _) = setup();
    let dlg_log: Log = Arc::default();
    let l = dlg_log.clone();
    guest.bind(0x7300_3000, 4, CallConv::Stdcall, move |cpu, a| {
        l.lock().unwrap().push((a[0], a[1], a[2], a[3]));
        match a[1] {
            WM_INITDIALOG => 1,
            WM_COMMAND => {
                call_import(cpu, "user32", "EndDialog", &[a[0], loword(a[2]) + 1000]);
                1
            }
            _ => 0,
        }
    });
    let template = dialog_template(&mut env, false);
    let hdlg = env.call("user32", "CreateDialogIndirectParamA", &[0, template, 0, 0x7300_3000, 0xABC]);
    assert_ne!(hdlg, 0);
    let init = dlg_log.lock().unwrap().iter().find(|m| m.1 == WM_INITDIALOG).copied().unwrap();
    let ok = env.call("user32", "GetDlgItem", &[hdlg, 1]);
    assert_eq!(init.2, ok, "focus candidate is the first tab stop");
    assert_eq!(init.3, 0xABC);
    assert_eq!(env.call("user32", "GetFocus", &[]), ok);
    assert_eq!(env.call("user32", "SendMessageA", &[hdlg, DM_GETDEFID, 0, 0]), make_long(1, DC_HASDEFID as i32));
    assert_eq!(env.call("user32", "GetDlgCtrlID", &[ok]), 1);
    // Edit control text and selection.
    let text = env.cstr("hello");
    assert_eq!(env.call("user32", "SetDlgItemTextA", &[hdlg, 100, text]), 1);
    let buf = env.alloc(32);
    assert_eq!(env.call("user32", "GetDlgItemTextA", &[hdlg, 100, buf, 32]), 5);
    assert_eq!(env.read_cstr(buf), "hello");
    let edit = env.call("user32", "GetDlgItem", &[hdlg, 100]);
    env.call("user32", "SendMessageA", &[edit, 0xB1, 5, 5]);
    let more = env.cstr(" world");
    env.call("user32", "SendMessageA", &[edit, 0xC2, 0, more]);
    env.call("user32", "GetWindowTextA", &[edit, buf, 32]);
    assert_eq!(env.read_cstr(buf), "hello world");
    assert_eq!(env.call("user32", "GetWindowTextLengthA", &[edit]), 11);
    // List box items.
    let list = env.call("user32", "GetDlgItem", &[hdlg, 101]);
    for s in ["one", "two", "three"] {
        let p = env.cstr(s);
        env.call("user32", "SendMessageA", &[list, 0x180, 0, p]);
    }
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x18B, 0, 0]), 3);
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x186, 1, 0]), 1);
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x188, 0, 0]), 1);
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x189, 2, buf]), 5);
    assert_eq!(env.read_cstr(buf), "three");
    let needle = env.cstr("TW");
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x18F, u32::MAX, needle]), 1);
    env.call("user32", "SendMessageA", &[list, 0x19A, 0, 0x55]);
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x199, 0, 0]), 0x55);
    assert_eq!(env.call("user32", "SendMessageA", &[list, 0x182, 0, 0]), 2);
    // Check boxes.
    env.call("user32", "CheckDlgButton", &[hdlg, 2, 1]);
    assert_eq!(env.call("user32", "IsDlgButtonChecked", &[hdlg, 2]), 1);
    assert_eq!(env.call("user32", "DestroyWindow", &[hdlg]), 1);

    // A modal dialog nobody can see is answered with its default button.
    let result = env.call("user32", "DialogBoxIndirectParamA", &[0, template, 0, 0x7300_3000, 0]);
    assert_eq!(result, 1001);
}

#[test]
fn menus_keep_their_items() {
    let (mut env, _, _) = setup();
    let menu = env.call("user32", "CreateMenu", &[]);
    let popup = env.call("user32", "CreatePopupMenu", &[]);
    let open = env.cstr("&Open");
    let file = env.cstr("&File");
    assert_eq!(env.call("user32", "AppendMenuA", &[popup, 0, 10, open]), 1);
    assert_eq!(env.call("user32", "AppendMenuA", &[popup, 0x800, 0, 0]), 1);
    assert_eq!(env.call("user32", "AppendMenuA", &[menu, 0x10, popup, file]), 1);
    assert_eq!(env.call("user32", "GetMenuItemCount", &[menu]), 1);
    assert_eq!(env.call("user32", "GetSubMenu", &[menu, 0]), popup);
    assert_eq!(env.call("user32", "CheckMenuItem", &[menu, 10, 8]), 0);
    assert_eq!(env.call("user32", "GetMenuState", &[menu, 10, 0]), 8);
    assert_eq!(env.call("user32", "GetMenuState", &[menu, 0, 0x400]), (2 << 8) | 0x10);
    let info = env.alloc(48);
    let buf = env.alloc(16);
    env.mem().write_bytes(info, &[48, 0, 0, 0, 0x42, 0, 0, 0]).unwrap();
    env.mem().write_u32(info + 36, buf).unwrap();
    env.mem().write_u32(info + 40, 16).unwrap();
    assert_eq!(env.call("user32", "GetMenuItemInfoA", &[popup, 10, 0, info]), 1);
    assert_eq!(env.u32_at(info + 16), 10);
    assert_eq!(env.read_cstr(buf), "&Open");
    assert_eq!(env.call("user32", "TrackPopupMenu", &[popup, 0, 0, 0, 0, 0, 0]), 0);
    assert_eq!(env.call("user32", "DestroyMenu", &[menu]), 1);
    assert_eq!(env.call("user32", "GetMenuItemCount", &[popup]), u32::MAX);
}

#[test]
fn message_boxes_answer_with_the_default_button_headless() {
    let mut env = TestEnv::new();
    let text = env.cstr("Something failed");
    let caption = env.cstr("XIII");
    assert_eq!(env.call("user32", "MessageBoxA", &[0, text, caption, 0x10]), IDOK);
    assert_eq!(env.call("user32", "MessageBoxA", &[0, text, caption, 0x104]), IDNO);
    assert_eq!(env.call("user32", "MessageBoxA", &[0, text, caption, 0x4]), IDYES);
}

#[test]
fn display_modes_and_metrics() {
    let mut env = TestEnv::new();
    let native = crate::host::display::native_mode();
    assert_eq!(env.call("user32", "GetSystemMetrics", &[0]), native.width);
    let dm = env.alloc(156);
    assert_eq!(env.call("user32", "EnumDisplaySettingsA", &[0, 0xFFFF_FFFF, dm]), 1);
    assert_eq!((env.u32_at(dm + 108), env.u32_at(dm + 112), env.u32_at(dm + 104)), (native.width, native.height, 32));
    let mut count = 0;
    while env.call("user32", "EnumDisplaySettingsA", &[0, count, dm]) != 0 {
        count += 1;
    }
    assert_eq!(count as usize, crate::host::display::modes().len());
    env.mem().write_u32(dm + 40, 0x1C_0000).unwrap();
    env.mem().write_u32(dm + 104, 32).unwrap();
    env.mem().write_u32(dm + 108, 640).unwrap();
    env.mem().write_u32(dm + 112, 480).unwrap();
    assert_eq!(env.call("user32", "ChangeDisplaySettingsA", &[dm, 2]), 0);
    assert_eq!(env.call("user32", "GetSystemMetrics", &[0]), native.width, "CDS_TEST changes nothing");
    assert_eq!(env.call("user32", "ChangeDisplaySettingsA", &[dm, 4]), 0);
    assert_eq!((env.call("user32", "GetSystemMetrics", &[0]), env.call("user32", "GetSystemMetrics", &[1])), (640, 480));
    assert_eq!(env.call("gdi32", "GetDeviceCaps", &[0, 8]), 640);
    env.mem().write_u32(dm + 104, 8).unwrap();
    assert_eq!(env.call("user32", "ChangeDisplaySettingsA", &[dm, 0]), (-2i32) as u32);
    assert_eq!(env.call("user32", "ChangeDisplaySettingsA", &[0, 0]), 0);
    assert_eq!(env.call("user32", "GetSystemMetrics", &[0]), native.width);
    assert_eq!(env.call("user32", "GetSystemMetrics", &[4]), 19);
    assert_ne!(env.call("user32", "GetSysColor", &[15]), 0);
}

#[test]
fn clipboard_round_trip() {
    let mut env = TestEnv::new();
    let block = env.call("kernel32", "GlobalAlloc", &[0x42, 16]);
    let ptr = env.call("kernel32", "GlobalLock", &[block]);
    env.mem().write_cstr(ptr, b"copied").unwrap();
    assert_eq!(env.call("user32", "SetClipboardData", &[1, block]), 0);
    assert_eq!(env.call("user32", "OpenClipboard", &[0]), 1);
    assert_eq!(env.call("user32", "EmptyClipboard", &[]), 1);
    assert_eq!(env.call("user32", "SetClipboardData", &[1, block]), block);
    assert_eq!(env.call("user32", "CloseClipboard", &[]), 1);
    assert_eq!(env.call("user32", "OpenClipboard", &[0]), 1);
    let data = env.call("user32", "GetClipboardData", &[1]);
    assert_eq!(env.read_cstr(data), "copied");
    assert_eq!(env.call("user32", "CloseClipboard", &[]), 1);
    assert_eq!(env.call("user32", "CloseClipboard", &[]), 0);
}

#[test]
fn system_icons_cursors_and_properties() {
    let (mut env, _, _) = setup();
    let arrow = env.call("user32", "LoadCursorA", &[0, 32512]);
    assert_ne!(arrow, 0);
    assert_eq!(env.call("user32", "LoadCursorA", &[0, 32512]), arrow);
    assert_ne!(env.call("user32", "LoadIconA", &[0, 32512]), 0);
    assert_eq!(env.call("user32", "SetCursor", &[0]), misc::SYSTEM_CURSOR_ARROW);
    assert_eq!(env.call("user32", "GetCursor", &[]), 0);
    register_class(&mut env, "P", PROC, 0, 0, 0);
    let hwnd = create(&mut env, "P", "Main", WS_POPUP, (0, 0, 10, 10), 0, 0, 0);
    let name = env.cstr("Prop");
    assert_eq!(env.call("user32", "SetPropA", &[hwnd, name, 99]), 1);
    let upper = env.cstr("PROP");
    assert_eq!(env.call("user32", "GetPropA", &[hwnd, upper]), 99);
    assert_eq!(env.call("user32", "RemovePropA", &[hwnd, name]), 99);
    assert_eq!(env.call("user32", "GetPropA", &[hwnd, name]), 0);
    let class = env.cstr("P");
    assert_eq!(env.call("user32", "FindWindowExA", &[0, 0, class, 0]), hwnd);
    let title = env.cstr("main");
    assert_eq!(env.call("user32", "FindWindowA", &[0, title]), hwnd);
    let other = env.cstr("Nope");
    assert_eq!(env.call("user32", "FindWindowExA", &[0, 0, other, 0]), 0);
    let msg = env.cstr("XiiiMessage");
    let id = env.call("user32", "RegisterWindowMessageA", &[msg]);
    assert!(id >= 0xC000);
    let again = env.cstr("xiiimessage");
    assert_eq!(env.call("user32", "RegisterWindowMessageA", &[again]), id);
    assert_eq!(env.call("user32", "ExitWindowsEx", &[2, 0]), 0);
}

/// Reads the dialogs of the shipped executable when the game is
/// available: the splash dialog and the platform chooser.
#[test]
fn game_dialog_templates() {
    let Some(game) = std::env::var_os("XIII_GAME_DIR") else { return };
    let env = TestEnv::with_config(|c| c.game_dir = std::path::PathBuf::from(&game));
    env.process.load_modules(&["XIII.exe"]).unwrap();
    let ctx = unsafe { Ctx::from_raw(&*env.cpu as *const Cpu as *mut Cpu, "test") };
    let exe = env.process.loader.read().unwrap().exe().unwrap().base;
    for id in [0x67, 0x77] {
        let found = resources::find_resource(&ctx, exe, resources::RT_DIALOG, &resources::ResName::Id(id)).unwrap();
        assert!(found.is_some(), "dialog {id:#x}");
    }
    let icon = resources::find_resource(&ctx, exe, resources::RT_GROUP_ICON, &resources::ResName::Id(128)).unwrap();
    assert!(icon.is_some());
    drop(ctx);
    let mut env = env;
    let guest = ClosureGuest::new();
    guest.bind(0x7300_4000, 4, CallConv::Stdcall, |cpu, a| {
        if a[1] == WM_COMMAND {
            call_import(cpu, "user32", "EndDialog", &[a[0], loword(a[2])]);
            return 1;
        }
        0
    });
    env.process.set_guest_invoker(guest);
    // The splash dialog: a popup with the logo static control 0x400.
    let splash = env.call("user32", "CreateDialogParamA", &[exe, 0x77, 0, 0x7300_4000, 0]);
    assert_ne!(splash, 0);
    let logo = env.call("user32", "GetDlgItem", &[splash, 0x400]);
    assert_ne!(logo, 0);
    assert_eq!(env.call("user32", "GetWindowLongA", &[logo, GWL_STYLE as u32]) & 0x1F, 0x0E, "SS_BITMAP");
    // The platform chooser, answered with its default button ("PC").
    assert_eq!(env.call("user32", "DialogBoxParamA", &[exe, 0x67, 0, 0x7300_4000, 0]), 0x4EC);
}

/// What the C runtime's message box asks before showing a fatal error.
#[test]
fn last_active_popup_and_window_station_flags() {
    let (mut env, _guest, _log) = setup();
    register_class(&mut env, "Popup", PROC, 0, 0, 0);
    let main = create(&mut env, "Popup", "main", WS_OVERLAPPEDWINDOW | WS_VISIBLE, (0, 0, 100, 100), 0, 0, 0);
    assert_eq!(env.call("user32", "GetLastActivePopup", &[main]), main);
    let popup = create(&mut env, "Popup", "popup", WS_POPUP | WS_VISIBLE, (0, 0, 10, 10), main, 0, 0);
    assert_eq!(env.call("user32", "GetActiveWindow", &[]), popup);
    assert_eq!(env.call("user32", "GetLastActivePopup", &[main]), popup);
    assert_eq!(env.call("user32", "GetLastActivePopup", &[0x1234]), 0);

    let station = env.call("user32", "GetProcessWindowStation", &[]);
    assert_ne!(station, 0);
    let (info, needed) = (env.alloc(12), env.alloc(4));
    assert_eq!(env.call("user32", "GetUserObjectInformationA", &[station, 1, info, 12, needed]), 1);
    assert_eq!(env.u32_at(info + 8) & 1, 1, "WSF_VISIBLE");
    assert_eq!(env.u32_at(needed), 12);
    assert_eq!(env.call("user32", "GetUserObjectInformationA", &[station, 1, info, 4, needed]), 0);
}
