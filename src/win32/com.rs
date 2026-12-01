//! Host-implemented COM objects that guest code calls through vtables.
//!
//! # Guest layout
//!
//! An object is a small block in guest memory whose first dword points at
//! the interface's vtable, also in guest memory. Each vtable slot holds a
//! host *stub address*, the same kind of address an imported function is
//! bound to: the loader maps it back to a host `GuestFn` (`host_fn_at`).
//! A guest `call [vtable + 4*n]` therefore lands in a host function like
//! any other import call.
//!
//! Methods are ordinary stdcall host imports whose first argument is
//! `this`. They are registered in the host table under the symbol
//! `"Interface::Method"` of a DLL (for example `d3d8!IDirect3DDevice8::Clear`),
//! so every method gets its own stub, and a method that has no
//! implementation still names itself when it is called.
//!
//! # Host side
//!
//! `ComTable` (one per process) maps the guest address of each live object
//! to its interface, reference count and host state (`Arc<dyn Any>`).
//! `AddRef`/`Release`/`QueryInterface` are generic (`add_ref`, `release`,
//! `query_interface`); when the count drops to zero the guest block is
//! freed and the host state dropped, outside the table lock so that its
//! `Drop` may release other objects.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::Process;
use super::abi::{Ctx, stdcall};
use super::table::{HostFn, HostTable};
use crate::mem::Fault;

pub type Guid = [u8; 16];

pub const S_OK: u32 = 0;
pub const E_NOTIMPL: u32 = 0x8000_4001;
pub const E_NOINTERFACE: u32 = 0x8000_4002;
pub const E_POINTER: u32 = 0x8000_4003;
pub const E_OUTOFMEMORY: u32 = 0x8007_000E;

/// `{00000000-0000-0000-C000-000000000046}`.
pub const IID_IUNKNOWN: Guid = guid(0x0000_0000, 0x0000, 0x0000, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);

/// A GUID from its textual fields, in the byte order of guest memory.
pub const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]]
}

/// Reads a GUID argument from guest memory.
pub fn read_guid(ctx: &Ctx, addr: u32) -> Result<Guid, Fault> {
    let mut guid = [0u8; 16];
    ctx.mem().read_into(addr, &mut guid)?;
    Ok(guid)
}

/// A COM interface implemented by the host.
pub struct Interface {
    pub name: &'static str,
    /// DLL whose host table entries implement the methods.
    pub dll: &'static str,
    /// Method names in vtable order, starting with the three `IUnknown`
    /// methods.
    pub methods: &'static [&'static str],
    /// Interface ids `QueryInterface` accepts (besides `IUnknown`).
    pub iids: &'static [Guid],
}

impl Interface {
    /// Host table symbol of a method.
    pub fn symbol(&self, method: &str) -> String {
        format!("{}::{method}", self.name)
    }

    /// Vtable byte offset of a method.
    pub fn offset(&self, method: &str) -> Option<u32> {
        self.methods.iter().position(|m| *m == method).map(|i| i as u32 * 4)
    }

    /// Registers the generic `IUnknown` methods of this interface.
    pub fn register_unknown(&self, table: &mut HostTable) {
        table.add(self.dll, &self.symbol("QueryInterface"), stdcall!(query_interface));
        table.add(self.dll, &self.symbol("AddRef"), stdcall!(add_ref));
        table.add(self.dll, &self.symbol("Release"), stdcall!(release));
    }

    /// Registers one method.
    pub fn register(&self, table: &mut HostTable, method: &str, f: HostFn) {
        assert!(self.offset(method).is_some(), "{} has no method {method}", self.name);
        table.add(self.dll, &self.symbol(method), f);
    }
}

struct Entry {
    refs: u32,
    interface: &'static Interface,
    host: Arc<dyn Any + Send + Sync>,
}

#[derive(Default)]
struct Inner {
    objects: HashMap<u32, Entry>,
    vtables: HashMap<usize, u32>,
}

/// The live host COM objects of a process.
#[derive(Default)]
pub struct ComTable {
    inner: Mutex<Inner>,
}

/// Bytes of every guest object block: the vtable pointer and a dword the
/// host does not use.
pub const OBJECT_SIZE: u32 = 8;

impl ComTable {
    /// Guest address of the vtable of `interface`, built on first use.
    pub fn vtable(&self, process: &Process, interface: &'static Interface) -> Option<u32> {
        let key = interface as *const Interface as usize;
        if let Some(&addr) = self.inner.lock().unwrap().vtables.get(&key) {
            return Some(addr);
        }
        let addr = guest_alloc(process, interface.methods.len() as u32 * 4)?;
        for (i, method) in interface.methods.iter().enumerate() {
            let stub = process.resolve_import(interface.dll, &interface.symbol(method))?;
            process.mem.write_u32(addr + 4 * i as u32, stub).ok()?;
        }
        let mut inner = self.inner.lock().unwrap();
        Some(*inner.vtables.entry(key).or_insert(addr))
    }

    /// Creates a guest object for `host` with a reference count of one and
    /// returns its guest address.
    pub fn create(&self, process: &Process, interface: &'static Interface, host: Arc<dyn Any + Send + Sync>) -> Option<u32> {
        let vtable = self.vtable(process, interface)?;
        let this = guest_alloc(process, OBJECT_SIZE)?;
        process.mem.write_u32(this, vtable).ok()?;
        self.inner.lock().unwrap().objects.insert(this, Entry { refs: 1, interface, host });
        Some(this)
    }

    /// Host state of `this` when it is a live object holding a `T`.
    pub fn get<T: Any + Send + Sync>(&self, this: u32) -> Option<Arc<T>> {
        let host = self.inner.lock().unwrap().objects.get(&this)?.host.clone();
        host.downcast::<T>().ok()
    }

    pub fn interface_of(&self, this: u32) -> Option<&'static Interface> {
        self.inner.lock().unwrap().objects.get(&this).map(|e| e.interface)
    }

    pub fn ref_count(&self, this: u32) -> u32 {
        self.inner.lock().unwrap().objects.get(&this).map_or(0, |e| e.refs)
    }

    pub fn is_live(&self, this: u32) -> bool {
        self.inner.lock().unwrap().objects.contains_key(&this)
    }

    /// Number of live objects.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().objects.len()
    }

    /// Increments the count; 0 when `this` is not a live object.
    pub fn add_ref(&self, this: u32) -> u32 {
        match self.inner.lock().unwrap().objects.get_mut(&this) {
            Some(entry) => {
                entry.refs += 1;
                entry.refs
            }
            None => 0,
        }
    }

    /// Decrements the count, destroying the object when it reaches zero.
    pub fn release(&self, process: &Process, this: u32) -> u32 {
        let removed = {
            let mut inner = self.inner.lock().unwrap();
            let Some(entry) = inner.objects.get_mut(&this) else { return 0 };
            entry.refs -= 1;
            if entry.refs > 0 {
                return entry.refs;
            }
            inner.objects.remove(&this)
        };
        guest_free(process, this);
        drop(removed);
        0
    }
}

/// Registers the host methods this module implements itself.
pub fn register(table: &mut HostTable) {
    #[cfg(test)]
    tests::TEST_INTERFACE.register_unknown(table);
    let _ = table;
}

fn guest_alloc(process: &Process, size: u32) -> Option<u32> {
    let mut heaps = process.heaps.lock().unwrap();
    heaps.get_mut(process.process_heap)?.alloc(&process.mem, size, super::heap::HEAP_ZERO_MEMORY)
}

fn guest_free(process: &Process, addr: u32) {
    let mut heaps = process.heaps.lock().unwrap();
    if let Some(heap) = heaps.get_mut(process.process_heap) {
        let _ = process.mem.write_u32(addr, 0);
        heap.free(&process.mem, addr);
    }
}

/// `IUnknown::QueryInterface`.
pub fn query_interface(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    if out == 0 {
        return Ok(E_POINTER);
    }
    let com = &ctx.process.com;
    let Some(interface) = com.interface_of(this) else {
        ctx.mem().write_u32(out, 0)?;
        return Ok(E_NOINTERFACE);
    };
    let mut iid = [0u8; 16];
    ctx.mem().read_into(riid, &mut iid)?;
    if iid == IID_IUNKNOWN || interface.iids.contains(&iid) {
        com.add_ref(this);
        ctx.mem().write_u32(out, this)?;
        Ok(S_OK)
    } else {
        ctx.mem().write_u32(out, 0)?;
        Ok(E_NOINTERFACE)
    }
}

/// `IUnknown::AddRef`.
pub fn add_ref(ctx: &mut Ctx, this: u32) -> u32 {
    ctx.process.com.add_ref(this)
}

/// `IUnknown::Release`.
pub fn release(ctx: &mut Ctx, this: u32) -> u32 {
    ctx.process.com.release(ctx.process, this)
}

/// Calls method `index` of the object at `this` the way guest code does:
/// pushes `args` (after `this`) and a return address, loads the vtable
/// slot and runs the host function bound to it. Returns `EAX` and checks
/// that the method popped its arguments.
#[cfg(test)]
pub fn call_method(env: &mut super::testing::TestEnv, this: u32, index: u32, args: &[u32]) -> u32 {
    use crate::cpu::{EAX, ESP};
    let vtable = env.u32_at(this);
    let slot = env.u32_at(vtable + 4 * index);
    let f = env.process.host_fn_at(slot).expect("vtable slot is a host stub");
    let mut all = vec![this];
    all.extend_from_slice(args);
    env.push_call(&all, super::testing::RETURN_SENTINEL);
    let esp = env.cpu.regs[ESP];
    unsafe { f(&mut *env.cpu) };
    assert_eq!(env.cpu.regs[ESP], esp + 4 + 4 * all.len() as u32, "method {index} stack cleanup");
    env.cpu.regs[EAX]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TestEnv;

    struct Counter(std::sync::atomic::AtomicU32);

    impl Drop for Counter {
        fn drop(&mut self) {
            DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    static DROPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    const IID_TEST: Guid = guid(0x1234_5678, 0x9abc, 0xdef0, [1, 2, 3, 4, 5, 6, 7, 8]);

    pub static TEST_INTERFACE: Interface = Interface {
        name: "ITestObject",
        dll: "d3d8",
        methods: &["QueryInterface", "AddRef", "Release", "Bump"],
        iids: &[IID_TEST],
    };

    #[test]
    fn guest_calls_reach_host_methods_through_the_vtable() {
        let mut env = TestEnv::new();
        let process = env.process.clone();
        let this = process.com.create(&process, &TEST_INTERFACE, Arc::new(Counter(0.into()))).unwrap();
        let vtable = env.u32_at(this);
        assert_eq!(process.com.vtable(&process, &TEST_INTERFACE), Some(vtable));
        // `Bump` has no host implementation: its slot is a stub that names it.
        let bump = process.loader.read().unwrap().stub_at(env.u32_at(vtable + 12)).unwrap().clone();
        assert_eq!(bump.symbol, "ITestObject::Bump");
        assert!(!bump.implemented);

        let iid = env.alloc(16);
        let out = env.alloc(4);
        env.mem().write_bytes(iid, &IID_TEST).unwrap();
        assert_eq!(call_method(&mut env, this, 0, &[iid, out]), S_OK);
        assert_eq!(env.u32_at(out), this);
        env.mem().write_bytes(iid, &[9; 16]).unwrap();
        assert_eq!(call_method(&mut env, this, 0, &[iid, out]), E_NOINTERFACE);
        assert_eq!(env.u32_at(out), 0);

        assert_eq!(call_method(&mut env, this, 1, &[]), 3);
        assert_eq!(process.com.get::<Counter>(this).unwrap().0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let before = DROPS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(call_method(&mut env, this, 2, &[]), 2);
        assert_eq!(call_method(&mut env, this, 2, &[]), 1);
        assert_eq!(call_method(&mut env, this, 2, &[]), 0);
        assert_eq!(DROPS.load(std::sync::atomic::Ordering::SeqCst), before + 1);
        assert!(!process.com.is_live(this));
        assert!(process.com.get::<Counter>(this).is_none());
    }
}
