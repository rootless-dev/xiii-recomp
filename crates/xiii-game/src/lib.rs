//! What the game runtime and the installer both need to know: the game's
//! modules and executable format, where an installed game keeps its files
//! inside the macOS app bundle, and where the runtime writes its data and
//! logs.

pub mod layout;
pub mod logs;
pub mod pe;
#[cfg(any(test, feature = "test-support"))]
pub mod pe_builder;

use std::path::{Path, PathBuf};

/// Every module shipped with the game that runs as recompiled guest code.
pub const GAME_MODULES: &[&str] = &[
    "XIII.exe",
    "Core.dll",
    "Engine.dll",
    "D3DDrv.dll",
    "WinDrv.dll",
    "Window.dll",
    "GUI.dll",
    "HXAudio.dll",
    "IpDrv.dll",
    "Xiii.dll",
    "XIDPawn.dll",
    "XIDCine.dll",
    "XIIIMP.dll",
    "UWeb.dll",
    "binkw32.dll",
    "msvcr70.dll",
    "msvci70.dll",
    "MSVCRT.dll",
];

/// The entry `name` of `dir`: the file of exactly that name, or else any
/// entry (file or directory) whose name matches without regard to case.
pub fn find_file_nocase(dir: &Path, name: &str) -> Option<PathBuf> {
    let exact = dir.join(name);
    if exact.is_file() {
        return Some(exact);
    }
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name))
        .map(|e| e.path())
}

/// The directory `name` of `dir`, matched without regard to case, spelled
/// as it is on disk. An exact match wins over other spellings.
pub fn find_dir_nocase(dir: &Path, name: &str) -> Option<PathBuf> {
    let matches: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name))
        .map(|e| e.path())
        .collect();
    let exact = matches.iter().position(|p| p.file_name().is_some_and(|n| n == name));
    exact.or((!matches.is_empty()).then_some(0)).map(|i| matches[i].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_entries_whatever_their_case() {
        let dir = std::env::temp_dir().join(format!("xiii-game-nocase-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("System")).unwrap();
        std::fs::write(dir.join("System/XIII.exe"), b"MZ").unwrap();
        assert_eq!(find_dir_nocase(&dir, "system"), Some(dir.join("System")));
        assert!(find_file_nocase(&dir.join("System"), "xiii.EXE").is_some_and(|p| p.is_file()));
        assert_eq!(find_dir_nocase(&dir.join("System"), "xiii.exe"), None);
        assert_eq!(find_file_nocase(&dir, "Maps"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
