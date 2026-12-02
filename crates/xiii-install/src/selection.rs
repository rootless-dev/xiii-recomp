//! Which files of a game folder go into the app bundle.
//!
//! Every directory of the game is kept, empty ones included: the runtime
//! sends the game's writes to the data directory and only creates
//! directories there that also exist in the game directory (`Save`,
//! `MapsUser`). Left out are:
//!
//! - files lying directly in the game folder: store metadata, icons,
//!   uninstallers, shortcuts, web caches, manuals and readmes;
//! - Windows tools the runtime never loads: `UCC.exe`, `XIIIEd.exe` and
//!   `ServerLauncher.exe` (the runtime only loads `XIII.exe` and its DLLs);
//! - what a previous run on Windows wrote: logs, `XIII.ini`, `User.ini`,
//!   `Running.ini` (the game rebuilds them from `Default.ini` and
//!   `DefUser.ini`) and the saves in `Save` (the app keeps its saves in the
//!   data directory);
//! - Finder and version-control clutter.

use std::io;
use std::path::{Path, PathBuf};

/// Files of `system/` that the bundle leaves out.
const SYSTEM_EXCLUDED: &[&str] =
    &["ucc.exe", "xiiied.exe", "serverlauncher.exe", "xiii.ini", "user.ini", "running.ini"];

/// Files left out wherever they are.
const EXCLUDED_ANYWHERE: &[&str] = &["debug_video.txt", "vssver.scc", "thumbs.db", "desktop.ini"];

/// What gets copied from a game folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyPlan {
    /// Directories, relative to the game folder, parents before children.
    pub dirs: Vec<PathBuf>,
    /// Files, relative to the game folder, with their sizes.
    pub files: Vec<(PathBuf, u64)>,
    /// Total size of the files.
    pub bytes: u64,
}

/// Whether the file at `relative` (a path inside the game folder) is
/// copied into the bundle.
pub fn is_copied_file(relative: &Path) -> bool {
    let parts: Vec<String> =
        relative.components().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase()).collect();
    let Some((name, dirs)) = parts.split_last() else { return false };
    if dirs.is_empty() || name.starts_with('.') || name.ends_with(".log") {
        return false;
    }
    if EXCLUDED_ANYWHERE.contains(&name.as_str()) {
        return false;
    }
    match dirs[0].as_str() {
        "system" if dirs.len() == 1 => !SYSTEM_EXCLUDED.contains(&name.as_str()),
        "save" => false,
        _ => true,
    }
}

/// Whether the directory at `relative` is copied.
fn is_copied_dir(relative: &Path) -> bool {
    !relative.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

/// Lists what is copied from the game folder `root`. Symbolic links are
/// not followed and not copied.
pub fn plan(root: &Path) -> io::Result<CopyPlan> {
    let mut plan = CopyPlan::default();
    let mut pending = vec![PathBuf::new()];
    while let Some(dir) = pending.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(root.join(&dir))?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let relative = dir.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() && is_copied_dir(&relative) {
                plan.dirs.push(relative.clone());
                subdirs.push(relative);
            } else if kind.is_file() && is_copied_file(&relative) {
                let size = entry.metadata()?.len();
                plan.bytes += size;
                plan.files.push((relative, size));
            }
        }
        // Reversed so that the stack visits them in name order.
        pending.extend(subdirs.into_iter().rev());
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copied(path: &str) -> bool {
        is_copied_file(Path::new(path))
    }

    #[test]
    fn game_files_are_copied() {
        for path in [
            "system/XIII.exe",
            "System/Core.dll",
            "system/Default.ini",
            "system/DefUser.ini",
            "system/Editor.dll",
            "system/PC/something.dat",
            "Maps/Amos01.unr",
            "Sounds/PC/defaultmulti.hsc",
            "TexturesPC/XIIIMenu.utx",
            "Help/XIIILogo.bmp",
            "Video/Cine00.bik",
        ] {
            assert!(copied(path), "{path}");
        }
    }

    #[test]
    fn windows_extras_and_user_state_are_left_out() {
        for path in [
            "unins000.exe",
            "goggame-1207658920.ico",
            "Launch XIII.lnk",
            "webcache.zip",
            "Manual.pdf",
            "EULA.txt",
            "system/UCC.exe",
            "system/XIIIEd.exe",
            "System/ServerLauncher.EXE",
            "system/XIII.ini",
            "system/User.ini",
            "system/xiii.log",
            "system/Debug_video.txt",
            "system/vssver.scc",
            "Save/carlos.pro",
            "Save/Profiles/one.pro",
            "Maps/.DS_Store",
        ] {
            assert!(!copied(path), "{path}");
        }
    }

    #[test]
    fn plan_keeps_every_directory_and_sums_the_sizes() {
        let root = std::env::temp_dir().join(format!("xiii-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["system", "Maps", "MapsUser", "Save/Profiles", ".git"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("system/XIII.exe"), [0u8; 10]).unwrap();
        std::fs::write(root.join("system/UCC.exe"), [0u8; 7]).unwrap();
        std::fs::write(root.join("Maps/Entry.unr"), [0u8; 5]).unwrap();
        std::fs::write(root.join("Save/old.pro"), [0u8; 3]).unwrap();
        std::fs::write(root.join("unins000.exe"), [0u8; 3]).unwrap();
        std::os::unix::fs::symlink(root.join("Maps"), root.join("Maps/loop")).unwrap();

        let plan = plan(&root).unwrap();
        let dirs: Vec<&str> = plan.dirs.iter().map(|d| d.to_str().unwrap()).collect();
        assert_eq!(dirs, ["Maps", "MapsUser", "Save", "system", "Save/Profiles"]);
        let files: Vec<(&str, u64)> = plan.files.iter().map(|(f, s)| (f.to_str().unwrap(), *s)).collect();
        assert_eq!(files, [("Maps/Entry.unr", 5), ("system/XIII.exe", 10)]);
        assert_eq!(plan.bytes, 15);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
