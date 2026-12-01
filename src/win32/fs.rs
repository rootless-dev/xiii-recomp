//! Windows paths onto the host file system.
//!
//! The guest sees the game directory as `guest_root` (`C:\XIII` by
//! default); everything below it maps to the host game directory. Lookups
//! ignore case component by component, so they work on case-sensitive host
//! file systems and when one directory exists in several spellings (all
//! spellings are searched and their listings merged). Paths outside the
//! guest root do not exist.

use std::path::{Path, PathBuf};

pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_INVALID_NAME: u32 = 123;

pub struct FileSystem {
    root: PathBuf,
    /// Directory that receives every write, laid out like the game
    /// directory; when set, the game directory is never modified. Lookups
    /// see the overlay first.
    overlay: Option<PathBuf>,
    guest_root: String,
    cwd: String,
}

/// One directory entry as `FindFirstFile` reports it.
#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub host: Option<PathBuf>,
    pub is_dir: bool,
}

impl FileSystem {
    pub fn new(root: PathBuf, guest_root: &str, cwd: &str) -> Self {
        let mut fs = FileSystem { root, overlay: None, guest_root: String::new(), cwd: String::new() };
        fs.guest_root = fs.normalize_with("C:\\", guest_root).unwrap_or_else(|_| "C:\\".into());
        fs.cwd = fs.normalize_with("C:\\", cwd).unwrap_or_else(|_| fs.guest_root.clone());
        fs
    }

    /// Sends every write to `dir` from now on (see [`FileSystem`]).
    pub fn set_overlay(&mut self, dir: PathBuf) {
        self.overlay = Some(dir);
    }

    /// Host directories a guest path below the root is looked up in.
    fn roots(&self) -> Vec<PathBuf> {
        self.overlay.iter().cloned().chain(std::iter::once(self.root.clone())).collect()
    }

    /// Whether `host` lies in the game directory while an overlay protects
    /// it from changes.
    pub fn is_protected(&self, host: &Path) -> bool {
        self.overlay.as_ref().is_some_and(|o| !host.starts_with(o)) && host.starts_with(&self.root)
    }

    /// The host path to write a guest file to. With an overlay this is the
    /// file's place in the overlay, where an existing game file is copied
    /// first so that it can be modified.
    pub fn writable(&self, path: &str) -> Result<PathBuf, u32> {
        let target = self.resolve_for_create(path)?;
        if self.overlay.is_some() && !target.exists() {
            let full = self.normalize(path)?;
            if let Some(source) = self.resolve(&full).into_iter().find(|p| p.is_file()) {
                std::fs::copy(source, &target).map_err(|_| ERROR_PATH_NOT_FOUND)?;
            }
        }
        Ok(target)
    }

    /// Where a new file goes in the overlay, creating the directories that
    /// exist in the game directory along the way.
    fn overlay_target(&self, overlay: &Path, full: &str) -> Result<PathBuf, u32> {
        let parts = self.below_root(full).ok_or(ERROR_PATH_NOT_FOUND)?;
        let (name, dirs) = parts.split_last().ok_or(ERROR_PATH_NOT_FOUND)?;
        if self.parent_dirs(full).is_empty() {
            return Err(ERROR_PATH_NOT_FOUND);
        }
        let mut dir = overlay.to_path_buf();
        for part in dirs {
            dir = list_nocase(&dir, part).into_iter().next().unwrap_or_else(|| dir.join(part));
        }
        std::fs::create_dir_all(&dir).map_err(|_| ERROR_PATH_NOT_FOUND)?;
        Ok(list_nocase(&dir, name).into_iter().next().unwrap_or_else(|| dir.join(name)))
    }

    pub fn host_root(&self) -> &Path {
        &self.root
    }

    pub fn guest_root(&self) -> &str {
        &self.guest_root
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Changes the current directory; it must exist.
    pub fn set_cwd(&mut self, path: &str) -> Result<(), u32> {
        let full = self.normalize(path)?;
        match self.resolve(&full).into_iter().find(|p| p.is_dir()) {
            Some(_) => {
                self.cwd = full;
                Ok(())
            }
            None => Err(ERROR_PATH_NOT_FOUND),
        }
    }

    /// Absolute, canonical form of a guest path (`C:\dir\file`), with `.`
    /// and `..` resolved, `/` turned into `\` and trailing dots and spaces
    /// stripped from components, as `GetFullPathName` does.
    pub fn normalize(&self, path: &str) -> Result<String, u32> {
        self.normalize_with(&self.cwd, path)
    }

    fn normalize_with(&self, cwd: &str, path: &str) -> Result<String, u32> {
        let path = path.replace('/', "\\");
        if path.is_empty() {
            return Err(ERROR_PATH_NOT_FOUND);
        }
        if path.starts_with("\\\\") {
            return Err(ERROR_INVALID_NAME);
        }
        let cwd_drive = cwd.get(..2).unwrap_or("C:").to_ascii_uppercase();
        let bytes = path.as_bytes();
        let (drive, rest, relative) = if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            let drive = path[..2].to_ascii_uppercase();
            let rest = &path[2..];
            let relative = !rest.starts_with('\\');
            (drive, rest.to_string(), relative)
        } else if path.starts_with('\\') {
            (cwd_drive.clone(), path.clone(), false)
        } else {
            (cwd_drive.clone(), path.clone(), true)
        };
        let mut parts: Vec<String> = Vec::new();
        if relative && drive == cwd_drive {
            parts.extend(cwd[2..].split('\\').filter(|p| !p.is_empty()).map(str::to_string));
        }
        for part in rest.split('\\') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ => {
                    let trimmed = part.trim_end_matches(['.', ' ']);
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed.contains(['<', '>', '"', '|', ':']) {
                        return Err(ERROR_INVALID_NAME);
                    }
                    parts.push(trimmed.to_string());
                }
            }
        }
        let mut out = drive;
        out.push('\\');
        out.push_str(&parts.join("\\"));
        Ok(out)
    }

    /// Components of a normalized path below the guest root, or `None`
    /// when the path lies outside it.
    fn below_root<'a>(&self, full: &'a str) -> Option<Vec<&'a str>> {
        let root: Vec<&str> = self.guest_root.split('\\').filter(|p| !p.is_empty()).collect();
        let parts: Vec<&str> = full.split('\\').filter(|p| !p.is_empty()).collect();
        if parts.len() < root.len() || !root.iter().zip(&parts).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
            return None;
        }
        Some(parts[root.len()..].to_vec())
    }

    /// Every existing host path a normalized guest path names (more than
    /// one when directories exist in several spellings).
    pub fn resolve(&self, full: &str) -> Vec<PathBuf> {
        let Some(parts) = self.below_root(full) else { return Vec::new() };
        let mut current = self.roots();
        for part in parts {
            let mut next = Vec::new();
            for dir in &current {
                for entry in list_nocase(dir, part) {
                    if !next.contains(&entry) {
                        next.push(entry);
                    }
                }
            }
            if next.is_empty() {
                return next;
            }
            current = next;
        }
        current
    }

    /// The host path of an existing file or directory in the game
    /// directory itself, ignoring the overlay.
    pub fn resolve_in_game(&self, path: &str) -> Result<PathBuf, u32> {
        let full = self.normalize(path)?;
        self.resolve(&full).into_iter().find(|p| p.starts_with(&self.root)).ok_or(ERROR_PATH_NOT_FOUND)
    }

    /// The host path of an existing file or directory.
    pub fn resolve_existing(&self, path: &str) -> Result<PathBuf, u32> {
        let full = self.normalize(path)?;
        if let Some(found) = self.resolve(&full).into_iter().next() {
            return Ok(found);
        }
        Err(if self.parent_dirs(&full).is_empty() { ERROR_PATH_NOT_FOUND } else { ERROR_FILE_NOT_FOUND })
    }

    /// The host path to use for a file that may not exist yet: the existing
    /// entry when there is one, otherwise the name inside an existing
    /// parent directory.
    pub fn resolve_for_create(&self, path: &str) -> Result<PathBuf, u32> {
        let full = self.normalize(path)?;
        if let Some(overlay) = &self.overlay {
            return self.overlay_target(overlay, &full);
        }
        if let Some(found) = self.resolve(&full).into_iter().next() {
            return Ok(found);
        }
        let name = full.rsplit('\\').next().filter(|n| !n.is_empty()).ok_or(ERROR_PATH_NOT_FOUND)?;
        let parent = self.parent_dirs(&full).into_iter().next().ok_or(ERROR_PATH_NOT_FOUND)?;
        Ok(parent.join(name))
    }

    fn parent_dirs(&self, full: &str) -> Vec<PathBuf> {
        match full.rsplit_once('\\') {
            Some((parent, _)) if parent.len() >= 2 => {
                let parent = if parent.len() == 2 { format!("{parent}\\") } else { parent.to_string() };
                self.resolve(&parent).into_iter().filter(|p| p.is_dir()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Entries matching a `FindFirstFile` pattern such as `..\Maps\*.unr`.
    pub fn find(&self, pattern: &str) -> Result<Vec<DirEntry>, u32> {
        let full = self.normalize(pattern)?;
        let (dir, mask) = full.rsplit_once('\\').ok_or(ERROR_PATH_NOT_FOUND)?;
        let dir = if dir.len() == 2 { format!("{dir}\\") } else { dir.to_string() };
        let dirs: Vec<PathBuf> = self.resolve(&dir).into_iter().filter(|p| p.is_dir()).collect();
        if dirs.is_empty() {
            return Err(ERROR_PATH_NOT_FOUND);
        }
        let mut out: Vec<DirEntry> = Vec::new();
        // Every directory except a drive root lists itself and its parent.
        if dir.len() > 3 {
            for dot in [".", ".."] {
                if wildcard_match(mask, dot) {
                    out.push(DirEntry { name: dot.to_string(), host: None, is_dir: true });
                }
            }
        }
        for d in dirs {
            let Ok(entries) = std::fs::read_dir(&d) else { continue };
            let mut names: Vec<_> = entries.filter_map(|e| e.ok()).collect();
            names.sort_by_key(|e| e.file_name());
            for entry in names {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == ".DS_Store" || !wildcard_match(mask, &name) {
                    continue;
                }
                if out.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
                    continue;
                }
                let is_dir = entry.path().is_dir();
                out.push(DirEntry { name, host: Some(entry.path()), is_dir });
            }
        }
        if out.is_empty() {
            return Err(ERROR_FILE_NOT_FOUND);
        }
        Ok(out)
    }

    /// The guest path of a host path below the game directory.
    pub fn guest_path_of(&self, host: &Path) -> Option<String> {
        let in_overlay = self.overlay.as_ref().and_then(|o| host.strip_prefix(o).ok());
        let rel = match in_overlay {
            Some(rel) => rel,
            None => host.strip_prefix(&self.root).ok()?,
        };
        let mut out = self.guest_root.trim_end_matches('\\').to_string();
        for part in rel.components() {
            out.push('\\');
            out.push_str(&part.as_os_str().to_string_lossy());
        }
        Some(out)
    }
}

fn list_nocase(dir: &Path, name: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let wanted = name.to_lowercase();
    let mut out: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().to_lowercase() == wanted)
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Windows wildcard matching (`*`, `?`, case-insensitive), including the
/// DOS rules that `*.*` matches every name and `name.*` matches `name`.
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    if glob(&p, &n) {
        return true;
    }
    if let Some(stem) = pattern.strip_suffix(".*")
        && !name.contains('.')
    {
        return wildcard_match(stem, name);
    }
    false
}

fn glob(p: &[char], n: &[char]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TempDir;

    fn fs_with_tree() -> (TempDir, FileSystem) {
        let dir = TempDir::new("fs");
        std::fs::create_dir_all(dir.path().join("System")).unwrap();
        std::fs::create_dir_all(dir.path().join("Maps")).unwrap();
        std::fs::write(dir.path().join("System/Default.ini"), b"x").unwrap();
        std::fs::write(dir.path().join("Maps/Level01.unr"), b"y").unwrap();
        std::fs::write(dir.path().join("Maps/level02.UNR"), b"z").unwrap();
        let fs = FileSystem::new(dir.path().to_path_buf(), "C:\\XIII", "C:\\XIII\\System");
        (dir, fs)
    }

    #[test]
    fn normalization() {
        let (_dir, fs) = fs_with_tree();
        assert_eq!(fs.normalize("..\\Maps\\a.unr").unwrap(), "C:\\XIII\\Maps\\a.unr");
        assert_eq!(fs.normalize("x/./y/../z.").unwrap(), "C:\\XIII\\System\\x\\z");
        assert_eq!(fs.normalize("\\Windows").unwrap(), "C:\\Windows");
        assert_eq!(fs.normalize("c:\\a\\..\\..\\b").unwrap(), "C:\\b");
        assert_eq!(fs.normalize("C:foo").unwrap(), "C:\\XIII\\System\\foo");
        assert_eq!(fs.normalize("D:foo").unwrap(), "D:\\foo");
        assert_eq!(fs.normalize("\\\\server\\share"), Err(ERROR_INVALID_NAME));
    }

    #[test]
    fn case_insensitive_resolution() {
        let (dir, fs) = fs_with_tree();
        let found = fs.resolve_existing("c:\\xiii\\SYSTEM\\default.INI").unwrap();
        assert_eq!(found, dir.path().join("System/Default.ini"));
        assert_eq!(fs.resolve_existing("missing.ini"), Err(ERROR_FILE_NOT_FOUND));
        assert_eq!(fs.resolve_existing("nodir\\missing.ini"), Err(ERROR_PATH_NOT_FOUND));
        assert_eq!(fs.resolve_existing("C:\\Windows\\win.ini"), Err(ERROR_PATH_NOT_FOUND));
        assert_eq!(fs.resolve_for_create("..\\maps\\New.sav").unwrap(), dir.path().join("Maps/New.sav"));
        assert_eq!(fs.resolve_for_create("..\\maps\\LEVEL01.unr").unwrap(), dir.path().join("Maps/Level01.unr"));
        assert_eq!(fs.guest_path_of(&dir.path().join("Maps/Level01.unr")).unwrap(), "C:\\XIII\\Maps\\Level01.unr");
    }

    #[test]
    fn merged_spellings_are_searched() {
        let (dir, fs) = fs_with_tree();
        // Only meaningful on case-sensitive host file systems.
        if std::fs::create_dir(dir.path().join("system")).is_ok() {
            std::fs::write(dir.path().join("system/Extra.int"), b"e").unwrap();
            assert!(fs.resolve_existing("Extra.int").is_ok());
            assert!(fs.resolve_existing("Default.ini").is_ok());
            let names: Vec<String> = fs.find("*.in?").unwrap().into_iter().map(|e| e.name).collect();
            assert!(names.contains(&"Extra.int".to_string()) && names.contains(&"Default.ini".to_string()));
        }
    }

    #[test]
    fn find_with_wildcards() {
        let (_dir, mut fs) = fs_with_tree();
        let names: Vec<String> = fs.find("..\\Maps\\*.unr").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["Level01.unr", "level02.UNR"]);
        let all: Vec<String> = fs.find("..\\Maps\\*.*").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(all, [".", "..", "Level01.unr", "level02.UNR"]);
        assert_eq!(fs.find("..\\Maps\\*.xyz").unwrap_err(), ERROR_FILE_NOT_FOUND);
        assert_eq!(fs.find("..\\Nope\\*").unwrap_err(), ERROR_PATH_NOT_FOUND);
        fs.set_cwd("..\\MAPS").unwrap();
        assert_eq!(fs.cwd(), "C:\\XIII\\MAPS");
        assert_eq!(fs.set_cwd("Nope"), Err(ERROR_PATH_NOT_FOUND));
    }

    #[test]
    fn wildcards() {
        assert!(wildcard_match("*.*", "noext"));
        assert!(wildcard_match("a?c.TXT", "abc.txt"));
        assert!(wildcard_match("file.*", "file"));
        assert!(!wildcard_match("*.u", "core.utx"));
        assert!(wildcard_match("*core*", "XIIICore.u"));
    }
}
