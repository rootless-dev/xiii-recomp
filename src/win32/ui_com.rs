//! Host-implemented COM objects called by guest code.
//!
//! A COM object handed to the guest is a small block of guest memory whose
//! first word points to a vtable, also in guest memory. Each vtable entry
//! is the guest address of a host import stub, so a guest
//! `call [eax+0x24]` lands in a host function like any other import.
//!
//! Methods are ordinary stdcall imports whose first argument is `this`:
//!
//! ```ignore
//! static IFOO: InterfaceDef = InterfaceDef {
//!     dll: "foo",
//!     name: "IFoo",
//!     methods: &["QueryInterface", "AddRef", "Release", "Frob"],
//! };
//! register_interface(t, &IFOO, &[stdcall!(com::query_interface), stdcall!(com::add_ref),
//!                                stdcall!(com::release), stdcall!(frob)]);
//! fn frob(ctx: &mut Ctx, this: u32, x: u32) -> u32 { ... }
//! ```
//!
//! `register_interface` registers each method in the host table as
//! `dll!Interface::Method`; the vtable of an interface is built once per
//! process from those names. The object's host state is any `Send` value,
//! reached with [`ComRegistry::with`]. `AddRef`/`Release`/`QueryInterface`
//! are provided; `QueryInterface` answers `IUnknown` and the interface ids
//! given at creation by returning the same object.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Mutex;

use super::Process;
use super::abi::Ctx;
use super::table::{HostFn, HostTable};
use crate::mem::Fault;

pub const S_OK: u32 = 0;
pub const E_NOINTERFACE: u32 = 0x8000_4002;
pub const E_POINTER: u32 = 0x8000_4003;
pub const E_NOTIMPL: u32 = 0x8000_4001;
pub const E_OUTOFMEMORY: u32 = 0x8007_000E;

/// A COM interface id in its in-memory layout.
pub type Guid = [u8; 16];

/// Builds a `Guid` from its textual parts (`d1-d2-d3-d4`).
pub const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]]
}

pub const IID_IUNKNOWN: Guid = guid(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);

pub fn read_guid(ctx: &Ctx, addr: u32) -> Result<Guid, Fault> {
    let bytes = ctx.mem().read_bytes(addr, 16)?;
    Ok(bytes.try_into().unwrap())
}

/// The methods of one interface, in vtable order.
pub struct InterfaceDef {
    /// Pseudo-DLL the methods are registered under.
    pub dll: &'static str,
    pub name: &'static str,
    pub methods: &'static [&'static str],
}

/// Registers the implementations of an interface's methods.
pub fn register_interface(t: &mut HostTable, def: &InterfaceDef, impls: &[HostFn]) {
    assert_eq!(def.methods.len(), impls.len(), "{}: one implementation per method", def.name);
    for (method, f) in def.methods.iter().zip(impls) {
        t.add(def.dll, &format!("{}::{method}", def.name), *f);
    }
}

struct Object {
    refs: u32,
    iids: Vec<Guid>,
    state: Box<dyn Any + Send>,
}

/// Size of the guest block of an object: the vtable pointer and a tag.
const OBJECT_SIZE: u32 = 8;
const OBJECT_TAG: u32 = u32::from_le_bytes(*b"HCOM");

/// Per-process vtables and live objects.
#[derive(Default)]
pub struct ComRegistry {
    vtables: Mutex<HashMap<&'static str, u32>>,
    objects: Mutex<HashMap<u32, Object>>,
}

fn heap_alloc(process: &Process, size: u32) -> Option<u32> {
    let mut heaps = process.heaps.lock().unwrap();
    heaps.get_mut(process.process_heap)?.alloc(&process.mem, size, 0)
}

fn heap_free(process: &Process, addr: u32) {
    if let Some(h) = process.heaps.lock().unwrap().get_mut(process.process_heap) {
        h.free(&process.mem, addr);
    }
}

impl ComRegistry {
    /// The guest vtable of an interface, built on first use.
    fn vtable(&self, process: &Process, def: &InterfaceDef) -> Option<u32> {
        if let Some(&v) = self.vtables.lock().unwrap().get(def.name) {
            return Some(v);
        }
        let entries: Vec<u32> = def
            .methods
            .iter()
            .map(|m| process.resolve_import(def.dll, &format!("{}::{m}", def.name)))
            .collect::<Option<_>>()?;
        let vtable = heap_alloc(process, 4 * entries.len() as u32)?;
        let bytes: Vec<u8> = entries.iter().flat_map(|e| e.to_le_bytes()).collect();
        process.mem.write_bytes(vtable, &bytes).ok()?;
        let name: &'static str = Box::leak(def.name.to_string().into_boxed_str());
        Some(*self.vtables.lock().unwrap().entry(name).or_insert(vtable))
    }

    /// Creates an object with one reference; returns its guest address.
    pub fn create(&self, process: &Process, def: &InterfaceDef, iids: &[Guid], state: impl Any + Send) -> Option<u32> {
        let vtable = self.vtable(process, def)?;
        let this = heap_alloc(process, OBJECT_SIZE)?;
        process.mem.write_u32(this, vtable).ok()?;
        process.mem.write_u32(this + 4, OBJECT_TAG).ok()?;
        self.objects.lock().unwrap().insert(this, Object { refs: 1, iids: iids.to_vec(), state: Box::new(state) });
        Some(this)
    }

    pub fn exists(&self, this: u32) -> bool {
        self.objects.lock().unwrap().contains_key(&this)
    }

    /// Runs `f` on the host state of `this` when it has type `T`. The
    /// registry is locked meanwhile: do not call guest code inside.
    pub fn with<T: 'static, R>(&self, this: u32, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let mut objects = self.objects.lock().unwrap();
        objects.get_mut(&this).and_then(|o| o.state.downcast_mut::<T>()).map(f)
    }

    pub fn add_ref(&self, this: u32) -> u32 {
        let mut objects = self.objects.lock().unwrap();
        match objects.get_mut(&this) {
            Some(o) => {
                o.refs += 1;
                o.refs
            }
            None => 0,
        }
    }

    /// Drops a reference; the object is destroyed at zero. Returns the
    /// remaining count and, when destroyed, the host state.
    pub fn release(&self, process: &Process, this: u32) -> (u32, Option<Box<dyn Any + Send>>) {
        let mut objects = self.objects.lock().unwrap();
        let Some(o) = objects.get_mut(&this) else { return (0, None) };
        o.refs = o.refs.saturating_sub(1);
        if o.refs > 0 {
            return (o.refs, None);
        }
        let object = objects.remove(&this).unwrap();
        drop(objects);
        let _ = process.mem.write_u32(this + 4, 0);
        heap_free(process, this);
        (0, Some(object.state))
    }

    fn supports(&self, this: u32, iid: &Guid) -> bool {
        *iid == IID_IUNKNOWN || self.objects.lock().unwrap().get(&this).is_some_and(|o| o.iids.contains(iid))
    }
}

/// Generic `IUnknown::QueryInterface`.
pub fn query_interface(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(E_POINTER);
    }
    let iid = read_guid(ctx, riid)?;
    let com = &ctx.process.ui_com;
    if com.exists(this) && com.supports(this, &iid) {
        com.add_ref(this);
        ctx.mem().write_u32(out, this)?;
        Ok(S_OK)
    } else {
        ctx.mem().write_u32(out, 0)?;
        Ok(E_NOINTERFACE)
    }
}

/// Generic `IUnknown::AddRef`.
pub fn add_ref(ctx: &mut Ctx, this: u32) -> u32 {
    ctx.process.ui_com.add_ref(this)
}

/// Generic `IUnknown::Release`.
pub fn release(ctx: &mut Ctx, this: u32) -> u32 {
    ctx.process.ui_com.release(ctx.process, this).0
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::cpu::ESP;
    use crate::win32::abi::stdcall;
    use crate::win32::guest_call::{CallConv, call};
    use crate::win32::testing::TestEnv;

    pub static ITEST: InterfaceDef =
        InterfaceDef { dll: "comtest", name: "ITest", methods: &["QueryInterface", "AddRef", "Release", "Add"] };
    const IID_ITEST: Guid = guid(0x1234_5678, 0x9ABC, 0xDEF0, [1, 2, 3, 4, 5, 6, 7, 8]);

    struct Counter(u32);

    fn add(ctx: &mut Ctx, this: u32, n: u32) -> u32 {
        ctx.process.ui_com.with(this, |c: &mut Counter| {
            c.0 += n;
            c.0
        })
        .unwrap_or(u32::MAX)
    }

    pub fn register(t: &mut HostTable) {
        register_interface(
            t,
            &ITEST,
            &[stdcall!(query_interface), stdcall!(add_ref), stdcall!(release), stdcall!(add)],
        );
    }

    /// Calls vtable slot `index` of `this` the way guest code does.
    fn call_method(env: &mut TestEnv, this: u32, index: u32, args: &[u32]) -> u32 {
        let vtable = env.u32_at(this);
        let method = env.u32_at(vtable + 4 * index);
        let mut full = vec![this];
        full.extend_from_slice(args);
        let process = env.process.clone();
        let esp = env.cpu.regs[ESP];
        let r = call(&process, &mut env.cpu, method, &full, CallConv::Stdcall);
        assert_eq!(env.cpu.regs[ESP], esp);
        r
    }

    #[test]
    fn objects_dispatch_through_guest_vtables() {
        let mut env = TestEnv::new();
        let process = env.process.clone();
        let this = process.ui_com.create(&process, &ITEST, &[IID_ITEST], Counter(10)).unwrap();
        let vtable = env.u32_at(this);
        assert_eq!(call_method(&mut env, this, 3, &[5]), 15);
        assert_eq!(call_method(&mut env, this, 3, &[1]), 16);
        // QueryInterface for the interface and IUnknown, not for others.
        let iid = env.alloc(16);
        let out = env.alloc(4);
        env.mem().write_bytes(iid, &IID_ITEST).unwrap();
        assert_eq!(call_method(&mut env, this, 0, &[iid, out]), S_OK);
        assert_eq!(env.u32_at(out), this);
        env.mem().write_bytes(iid, &[9; 16]).unwrap();
        assert_eq!(call_method(&mut env, this, 0, &[iid, out]), E_NOINTERFACE);
        assert_eq!(env.u32_at(out), 0);
        // One reference from create, one from QueryInterface.
        assert_eq!(call_method(&mut env, this, 1, &[]), 3);
        assert_eq!(call_method(&mut env, this, 2, &[]), 2);
        assert_eq!(call_method(&mut env, this, 2, &[]), 1);
        assert_eq!(call_method(&mut env, this, 2, &[]), 0);
        assert!(!process.ui_com.exists(this));
        // A second object shares the vtable.
        let other = process.ui_com.create(&process, &ITEST, &[], Counter(0)).unwrap();
        assert_eq!(env.u32_at(other), vtable);
    }
}
