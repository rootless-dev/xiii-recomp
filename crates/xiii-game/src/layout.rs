//! Where things live: the game's macOS app bundle, and the directories the
//! runtime writes to.
//!
//! An installed game is a self-contained bundle:
//!
//! ```text
//! XIII.app/Contents/Info.plist
//! XIII.app/Contents/MacOS/XIII            the runtime
//! XIII.app/Contents/Resources/XIII.icns
//! XIII.app/Contents/Resources/game/       the game files (system/, Maps/, ...)
//! ```
//!
//! Whatever the game writes goes to the data directory, outside the bundle,
//! so saves survive reinstalling the app.

use std::path::{Path, PathBuf};

/// `CFBundleIdentifier` of game bundles built by the installer.
pub const BUNDLE_IDENTIFIER: &str = "dev.xiii-recomp.game";
/// File name of the game bundle.
pub const BUNDLE_NAME: &str = "XIII.app";
/// Name shown by the Finder and the Dock.
pub const DISPLAY_NAME: &str = "XIII";
/// File name of the runtime inside `Contents/MacOS`.
pub const EXECUTABLE: &str = "XIII";
/// File name of the icon inside `Contents/Resources`.
pub const ICON_FILE: &str = "XIII.icns";
/// Name of the runtime's directories under `~/Library`.
const APP_DIR: &str = "xiii-recomp";

/// `Contents` of a bundle.
pub fn contents(bundle: &Path) -> PathBuf {
    bundle.join("Contents")
}

pub fn info_plist(bundle: &Path) -> PathBuf {
    contents(bundle).join("Info.plist")
}

pub fn executable(bundle: &Path) -> PathBuf {
    contents(bundle).join("MacOS").join(EXECUTABLE)
}

pub fn resources(bundle: &Path) -> PathBuf {
    contents(bundle).join("Resources")
}

pub fn icon(bundle: &Path) -> PathBuf {
    resources(bundle).join(ICON_FILE)
}

/// The game files inside a bundle.
pub fn game_dir(bundle: &Path) -> PathBuf {
    resources(bundle).join("game")
}

/// The bundle an executable belongs to, when it sits in the bundle's
/// `Contents/MacOS` directory.
pub fn bundle_of_executable(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let is_bundle = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension().is_some_and(|e| e.eq_ignore_ascii_case("app"));
    is_bundle.then(|| bundle.to_path_buf())
}

/// Where the game's writes go: `~/Library/Application Support/xiii-recomp`.
pub fn data_dir(home: &Path) -> PathBuf {
    home.join("Library/Application Support").join(APP_DIR)
}

/// Where a game started from its bundle logs: `~/Library/Logs/xiii-recomp`.
pub fn log_dir(home: &Path) -> PathBuf {
    home.join("Library/Logs").join(APP_DIR)
}

/// The user's home directory, from `HOME`.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_inside_a_bundle_names_its_bundle() {
        let bundle = Path::new("/Applications/XIII.app");
        assert_eq!(bundle_of_executable(&executable(bundle)), Some(bundle.to_path_buf()));
        assert_eq!(game_dir(bundle), Path::new("/Applications/XIII.app/Contents/Resources/game"));
        assert_eq!(icon(bundle), Path::new("/Applications/XIII.app/Contents/Resources/XIII.icns"));
        assert_eq!(info_plist(bundle), Path::new("/Applications/XIII.app/Contents/Info.plist"));
    }

    #[test]
    fn executable_elsewhere_has_no_bundle() {
        assert_eq!(bundle_of_executable(Path::new("/usr/local/bin/xiii-recomp")), None);
        assert_eq!(bundle_of_executable(Path::new("/tmp/Contents/MacOS/XIII")), None);
        assert_eq!(bundle_of_executable(Path::new("/tmp/X.app/MacOS/XIII")), None);
        assert_eq!(bundle_of_executable(Path::new("XIII")), None);
    }

    #[test]
    fn user_directories_are_under_library() {
        let home = Path::new("/Users/someone");
        assert_eq!(data_dir(home), Path::new("/Users/someone/Library/Application Support/xiii-recomp"));
        assert_eq!(log_dir(home), Path::new("/Users/someone/Library/Logs/xiii-recomp"));
    }
}
