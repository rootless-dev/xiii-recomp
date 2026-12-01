//! Message queues: posting, sending (within and across threads),
//! retrieval with Windows' priorities, dispatch, key translation and
//! timers.
//!
//! Retrieval order, as in Windows: messages sent from other threads are
//! delivered first (to the window procedure, inside the call), then
//! posted and input messages in order, then `WM_QUIT`, then `WM_PAINT`
//! for invalid windows, then `WM_TIMER` for expired timers.

use std::time::{Duration, Instant};

use super::super::abi::{Ctx, stdcall};
use super::super::guest_call::CallConv;
use super::super::kernel32::{Enc, put_u32};
use super::super::table::HostTable;
use super::super::text;
use super::super::thread::ThreadState;
use super::*;
use crate::host::keymap;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "GetMessageA", stdcall!(get_message_a));
    t.add(u, "GetMessageW", stdcall!(get_message_w));
    t.add(u, "PeekMessageA", stdcall!(peek_message_a));
    t.add(u, "PeekMessageW", stdcall!(peek_message_w));
    t.add(u, "DispatchMessageA", stdcall!(dispatch_message_a));
    t.add(u, "DispatchMessageW", stdcall!(dispatch_message_w));
    t.add(u, "TranslateMessage", stdcall!(translate_message));
    t.add(u, "PostMessageA", stdcall!(post_message));
    t.add(u, "PostMessageW", stdcall!(post_message));
    t.add(u, "PostThreadMessageA", stdcall!(post_thread_message));
    t.add(u, "PostThreadMessageW", stdcall!(post_thread_message));
    t.add(u, "PostQuitMessage", stdcall!(post_quit_message));
    t.add(u, "SendMessageA", stdcall!(send_message_a));
    t.add(u, "SendMessageW", stdcall!(send_message_w));
    t.add(u, "SendMessageTimeoutA", stdcall!(send_message_timeout_a));
    t.add(u, "SendMessageTimeoutW", stdcall!(send_message_timeout_w));
    t.add(u, "SendNotifyMessageA", stdcall!(send_notify_message));
    t.add(u, "GetMessageTime", stdcall!(get_message_time));
    t.add(u, "GetMessagePos", stdcall!(get_message_pos));
    t.add(u, "WaitMessage", stdcall!(wait_message));
    t.add(u, "InSendMessage", stdcall!(in_send_message));
    t.add(u, "ReplyMessage", stdcall!(reply_message));
    t.add(u, "RegisterWindowMessageA", stdcall!(register_window_message_a));
    t.add(u, "RegisterWindowMessageW", stdcall!(register_window_message_w));
    t.add(u, "SetTimer", stdcall!(set_timer));
    t.add(u, "KillTimer", stdcall!(kill_timer));
    t.add(u, "GetQueueStatus", stdcall!(get_queue_status));
}

/// Calls a window procedure directly.
pub fn call_wndproc(ctx: &mut Ctx, proc_: u32, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    if proc_ == 0 {
        return 0;
    }
    ctx.call_guest(proc_, &[hwnd, msg, wparam, lparam], CallConv::Stdcall)
}

/// Converts a character code between ANSI (cp1252) and UTF-16.
fn convert_char(wparam: u32, to_unicode: bool) -> u32 {
    if to_unicode {
        u32::from(text::cp1252_to_unicode(wparam as u8))
    } else {
        u32::from(text::unicode_to_cp1252(wparam as u16).unwrap_or(b'?'))
    }
}

/// Calls a window procedure, converting string and character
/// parameters from the sender's encoding to the procedure's.
pub fn call_converted(
    ctx: &mut Ctx,
    proc_: u32,
    hwnd: u32,
    msg: u32,
    wparam: u32,
    lparam: u32,
    from_unicode: bool,
    to_unicode: bool,
) -> u32 {
    if from_unicode == to_unicode {
        return call_wndproc(ctx, proc_, hwnd, msg, wparam, lparam);
    }
    let (from, to) = if from_unicode { (Enc::W, Enc::A) } else { (Enc::A, Enc::W) };
    match msg {
        WM_SETTEXT if lparam != 0 => {
            let Ok(s) = from.read(ctx.mem(), lparam) else { return 0 };
            let size = (s.chars().count() as u32 + 1) * 4;
            ctx.with_stack_bytes(size, |ctx, at| {
                if to.write(ctx.mem(), at, &s).is_err() {
                    return 0;
                }
                call_wndproc(ctx, proc_, hwnd, msg, wparam, at)
            })
        }
        WM_GETTEXT if lparam != 0 && wparam != 0 => {
            let max = wparam.min(0x8000);
            ctx.with_stack_bytes(max * 2 + 4, |ctx, at| {
                let _ = ctx.mem().write_u32(at, 0);
                call_wndproc(ctx, proc_, hwnd, msg, max, at);
                let s = to.read(ctx.mem(), at).unwrap_or_default();
                let mut units = from.encode(&s);
                let keep = ((max - 1) * from.unit()) as usize;
                units.truncate(keep);
                let len = units.len() as u32 / from.unit();
                units.extend(std::iter::repeat_n(0, from.unit() as usize));
                let _ = ctx.mem().write_bytes(lparam, &units);
                len
            })
        }
        WM_CHAR | WM_SYSCHAR | WM_DEADCHAR => {
            call_wndproc(ctx, proc_, hwnd, msg, convert_char(wparam, to_unicode), lparam)
        }
        _ => call_wndproc(ctx, proc_, hwnd, msg, wparam, lparam),
    }
}

/// Sends a message with the window's own string encoding.
pub fn send(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    send_with(ctx, hwnd, msg, wparam, lparam, None, None).unwrap_or(0)
}

/// Sends a message whose strings are ANSI (`unicode == false`) or wide.
pub fn send_ex(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32, unicode: bool) -> u32 {
    send_with(ctx, hwnd, msg, wparam, lparam, Some(unicode), None).unwrap_or(0)
}

/// Sends a message; `None` when a cross-thread send timed out.
pub fn send_with(
    ctx: &mut Ctx,
    hwnd: u32,
    msg: u32,
    wparam: u32,
    lparam: u32,
    unicode: Option<bool>,
    timeout: Option<Duration>,
) -> Option<u32> {
    if hwnd == HWND_BROADCAST {
        let tops: Vec<u32> = {
            let u = user(ctx);
            u.window(u.desktop).map(|d| d.children.clone()).unwrap_or_default()
        };
        for h in tops {
            send_with(ctx, h, msg, wparam, lparam, unicode, timeout);
        }
        return Some(1);
    }
    let info = user(ctx).window(hwnd).map(|w| (w.thread, w.wndproc, w.unicode));
    let Some((thread, proc_, window_unicode)) = info else {
        ctx.set_last_error(ERROR_INVALID_WINDOW_HANDLE);
        return Some(0);
    };
    let from_unicode = unicode.unwrap_or(window_unicode);
    if thread != 0 && thread != ctx.thread_id() {
        return send_cross_thread(ctx, thread, hwnd, msg, wparam, lparam, from_unicode, timeout);
    }
    Some(call_converted(ctx, proc_, hwnd, msg, wparam, lparam, from_unicode, window_unicode))
}

fn thread_alive(ctx: &Ctx, thread: u32) -> bool {
    ctx.process
        .threads
        .lock()
        .unwrap()
        .records
        .get(&thread)
        .is_some_and(|r| !matches!(r.state, ThreadState::Exited(_)))
}

/// Queues a message for the thread owning the window and waits for the
/// reply, handling messages sent to this thread meanwhile.
#[allow(clippy::too_many_arguments)]
fn send_cross_thread(
    ctx: &mut Ctx,
    thread: u32,
    hwnd: u32,
    msg: u32,
    wparam: u32,
    lparam: u32,
    unicode: bool,
    timeout: Option<Duration>,
) -> Option<u32> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let me = ctx.thread_id();
    let id = {
        let mut u = user(ctx);
        let id = u.next_send_id;
        u.next_send_id += 1;
        u.queue(thread).sent.push_back(SentMessage { id, hwnd, message: msg, wparam, lparam, unicode });
        id
    };
    wake(ctx);
    loop {
        let incoming = {
            let mut u = user(ctx);
            if let Some(result) = u.replies.remove(&id) {
                return Some(result);
            }
            u.queue(me).sent.pop_front()
        };
        if let Some(sent) = incoming {
            process_sent(ctx, sent);
            continue;
        }
        let gone = !thread_alive(ctx, thread) || !super::window::window_exists(ctx, hwnd);
        let timed_out = deadline.is_some_and(|d| Instant::now() >= d);
        if gone || timed_out {
            let mut u = user(ctx);
            let queue = u.queue(thread);
            let before = queue.sent.len();
            queue.sent.retain(|s| s.id != id);
            let pending = queue.sent.len() != before;
            if let Some(result) = u.replies.remove(&id) {
                return Some(result);
            }
            if pending {
                drop(u);
                if timed_out && !gone {
                    ctx.set_last_error(ERROR_TIMEOUT);
                    return None;
                }
                return Some(0);
            }
            if gone {
                return Some(0);
            }
        }
        let u = user(ctx);
        let _ = ctx.process.ui.wake.wait_timeout(u, Duration::from_millis(20)).unwrap();
    }
}

/// Delivers a message sent by another thread and stores its reply.
pub fn process_sent(ctx: &mut Ctx, sent: SentMessage) {
    let result = send_with(ctx, sent.hwnd, sent.message, sent.wparam, sent.lparam, Some(sent.unicode), None).unwrap_or(0);
    user(ctx).replies.insert(sent.id, result);
    wake(ctx);
}

/// Current cursor position as stored in `MSG.pt`.
fn cursor_point(u: &UserState) -> (i32, i32) {
    (u.input.cursor.0.floor() as i32, u.input.cursor.1.floor() as i32)
}

/// Posts a message to the thread owning `hwnd` (or to this thread for a
/// null `hwnd`).
pub fn post(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> bool {
    let time = msg_time(ctx);
    let me = ctx.thread_id();
    let mut u = user(ctx);
    if hwnd == HWND_BROADCAST {
        let tops: Vec<(u32, u32)> = u
            .window(u.desktop)
            .map(|d| d.children.iter().filter_map(|&h| u.window(h).map(|w| (h, w.thread))).collect())
            .unwrap_or_default();
        let pt = cursor_point(&u);
        for (h, thread) in tops {
            u.queue(thread).posted.push_back(Msg { hwnd: h, message: msg, wparam, lparam, time, pt });
        }
        drop(u);
        wake(ctx);
        return true;
    }
    let thread = if hwnd == 0 {
        me
    } else {
        match u.window(hwnd) {
            Some(w) => w.thread,
            None => {
                drop(u);
                return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false);
            }
        }
    };
    let pt = cursor_point(&u);
    u.queue(thread).posted.push_back(Msg { hwnd, message: msg, wparam, lparam, time, pt });
    drop(u);
    wake(ctx);
    true
}

fn post_message(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> bool {
    post(ctx, hwnd, msg, wparam, lparam)
}

fn post_thread_message(ctx: &mut Ctx, thread: u32, msg: u32, wparam: u32, lparam: u32) -> bool {
    let known = thread == ctx.thread_id() || user(ctx).queues.contains_key(&thread) || thread_alive(ctx, thread);
    if !known {
        return ctx.fail(ERROR_INVALID_THREAD_ID, false);
    }
    let time = msg_time(ctx);
    let mut u = user(ctx);
    let pt = cursor_point(&u);
    u.queue(thread).posted.push_back(Msg { hwnd: 0, message: msg, wparam, lparam, time, pt });
    drop(u);
    wake(ctx);
    true
}

fn post_quit_message(ctx: &mut Ctx, code: u32) {
    let me = ctx.thread_id();
    user(ctx).queue(me).quit = Some(code);
    wake(ctx);
}

fn send_message_a(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    send_ex(ctx, hwnd, msg, wparam, lparam, false)
}

fn send_message_w(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> u32 {
    send_ex(ctx, hwnd, msg, wparam, lparam, true)
}

#[allow(clippy::too_many_arguments)]
fn send_message_timeout(
    ctx: &mut Ctx,
    hwnd: u32,
    msg: u32,
    wparam: u32,
    lparam: u32,
    _flags: u32,
    timeout: u32,
    result: u32,
    unicode: bool,
) -> Result<u32, Fault> {
    if hwnd != HWND_BROADCAST && !super::window::window_exists(ctx, hwnd) {
        return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0));
    }
    let timeout = Some(Duration::from_millis(u64::from(timeout)));
    match send_with(ctx, hwnd, msg, wparam, lparam, Some(unicode), timeout) {
        Some(value) => {
            put_u32(ctx.mem(), result, value)?;
            Ok(1)
        }
        None => Ok(ctx.fail(ERROR_TIMEOUT, 0)),
    }
}

#[allow(clippy::too_many_arguments)]
fn send_message_timeout_a(
    ctx: &mut Ctx,
    hwnd: u32,
    msg: u32,
    wparam: u32,
    lparam: u32,
    flags: u32,
    timeout: u32,
    result: u32,
) -> Result<u32, Fault> {
    send_message_timeout(ctx, hwnd, msg, wparam, lparam, flags, timeout, result, false)
}

#[allow(clippy::too_many_arguments)]
fn send_message_timeout_w(
    ctx: &mut Ctx,
    hwnd: u32,
    msg: u32,
    wparam: u32,
    lparam: u32,
    flags: u32,
    timeout: u32,
    result: u32,
) -> Result<u32, Fault> {
    send_message_timeout(ctx, hwnd, msg, wparam, lparam, flags, timeout, result, true)
}

/// Sends to a window of this thread, posts to other threads.
fn send_notify_message(ctx: &mut Ctx, hwnd: u32, msg: u32, wparam: u32, lparam: u32) -> bool {
    let thread = user(ctx).window(hwnd).map(|w| w.thread);
    match thread {
        Some(t) if t == ctx.thread_id() => {
            send(ctx, hwnd, msg, wparam, lparam);
            true
        }
        Some(_) => post(ctx, hwnd, msg, wparam, lparam),
        None => ctx.fail(ERROR_INVALID_WINDOW_HANDLE, false),
    }
}

/// Whether a message passes a `GetMessage`/`PeekMessage` filter.
fn passes(u: &UserState, m: &Msg, hwnd: u32, min: u32, max: u32) -> bool {
    let range_ok = (min == 0 && max == 0) || (m.message >= min && m.message <= max);
    let hwnd_ok = match hwnd {
        0 => true,
        0xFFFF_FFFF => m.hwnd == 0,
        h => m.hwnd != 0 && u.is_self_or_ancestor(h, m.hwnd),
    };
    range_ok && hwnd_ok
}

fn in_range(message: u32, min: u32, max: u32) -> bool {
    (min == 0 && max == 0) || (message >= min && message <= max)
}

/// Updates the thread's key state for a retrieved input message.
fn note_input(q: &mut Queue, m: &Msg) {
    q.last_time = m.time;
    q.last_pos = m.pt;
    let set = |q: &mut Queue, vk: u8, down: bool| {
        let s = &mut q.key_state[usize::from(vk)];
        if down {
            if *s & 0x80 == 0 {
                *s ^= 1;
            }
            *s |= 0x80;
        } else {
            *s &= !0x80;
        }
    };
    match m.message {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let down = matches!(m.message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = m.wparam as u8;
            set(q, vk, down);
            let extended = m.lparam & (1 << 24) != 0;
            let scan = (m.lparam >> 16) as u8;
            let side = match vk {
                keymap::VK_SHIFT => Some(if scan == 0x36 { keymap::VK_RSHIFT } else { keymap::VK_LSHIFT }),
                keymap::VK_CONTROL => Some(if extended { keymap::VK_RCONTROL } else { keymap::VK_LCONTROL }),
                keymap::VK_MENU => Some(if extended { keymap::VK_RMENU } else { keymap::VK_LMENU }),
                _ => None,
            };
            if let Some(side) = side {
                set(q, side, down);
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => set(q, keymap::VK_LBUTTON, true),
        WM_LBUTTONUP => set(q, keymap::VK_LBUTTON, false),
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => set(q, keymap::VK_RBUTTON, true),
        WM_RBUTTONUP => set(q, keymap::VK_RBUTTON, false),
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => set(q, keymap::VK_MBUTTON, true),
        WM_MBUTTONUP => set(q, keymap::VK_MBUTTON, false),
        WM_XBUTTONDOWN | WM_XBUTTONDBLCLK | WM_XBUTTONUP => {
            let vk = if hiword(m.wparam) == 2 { keymap::VK_XBUTTON2 } else { keymap::VK_XBUTTON1 };
            set(q, vk, m.message != WM_XBUTTONUP);
        }
        _ => {}
    }
}

/// The first window of `thread` (parents before children) needing
/// `WM_PAINT` that passes the filter.
fn paint_candidate(u: &UserState, thread: u32, hwnd: u32) -> Option<u32> {
    let roots: Vec<u32> = u.window(u.desktop).map(|d| d.children.clone()).unwrap_or_default();
    for root in roots {
        for h in u.subtree(root) {
            let Some(w) = u.window(h) else { continue };
            if w.thread == thread
                && w.update.is_some()
                && u.really_visible(h)
                && (hwnd == 0 || (hwnd != 0xFFFF_FFFF && u.is_self_or_ancestor(hwnd, h)))
            {
                return Some(h);
            }
        }
    }
    None
}

/// Handles pending sent messages and host notifications of this thread.
pub fn deliver_incoming(ctx: &mut Ctx) {
    let me = ctx.thread_id();
    loop {
        let (sent, action) = {
            let mut u = user(ctx);
            let q = u.queue(me);
            match q.sent.pop_front() {
                Some(s) => (Some(s), None),
                None => (None, q.host.pop_front()),
            }
        };
        if let Some(s) = sent {
            process_sent(ctx, s);
        } else if let Some(a) = action {
            input::apply_host_action(ctx, a);
        } else {
            break;
        }
    }
}

/// One non-blocking retrieval attempt.
pub fn peek(ctx: &mut Ctx, hwnd: u32, min: u32, max: u32, remove: bool) -> Option<Msg> {
    input::pump_host(ctx);
    deliver_incoming(ctx);
    let me = ctx.thread_id();
    let now = Instant::now();
    let time = msg_time(ctx);
    let mut u = user(ctx);
    let pt = cursor_point(&u);
    let found = {
        let u_ref: &UserState = &u;
        u_ref.queues.get(&me).and_then(|q| q.posted.iter().position(|m| passes(u_ref, m, hwnd, min, max)))
    };
    if let Some(i) = found {
        let q = u.queue(me);
        let m = if remove { q.posted.remove(i).unwrap() } else { q.posted[i] };
        if remove {
            note_input(q, &m);
        }
        return Some(m);
    }
    if in_range(WM_QUIT, min, max) {
        let q = u.queue(me);
        if let Some(code) = q.quit {
            if remove {
                q.quit = None;
            }
            return Some(Msg { hwnd: 0, message: WM_QUIT, wparam: code, lparam: 0, time, pt });
        }
    }
    if in_range(WM_PAINT, min, max)
        && let Some(h) = paint_candidate(&u, me, hwnd)
    {
        return Some(Msg { hwnd: h, message: WM_PAINT, wparam: 0, lparam: 0, time, pt });
    }
    if in_range(WM_TIMER, min, max) {
        let due = u.timers.iter().position(|t| {
            t.thread == me
                && t.next <= now
                && (hwnd == 0 || (hwnd == 0xFFFF_FFFF && t.hwnd == 0) || (t.hwnd != 0 && u.is_self_or_ancestor(hwnd, t.hwnd)))
        });
        if let Some(i) = due {
            let t = u.timers[i].clone();
            if remove {
                u.timers[i].next = now + Duration::from_millis(u64::from(t.elapse));
            }
            return Some(Msg { hwnd: t.hwnd, message: WM_TIMER, wparam: t.id, lparam: t.proc_, time, pt });
        }
    }
    None
}

/// Blocks until something may be retrievable for this thread.
pub fn wait_for_input(ctx: &mut Ctx, max_wait: Duration) {
    let me = ctx.thread_id();
    let poll_host = crate::host::is_active();
    let u = user(ctx);
    let next_timer = u.timers.iter().filter(|t| t.thread == me).map(|t| t.next).min();
    let has_work = u.queues.get(&me).is_some_and(|q| !q.sent.is_empty() || !q.host.is_empty() || !q.posted.is_empty() || q.quit.is_some());
    if has_work {
        return;
    }
    let mut wait = max_wait;
    if let Some(t) = next_timer {
        wait = wait.min(t.saturating_duration_since(Instant::now()));
    }
    if poll_host {
        wait = wait.min(Duration::from_millis(4));
    }
    if wait.is_zero() {
        return;
    }
    let _ = ctx.process.ui.wake.wait_timeout(u, wait).unwrap();
}

/// `GetMessage`: blocks until a message passes the filter.
pub fn get_message(ctx: &mut Ctx, hwnd: u32, min: u32, max: u32) -> Msg {
    loop {
        if let Some(m) = peek(ctx, hwnd, min, max, true) {
            return m;
        }
        wait_for_input(ctx, Duration::from_millis(250));
    }
}

fn get_message_impl(ctx: &mut Ctx, out: u32, hwnd: u32, min: u32, max: u32) -> Result<i32, Fault> {
    if hwnd != 0 && hwnd != 0xFFFF_FFFF && !super::window::window_exists(ctx, hwnd) {
        return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, -1));
    }
    let m = get_message(ctx, hwnd, min, max);
    m.write(ctx.mem(), out)?;
    Ok(i32::from(m.message != WM_QUIT))
}

fn get_message_a(ctx: &mut Ctx, out: u32, hwnd: u32, min: u32, max: u32) -> Result<i32, Fault> {
    get_message_impl(ctx, out, hwnd, min, max)
}

fn get_message_w(ctx: &mut Ctx, out: u32, hwnd: u32, min: u32, max: u32) -> Result<i32, Fault> {
    get_message_impl(ctx, out, hwnd, min, max)
}

fn peek_message_impl(ctx: &mut Ctx, out: u32, hwnd: u32, min: u32, max: u32, flags: u32) -> Result<bool, Fault> {
    match peek(ctx, hwnd, min, max, flags & PM_REMOVE != 0) {
        Some(m) => {
            m.write(ctx.mem(), out)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn peek_message_a(ctx: &mut Ctx, out: u32, hwnd: u32, min: u32, max: u32, flags: u32) -> Result<bool, Fault> {
    peek_message_impl(ctx, out, hwnd, min, max, flags)
}

fn peek_message_w(ctx: &mut Ctx, out: u32, hwnd: u32, min: u32, max: u32, flags: u32) -> Result<bool, Fault> {
    peek_message_impl(ctx, out, hwnd, min, max, flags)
}

pub fn dispatch(ctx: &mut Ctx, m: &Msg, unicode: bool) -> u32 {
    if m.message == WM_TIMER && m.lparam != 0 {
        let time = msg_time(ctx);
        return ctx.call_guest(m.lparam, &[m.hwnd, WM_TIMER, m.wparam, time], CallConv::Stdcall);
    }
    if m.hwnd == 0 {
        return 0;
    }
    let info = user(ctx).window(m.hwnd).map(|w| w.thread);
    match info {
        None => ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0),
        Some(t) if t != ctx.thread_id() => ctx.fail(ERROR_WINDOW_OF_OTHER_THREAD, 0),
        Some(_) => send_ex(ctx, m.hwnd, m.message, m.wparam, m.lparam, unicode),
    }
}

fn dispatch_message_a(ctx: &mut Ctx, msg: u32) -> Result<u32, Fault> {
    let m = Msg::read(ctx.mem(), msg)?;
    Ok(dispatch(ctx, &m, false))
}

fn dispatch_message_w(ctx: &mut Ctx, msg: u32) -> Result<u32, Fault> {
    let m = Msg::read(ctx.mem(), msg)?;
    Ok(dispatch(ctx, &m, true))
}

/// Characters a key press produces, as cp1252 bytes.
fn key_chars(q: &mut Queue, m: &Msg) -> Vec<u8> {
    let vk = m.wparam as u8;
    if let Some(i) = q.key_text.iter().position(|(lp, k, _)| *lp == m.lparam && *k == m.wparam) {
        let (_, _, text) = q.key_text.remove(i).unwrap();
        q.key_text.drain(..i);
        let mut out = Vec::new();
        for c in text.chars() {
            match c as u32 {
                0x7F => out.push(0x08),
                0x03 if vk == keymap::VK_RETURN => out.push(b'\r'),
                0xF700..=0xF8FF => {}
                v => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        if let Some(b) = text::unicode_to_cp1252(*unit) {
                            out.push(b);
                        } else if v < 0x100 {
                            out.push(v as u8);
                        }
                    }
                }
            }
        }
        return out;
    }
    let down = |vk: u8| q.key_state[usize::from(vk)] & 0x80 != 0;
    let shift = down(keymap::VK_SHIFT);
    let ctrl = down(keymap::VK_CONTROL) && !down(keymap::VK_MENU);
    let caps = q.key_state[usize::from(keymap::VK_CAPITAL)] & 1 != 0;
    keymap::us_char(vk, shift, caps, ctrl).into_iter().collect()
}

fn translate_message(ctx: &mut Ctx, msg: u32) -> Result<bool, Fault> {
    let m = Msg::read(ctx.mem(), msg)?;
    let char_msg = match m.message {
        WM_KEYDOWN => WM_CHAR,
        WM_SYSKEYDOWN => WM_SYSCHAR,
        WM_KEYUP | WM_SYSKEYUP => return Ok(true),
        _ => return Ok(false),
    };
    let me = ctx.thread_id();
    let mut u = user(ctx);
    let q = u.queue(me);
    let chars = key_chars(q, &m);
    for (i, c) in chars.iter().enumerate() {
        let message = Msg { message: char_msg, wparam: u32::from(*c), ..m };
        q.posted.insert(i, message);
    }
    Ok(true)
}

fn get_message_time(ctx: &mut Ctx) -> u32 {
    let me = ctx.thread_id();
    user(ctx).queue(me).last_time
}

fn get_message_pos(ctx: &mut Ctx) -> u32 {
    let me = ctx.thread_id();
    let pos = user(ctx).queue(me).last_pos;
    make_long(pos.0, pos.1)
}

fn wait_message(ctx: &mut Ctx) -> bool {
    input::pump_host(ctx);
    deliver_incoming(ctx);
    wait_for_input(ctx, Duration::from_secs(3600));
    true
}

fn in_send_message(_ctx: &mut Ctx) -> bool {
    false
}

fn reply_message(_ctx: &mut Ctx, _result: u32) -> bool {
    false
}

fn register_window_message(ctx: &mut Ctx, name: u32, enc: Enc) -> Result<u32, Fault> {
    let name = enc.read(ctx.mem(), name)?;
    Ok(u32::from(user(ctx).add_atom(&name)))
}

fn register_window_message_a(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    register_window_message(ctx, name, Enc::A)
}

fn register_window_message_w(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    register_window_message(ctx, name, Enc::W)
}

/// Shortest timer period Windows allows.
const USER_TIMER_MINIMUM: u32 = 10;

fn set_timer(ctx: &mut Ctx, hwnd: u32, id: u32, elapse: u32, proc_: u32) -> u32 {
    let me = ctx.thread_id();
    let mut u = user(ctx);
    if hwnd != 0 && u.window(hwnd).is_none() {
        drop(u);
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    }
    let thread = if hwnd == 0 { me } else { u.window(hwnd).unwrap().thread };
    let elapse = elapse.clamp(USER_TIMER_MINIMUM, 0x7FFF_FFFF);
    let id = if hwnd == 0 && !u.timers.iter().any(|t| t.hwnd == 0 && t.id == id && id != 0) {
        let mut candidate = 0x7FFE;
        while u.timers.iter().any(|t| t.hwnd == 0 && t.id == candidate) {
            candidate -= 1;
        }
        candidate
    } else {
        id
    };
    u.timers.retain(|t| !(t.hwnd == hwnd && t.id == id));
    let next = Instant::now() + Duration::from_millis(u64::from(elapse));
    u.timers.push(Timer { hwnd, id, thread, elapse, next, proc_ });
    drop(u);
    wake(ctx);
    if hwnd == 0 { id } else { id.max(1) }
}

fn kill_timer(ctx: &mut Ctx, hwnd: u32, id: u32) -> bool {
    let mut u = user(ctx);
    let before = u.timers.len();
    u.timers.retain(|t| !(t.hwnd == hwnd && t.id == id));
    u.timers.len() != before
}

fn get_queue_status(ctx: &mut Ctx, _flags: u32) -> u32 {
    input::pump_host(ctx);
    let me = ctx.thread_id();
    let mut u = user(ctx);
    let q = u.queue(me);
    let mut status = 0;
    if !q.posted.is_empty() {
        status |= 0x0008;
    }
    if !q.sent.is_empty() {
        status |= 0x0040;
    }
    status | (status << 16)
}
