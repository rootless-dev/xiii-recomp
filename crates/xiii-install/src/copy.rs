//! Copies the game files into a bundle.
//!
//! On one APFS volume each file is cloned (`clonefile`): instant, and the
//! clone shares its blocks with the original until either changes, so it
//! takes no extra space. Across volumes, or on file systems without
//! clones, the file is copied.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::selection::CopyPlan;

/// How one file got to its destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Clone,
    Copy,
}

/// What a copy did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyStats {
    pub cloned: u64,
    pub copied: u64,
    pub bytes: u64,
}

/// `clonefile` flag: do not follow a symbolic link at `from`
/// (`<sys/clonefile.h>`).
const CLONE_NOFOLLOW: u32 = 0x0001;

/// Clones `from` to the new file `to`.
pub fn clone_file(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both arguments are NUL-terminated paths.
    let result = unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Whether a failed clone means "not possible here" rather than a real
/// error: another volume, or a file system without clones.
fn clone_unsupported(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EXDEV | libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL))
}

/// Puts `from` at `to`, cloning when `try_clone` and `clone` manage it and
/// copying otherwise.
pub fn place_file(
    from: &Path,
    to: &Path,
    try_clone: bool,
    clone: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<Method> {
    if try_clone {
        match clone(from, to) {
            Ok(()) => return Ok(Method::Clone),
            Err(error) if clone_unsupported(&error) => {}
            Err(error) => return Err(error),
        }
    }
    std::fs::copy(from, to)?;
    Ok(Method::Copy)
}

/// Whether two paths are on the same volume (`to` need not exist yet: its
/// closest existing ancestor counts).
pub fn same_volume(from: &Path, to: &Path) -> bool {
    let device = |path: &Path| path.ancestors().find_map(|p| std::fs::metadata(p).ok()).map(|m| m.dev());
    matches!((device(from), device(to)), (Some(a), Some(b)) if a == b)
}

/// Copies everything in `plan` from `root` into `destination` (which must
/// not exist yet), reporting the bytes done so far after every file.
pub fn copy_plan(
    plan: &CopyPlan,
    root: &Path,
    destination: &Path,
    progress: &mut dyn FnMut(u64),
) -> io::Result<CopyStats> {
    copy_plan_with(plan, root, destination, progress, &clone_file)
}

pub(crate) fn copy_plan_with(
    plan: &CopyPlan,
    root: &Path,
    destination: &Path,
    progress: &mut dyn FnMut(u64),
    clone: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<CopyStats> {
    std::fs::create_dir_all(destination)?;
    for dir in &plan.dirs {
        std::fs::create_dir_all(destination.join(dir))?;
    }
    let mut try_clone = same_volume(root, destination);
    let mut stats = CopyStats::default();
    for (file, size) in &plan.files {
        let to = destination.join(file);
        let method = place_file(&root.join(file), &to, try_clone, clone)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", file.display())))?;
        match method {
            Method::Clone => stats.cloned += 1,
            Method::Copy => {
                stats.copied += 1;
                // Once a clone failed, the others would too.
                try_clone = false;
            }
        }
        stats.bytes += size;
        progress(stats.bytes);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection;
    use crate::validate::tests::{Fixture, scratch};

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("system")).unwrap();
        std::fs::create_dir_all(root.join("Save/Profiles")).unwrap();
        std::fs::write(root.join("system/XIII.exe"), b"exe bytes").unwrap();
        std::fs::write(root.join("system/Core.dll"), vec![7u8; 5000]).unwrap();
    }

    #[test]
    fn same_volume_files_are_cloned() {
        let dir = scratch("clone");
        let _f = Fixture { root: dir.clone() };
        tree(&dir.join("src"));
        let plan = selection::plan(&dir.join("src")).unwrap();
        let mut seen = Vec::new();
        let stats = copy_plan(&plan, &dir.join("src"), &dir.join("dst"), &mut |b| seen.push(b)).unwrap();
        // The temporary directory is on the startup volume, which is APFS.
        assert_eq!(stats, CopyStats { cloned: 2, copied: 0, bytes: 5009 });
        assert_eq!(seen.last(), Some(&5009));
        assert_eq!(std::fs::read(dir.join("dst/system/XIII.exe")).unwrap(), b"exe bytes");
        assert!(dir.join("dst/Save/Profiles").is_dir());
    }

    #[test]
    fn unsupported_clones_fall_back_to_copies() {
        let dir = scratch("fallback");
        let _f = Fixture { root: dir.clone() };
        tree(&dir.join("src"));
        let plan = selection::plan(&dir.join("src")).unwrap();
        let calls = std::cell::Cell::new(0);
        let cross_volume = |_: &Path, _: &Path| -> io::Result<()> {
            calls.set(calls.get() + 1);
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        };
        let stats = copy_plan_with(&plan, &dir.join("src"), &dir.join("dst"), &mut |_| {}, &cross_volume).unwrap();
        assert_eq!(stats, CopyStats { cloned: 0, copied: 2, bytes: 5009 });
        assert_eq!(calls.get(), 1, "no clone is tried after the first one failed");
        assert_eq!(std::fs::read(dir.join("dst/system/Core.dll")).unwrap(), vec![7u8; 5000]);
    }

    #[test]
    fn real_clone_errors_are_reported() {
        let dir = scratch("clone-error");
        let _f = Fixture { root: dir.clone() };
        std::fs::write(dir.join("a"), b"a").unwrap();
        let denied = |_: &Path, _: &Path| -> io::Result<()> { Err(io::Error::from_raw_os_error(libc::EACCES)) };
        let error = place_file(&dir.join("a"), &dir.join("b"), true, &denied).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        assert_eq!(place_file(&dir.join("a"), &dir.join("c"), false, &denied).unwrap(), Method::Copy);
    }

    #[test]
    fn volumes_are_compared_through_existing_ancestors() {
        let dir = scratch("volume");
        let _f = Fixture { root: dir.clone() };
        assert!(same_volume(&dir, &dir.join("not/yet/there")));
        assert!(!same_volume(&dir, Path::new("/dev/null")));
    }
}
