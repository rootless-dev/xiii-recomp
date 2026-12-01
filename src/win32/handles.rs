//! Kernel object handles.
//!
//! Handle values are multiples of 4 starting at 0x100, so they never
//! collide with the pseudo-handles (-1 current process, -2 current thread)
//! or `INVALID_HANDLE_VALUE`. Objects are reference counted; closing a
//! handle drops one reference.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::fs::DirEntry;

pub const INVALID_HANDLE_VALUE: u32 = 0xFFFF_FFFF;
pub const CURRENT_PROCESS: u32 = 0xFFFF_FFFF;
pub const CURRENT_THREAD: u32 = 0xFFFF_FFFE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdStream {
    Input,
    Output,
    Error,
}

pub struct FileObject {
    pub file: std::fs::File,
    pub host: PathBuf,
    pub guest: String,
    pub access: u32,
}

pub struct FindState {
    pub entries: Vec<DirEntry>,
    pub next: usize,
}

/// A file mapping created by `CreateFileMapping`.
pub struct Mapping {
    pub file: Option<Arc<Mutex<FileObject>>>,
    pub size: u64,
    pub protect: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    Event { manual_reset: bool },
    Mutex,
    Semaphore { max: i32 },
    /// Signaled when the thread with this id exits.
    Thread(u32),
}

#[derive(Debug, Default)]
pub struct WaitState {
    pub signaled: bool,
    pub count: i32,
    pub owner: u32,
    pub recursion: u32,
    pub exit_code: u32,
}

/// An object that `WaitForSingleObject` can wait on. Its state is only
/// changed while holding the process synchronization lock.
pub struct Waitable {
    pub kind: WaitKind,
    pub state: Mutex<WaitState>,
}

impl Waitable {
    pub fn new(kind: WaitKind, state: WaitState) -> Arc<Self> {
        Arc::new(Waitable { kind, state: Mutex::new(state) })
    }

    /// Whether a wait by `thread_id` would be satisfied now.
    pub fn is_ready(&self, thread_id: u32) -> bool {
        let s = self.state.lock().unwrap();
        match self.kind {
            WaitKind::Event { .. } | WaitKind::Thread(_) => s.signaled,
            WaitKind::Mutex => s.owner == 0 || s.owner == thread_id,
            WaitKind::Semaphore { .. } => s.count > 0,
        }
    }

    /// Consumes the signal of a satisfied wait.
    pub fn acquire(&self, thread_id: u32) {
        let mut s = self.state.lock().unwrap();
        match self.kind {
            WaitKind::Event { manual_reset: false } => s.signaled = false,
            WaitKind::Event { manual_reset: true } | WaitKind::Thread(_) => {}
            WaitKind::Mutex => {
                s.owner = thread_id;
                s.recursion += 1;
            }
            WaitKind::Semaphore { .. } => s.count -= 1,
        }
    }
}

#[derive(Clone)]
pub enum Object {
    File(Arc<Mutex<FileObject>>),
    Console(StdStream),
    Find(Arc<Mutex<FindState>>),
    Waitable(Arc<Waitable>),
    /// An open registry key, by absolute path.
    Key(Arc<String>),
    Mapping(Arc<Mapping>),
    Process,
}

pub struct HandleTable {
    next: u32,
    objects: HashMap<u32, Object>,
}

impl Default for HandleTable {
    fn default() -> Self {
        HandleTable { next: 0x100, objects: HashMap::new() }
    }
}

impl HandleTable {
    pub fn insert(&mut self, object: Object) -> u32 {
        while self.objects.contains_key(&self.next) {
            self.next = self.next.wrapping_add(4).max(0x100);
        }
        let handle = self.next;
        self.next = self.next.wrapping_add(4).max(0x100);
        self.objects.insert(handle, object);
        handle
    }

    pub fn get(&self, handle: u32) -> Option<Object> {
        self.objects.get(&handle).cloned()
    }

    pub fn remove(&mut self, handle: u32) -> Option<Object> {
        self.objects.remove(&handle)
    }

    pub fn len(&self) -> usize {
        self.objects.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_unique_multiples_of_four() {
        let mut t = HandleTable::default();
        let a = t.insert(Object::Process);
        let b = t.insert(Object::Console(StdStream::Output));
        assert_eq!((a, b), (0x100, 0x104));
        assert!(t.remove(a).is_some());
        assert!(t.get(a).is_none());
        assert!(t.remove(a).is_none());
        assert!(matches!(t.get(b), Some(Object::Console(StdStream::Output))));
    }

    #[test]
    fn waitable_semantics() {
        let auto = Waitable::new(WaitKind::Event { manual_reset: false }, WaitState { signaled: true, ..Default::default() });
        assert!(auto.is_ready(1));
        auto.acquire(1);
        assert!(!auto.is_ready(1));
        let mutex = Waitable::new(WaitKind::Mutex, WaitState::default());
        mutex.acquire(4);
        assert!(mutex.is_ready(4), "owner may re-enter");
        assert!(!mutex.is_ready(8));
        let sem = Waitable::new(WaitKind::Semaphore { max: 2 }, WaitState { count: 1, ..Default::default() });
        sem.acquire(1);
        assert!(!sem.is_ready(1));
    }
}
