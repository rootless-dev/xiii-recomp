//! Per-process state of the GUI subsystems: USER32, GDI32 and
//! DirectInput. Lock order: `user`, then `gdi`, then `dinput`; none is
//! held while guest code runs.

use std::sync::{Condvar, Mutex};

use super::dinput8::DInputState;
use super::gdi32::GdiState;
use super::user32::UserState;

#[derive(Default)]
pub struct UiState {
    pub user: Mutex<UserState>,
    /// Notified whenever a message is posted, sent or answered, and when
    /// host events arrive; paired with `user`.
    pub wake: Condvar,
    pub gdi: Mutex<GdiState>,
    pub dinput: Mutex<DInputState>,
}
