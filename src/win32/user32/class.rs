//! Window classes: registration, lookup and class longs.

use super::super::abi::{Ctx, stdcall};
use super::super::kernel32::{Enc, write_u32s};
use super::super::table::HostTable;
use super::*;
use crate::mem::Fault;

pub fn register(t: &mut HostTable) {
    let u = "user32";
    t.add(u, "RegisterClassA", stdcall!(register_class_a));
    t.add(u, "RegisterClassW", stdcall!(register_class_w));
    t.add(u, "RegisterClassExA", stdcall!(register_class_ex_a));
    t.add(u, "RegisterClassExW", stdcall!(register_class_ex_w));
    t.add(u, "UnregisterClassA", stdcall!(unregister_class_a));
    t.add(u, "UnregisterClassW", stdcall!(unregister_class_w));
    t.add(u, "GetClassInfoA", stdcall!(get_class_info_a));
    t.add(u, "GetClassInfoExA", stdcall!(get_class_info_ex_a));
    t.add(u, "GetClassInfoExW", stdcall!(get_class_info_ex_w));
    t.add(u, "GetClassLongA", stdcall!(get_class_long));
    t.add(u, "GetClassLongW", stdcall!(get_class_long));
    t.add(u, "SetClassLongA", stdcall!(set_class_long));
    t.add(u, "SetClassLongW", stdcall!(set_class_long));
    t.add(u, "GetClassNameA", stdcall!(get_class_name_a));
    t.add(u, "GetClassNameW", stdcall!(get_class_name_w));
}

/// A class name argument: an atom (`MAKEINTATOM`) or a string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassName {
    Atom(u16),
    Name(String),
}

impl ClassName {
    pub fn read(mem: &GuestMemory, ptr: u32, enc: Enc) -> Result<ClassName, Fault> {
        if ptr < 0x1_0000 {
            Ok(ClassName::Atom(ptr as u16))
        } else {
            Ok(ClassName::Name(enc.read(mem, ptr)?))
        }
    }
}

/// Predefined classes: name, atom, window procedure import, extra bytes.
const SYSTEM_CLASSES: &[(&str, u16, &str, u32)] = &[
    ("Button", ATOM_BUTTON, "ButtonWndProcA", 0),
    ("Edit", ATOM_EDIT, "EditWndProcA", 0),
    ("Static", ATOM_STATIC, "StaticWndProcA", 0),
    ("ListBox", ATOM_LISTBOX, "ListBoxWndProcA", 0),
    ("ScrollBar", ATOM_SCROLLBAR, "ControlWndProcA", 0),
    ("ComboBox", ATOM_COMBOBOX, "ComboBoxWndProcA", 0),
    ("#32770", ATOM_DIALOG, "DefDlgProcA", DLGWINDOWEXTRA),
    ("MDIClient", 0, "ControlWndProcA", 0),
    ("ComboLBox", 0, "ListBoxWndProcA", 0),
    ("RichEdit", 0, "EditWndProcA", 0),
    ("RichEdit20A", 0, "EditWndProcA", 0),
    ("RichEdit20W", 0, "EditWndProcA", 0),
    ("SysListView32", 0, "ControlWndProcA", 0),
    ("SysTreeView32", 0, "ControlWndProcA", 0),
    ("SysTabControl32", 0, "ControlWndProcA", 0),
    ("SysHeader32", 0, "ControlWndProcA", 0),
    ("ToolbarWindow32", 0, "ControlWndProcA", 0),
    ("ReBarWindow32", 0, "ControlWndProcA", 0),
    ("tooltips_class32", 0, "ControlWndProcA", 0),
    ("msctls_statusbar32", 0, "ControlWndProcA", 0),
    ("msctls_progress32", 0, "ControlWndProcA", 0),
    ("msctls_trackbar32", 0, "ControlWndProcA", 0),
    ("msctls_updown32", 0, "ControlWndProcA", 0),
    ("msctls_hotkey32", 0, "ControlWndProcA", 0),
    ("ComboBoxEx32", 0, "ComboBoxWndProcA", 0),
    ("SysAnimate32", 0, "ControlWndProcA", 0),
];

/// Registers the predefined classes on first use.
pub fn ensure_system_classes(ctx: &Ctx) {
    if user(ctx).classes.iter().any(|c| c.system) {
        return;
    }
    let procs: Vec<u32> = SYSTEM_CLASSES
        .iter()
        .map(|(_, _, proc_, _)| ctx.process.resolve_import("user32", proc_).unwrap_or(0))
        .collect();
    let mut u = user(ctx);
    if u.classes.iter().any(|c| c.system) {
        return;
    }
    for ((name, atom, _, extra), wndproc) in SYSTEM_CLASSES.iter().zip(procs) {
        let atom = if *atom != 0 {
            u.atoms.insert(name.to_uppercase(), *atom);
            u.atom_names.insert(*atom, name.to_string());
            *atom
        } else {
            u.add_atom(name)
        };
        let style = if *name == "#32770" { 0x0808 } else { CS_DBLCLKS | CS_GLOBALCLASS | 0x0003 };
        u.classes.push(Class {
            atom,
            name: name.to_string(),
            instance: 0,
            style,
            wndproc,
            cls_extra: Vec::new(),
            wnd_extra: *extra,
            icon: 0,
            icon_small: 0,
            cursor: misc::SYSTEM_CURSOR_ARROW,
            background: 0,
            menu_name: 0,
            unicode: false,
            system: true,
        });
    }
}

/// Index of the class `name` visible to `instance`: a class of that
/// module first, then any application class, then a system class.
pub fn find_class(u: &UserState, name: &ClassName, instance: u32) -> Option<usize> {
    let matches = |c: &Class| match name {
        ClassName::Atom(atom) => c.atom == *atom,
        ClassName::Name(n) => c.name.eq_ignore_ascii_case(n),
    };
    u.classes
        .iter()
        .position(|c| !c.system && c.instance == instance && matches(c))
        .or_else(|| u.classes.iter().position(|c| !c.system && matches(c)))
        .or_else(|| u.classes.iter().position(|c| c.system && matches(c)))
}

/// Fields shared by `WNDCLASSA` and `WNDCLASSEXA` (from `style` on).
fn read_class_fields(mem: &GuestMemory, at: u32) -> Result<[u32; 10], Fault> {
    let mut f = [0u32; 10];
    for (i, v) in f.iter_mut().enumerate() {
        *v = mem.read_u32(at + 4 * i as u32)?;
    }
    Ok(f)
}

fn exe_base(ctx: &Ctx) -> u32 {
    ctx.process.loader.read().unwrap().exe().map_or(0, |m| m.base)
}

fn add_class(ctx: &mut Ctx, f: [u32; 10], icon_small: u32, enc: Enc) -> Result<u32, Fault> {
    ensure_system_classes(ctx);
    let [style, wndproc, cls_extra, wnd_extra, instance, icon, cursor, background, menu_name, class_name] = f;
    let instance = if instance == 0 { exe_base(ctx) } else { instance };
    let name = match ClassName::read(ctx.mem(), class_name, enc)? {
        ClassName::Name(n) => n,
        ClassName::Atom(a) => user(ctx).atom_names.get(&a).cloned().unwrap_or_else(|| format!("#{a}")),
    };
    let mut u = user(ctx);
    let exists = u.classes.iter().any(|c| {
        !c.system && c.name.eq_ignore_ascii_case(&name) && (c.instance == instance || c.style & CS_GLOBALCLASS != 0)
    });
    if exists {
        drop(u);
        return Ok(ctx.fail(ERROR_CLASS_ALREADY_EXISTS, 0));
    }
    let atom = u.add_atom(&name);
    u.classes.push(Class {
        atom,
        name,
        instance,
        style,
        wndproc,
        cls_extra: vec![0; cls_extra.min(0x1000) as usize],
        wnd_extra: wnd_extra.min(0x1000),
        icon,
        icon_small,
        cursor,
        background,
        menu_name,
        unicode: enc == Enc::W,
        system: false,
    });
    Ok(u32::from(atom))
}

fn register_class(ctx: &mut Ctx, wc: u32, enc: Enc) -> Result<u32, Fault> {
    let f = read_class_fields(ctx.mem(), wc)?;
    add_class(ctx, f, 0, enc)
}

fn register_class_a(ctx: &mut Ctx, wc: u32) -> Result<u32, Fault> {
    register_class(ctx, wc, Enc::A)
}

fn register_class_w(ctx: &mut Ctx, wc: u32) -> Result<u32, Fault> {
    register_class(ctx, wc, Enc::W)
}

fn register_class_ex(ctx: &mut Ctx, wc: u32, enc: Enc) -> Result<u32, Fault> {
    if ctx.mem().read_u32(wc)? != 48 {
        return Ok(ctx.fail(super::super::kernel32::ERROR_INVALID_PARAMETER, 0));
    }
    let f = read_class_fields(ctx.mem(), wc + 4)?;
    let icon_small = ctx.mem().read_u32(wc + 44)?;
    add_class(ctx, f, icon_small, enc)
}

fn register_class_ex_a(ctx: &mut Ctx, wc: u32) -> Result<u32, Fault> {
    register_class_ex(ctx, wc, Enc::A)
}

fn register_class_ex_w(ctx: &mut Ctx, wc: u32) -> Result<u32, Fault> {
    register_class_ex(ctx, wc, Enc::W)
}

fn unregister_class(ctx: &mut Ctx, name: u32, instance: u32, enc: Enc) -> Result<bool, Fault> {
    let name = ClassName::read(ctx.mem(), name, enc)?;
    let instance = if instance == 0 { exe_base(ctx) } else { instance };
    let mut u = user(ctx);
    let Some(index) = find_class(&u, &name, instance).filter(|&i| !u.classes[i].system) else {
        drop(u);
        return Ok(ctx.fail(ERROR_CLASS_DOES_NOT_EXIST, false));
    };
    let atom = u.classes[index].atom;
    if u.windows.values().any(|w| w.class_atom == atom) {
        drop(u);
        return Ok(ctx.fail(ERROR_CLASS_HAS_WINDOWS, false));
    }
    u.classes.remove(index);
    Ok(true)
}

fn unregister_class_a(ctx: &mut Ctx, name: u32, instance: u32) -> Result<bool, Fault> {
    unregister_class(ctx, name, instance, Enc::A)
}

fn unregister_class_w(ctx: &mut Ctx, name: u32, instance: u32) -> Result<bool, Fault> {
    unregister_class(ctx, name, instance, Enc::W)
}

/// Fills a `WNDCLASSEX` (`ex`) or `WNDCLASS` and returns the class atom.
fn get_class_info(ctx: &mut Ctx, instance: u32, name: u32, out: u32, enc: Enc, ex: bool) -> Result<u32, Fault> {
    ensure_system_classes(ctx);
    let name_arg = ClassName::read(ctx.mem(), name, enc)?;
    let instance = if instance == 0 { exe_base(ctx) } else { instance };
    let class = {
        let u = user(ctx);
        find_class(&u, &name_arg, instance).map(|i| u.classes[i].clone())
    };
    let Some(c) = class else { return Ok(ctx.fail(ERROR_CLASS_DOES_NOT_EXIST, 0)) };
    let fields = [
        c.style,
        c.wndproc,
        c.cls_extra.len() as u32,
        c.wnd_extra,
        if c.system { 0 } else { c.instance },
        c.icon,
        c.cursor,
        c.background,
        c.menu_name,
        name,
    ];
    if ex {
        write_u32s(ctx.mem(), out + 4, &fields)?;
        ctx.mem().write_u32(out + 44, c.icon_small)?;
    } else {
        write_u32s(ctx.mem(), out, &fields)?;
    }
    Ok(u32::from(c.atom))
}

fn get_class_info_a(ctx: &mut Ctx, instance: u32, name: u32, out: u32) -> Result<u32, Fault> {
    get_class_info(ctx, instance, name, out, Enc::A, false)
}

fn get_class_info_ex_a(ctx: &mut Ctx, instance: u32, name: u32, out: u32) -> Result<u32, Fault> {
    get_class_info(ctx, instance, name, out, Enc::A, true)
}

fn get_class_info_ex_w(ctx: &mut Ctx, instance: u32, name: u32, out: u32) -> Result<u32, Fault> {
    get_class_info(ctx, instance, name, out, Enc::W, true)
}

fn class_of_window(u: &UserState, hwnd: u32) -> Option<usize> {
    let atom = u.window(hwnd)?.class_atom;
    u.classes.iter().position(|c| c.atom == atom)
}

fn get_class_long(ctx: &mut Ctx, hwnd: u32, index: i32) -> u32 {
    let u = user(ctx);
    let Some(ci) = class_of_window(&u, hwnd) else {
        drop(u);
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    };
    let c = &u.classes[ci];
    let value = match index {
        GCL_MENUNAME => c.menu_name,
        GCL_HBRBACKGROUND => c.background,
        GCL_HCURSOR => c.cursor,
        GCL_HICON => c.icon,
        GCL_HICONSM => c.icon_small,
        GCL_HMODULE => c.instance,
        GCL_CBWNDEXTRA => c.wnd_extra,
        GCL_CBCLSEXTRA => c.cls_extra.len() as u32,
        GCL_WNDPROC => c.wndproc,
        GCL_STYLE => c.style,
        GCW_ATOM => u32::from(c.atom),
        i if i >= 0 && (i as usize) + 4 <= c.cls_extra.len() => {
            let i = i as usize;
            u32::from_le_bytes(c.cls_extra[i..i + 4].try_into().unwrap())
        }
        _ => {
            drop(u);
            return ctx.fail(ERROR_INVALID_INDEX, 0);
        }
    };
    value
}

fn set_class_long(ctx: &mut Ctx, hwnd: u32, index: i32, value: u32) -> u32 {
    let mut u = user(ctx);
    let Some(ci) = class_of_window(&u, hwnd) else {
        drop(u);
        return ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0);
    };
    let c = &mut u.classes[ci];
    let slot = match index {
        GCL_MENUNAME => &mut c.menu_name,
        GCL_HBRBACKGROUND => &mut c.background,
        GCL_HCURSOR => &mut c.cursor,
        GCL_HICON => &mut c.icon,
        GCL_HICONSM => &mut c.icon_small,
        GCL_HMODULE => &mut c.instance,
        GCL_WNDPROC => &mut c.wndproc,
        GCL_STYLE => &mut c.style,
        i if i >= 0 && (i as usize) + 4 <= c.cls_extra.len() => {
            let i = i as usize;
            let old = u32::from_le_bytes(c.cls_extra[i..i + 4].try_into().unwrap());
            c.cls_extra[i..i + 4].copy_from_slice(&value.to_le_bytes());
            return old;
        }
        _ => {
            drop(u);
            return ctx.fail(ERROR_INVALID_INDEX, 0);
        }
    };
    std::mem::replace(slot, value)
}

fn get_class_name(ctx: &mut Ctx, hwnd: u32, buf: u32, size: u32, enc: Enc) -> Result<u32, Fault> {
    let name = {
        let u = user(ctx);
        class_of_window(&u, hwnd).map(|i| u.classes[i].name.clone())
    };
    let Some(name) = name else { return Ok(ctx.fail(ERROR_INVALID_WINDOW_HANDLE, 0)) };
    misc::copy_truncated(ctx.mem(), enc, buf, size, &name)
}

fn get_class_name_a(ctx: &mut Ctx, hwnd: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    get_class_name(ctx, hwnd, buf, size, Enc::A)
}

fn get_class_name_w(ctx: &mut Ctx, hwnd: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    get_class_name(ctx, hwnd, buf, size, Enc::W)
}
