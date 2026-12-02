//! Turns a Windows installation of XIII into a self-contained macOS app:
//! checks the game folder, copies the game files into an app bundle with
//! the runtime, gives it the game's icon, signs it, and finds, refreshes or
//! removes it later.

pub mod bundle;
pub mod copy;
pub mod icon;
pub mod install;
pub mod places;
pub mod selection;
pub mod sign;
pub mod validate;

use std::path::PathBuf;

/// File name of the runtime executable shipped with the installer.
pub const RUNTIME_NAME: &str = "xiii-recomp";

/// The runtime executable to put into game bundles: `XIII_RUNTIME` from
/// the environment, or else the `xiii-recomp` next to the running
/// executable (in the installer app's `Contents/MacOS`, or in Cargo's
/// target directory during development).
pub fn runtime_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("XIII_RUNTIME").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let exe = std::env::current_exe().ok()?;
    let path = exe.parent()?.join(RUNTIME_NAME);
    path.is_file().then_some(path)
}
