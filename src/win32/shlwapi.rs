//! SHLWAPI: the `Path*` string helpers the game imports. They only edit
//! strings in guest buffers of `MAX_PATH` characters.

use super::abi::{Ctx, stdcall};
use super::kernel32::Enc;
use super::table::HostTable;
use crate::mem::Fault;

const MAX_PATH: usize = 260;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

pub fn register(t: &mut HostTable) {
    let s = "shlwapi";
    t.add(s, "PathAddBackslashA", stdcall!(path_add_backslash_a));
    t.add(s, "PathAppendA", stdcall!(path_append_a));
    t.add(s, "PathCanonicalizeA", stdcall!(path_canonicalize_a));
    t.add(s, "PathRemoveFileSpecA", stdcall!(path_remove_file_spec_a));
    t.add(s, "PathSkipRootA", stdcall!(path_skip_root_a));
    t.add(s, "PathRelativePathToA", stdcall!(path_relative_path_to_a));
}

/// Length of the root of `path` (`C:\`, `\`, `\\server\share\`), if any.
fn root_len(path: &str) -> Option<usize> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Some(if b.get(2) == Some(&b'\\') { 3 } else { 2 });
    }
    if path.starts_with("\\\\") {
        let mut slashes = 0;
        for (i, &c) in b.iter().enumerate().skip(2) {
            if c == b'\\' {
                slashes += 1;
                if slashes == 2 {
                    return Some(i + 1);
                }
            }
        }
        return Some(b.len());
    }
    path.starts_with('\\').then_some(1)
}

/// Removes `.` and `..` components, keeping the root.
pub fn canonicalize(path: &str) -> String {
    let root = root_len(path).unwrap_or(0);
    let (prefix, rest) = path.split_at(root);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let mut out = prefix.to_string();
    if prefix.len() == 2 && !parts.iter().all(|p| p.is_empty()) {
        out.push('\\');
    }
    out.push_str(&parts.join("\\"));
    if out.is_empty() { "\\".to_string() } else { out }
}

fn combine(dir: &str, more: &str) -> String {
    let more = more.trim_start_matches('\\');
    if root_len(more).is_some() || dir.is_empty() {
        return canonicalize(more);
    }
    let separator = if dir.ends_with('\\') { "" } else { "\\" };
    canonicalize(&format!("{dir}{separator}{more}"))
}

fn write_path(ctx: &Ctx, buf: u32, path: &str) -> Result<bool, Fault> {
    if Enc::A.len(path) as usize >= MAX_PATH {
        return Ok(false);
    }
    Enc::A.write(ctx.mem(), buf, path)?;
    Ok(true)
}

fn path_add_backslash_a(ctx: &mut Ctx, path: u32) -> Result<u32, Fault> {
    let mut s = Enc::A.read(ctx.mem(), path)?;
    if !s.ends_with('\\') {
        s.push('\\');
        if !write_path(ctx, path, &s)? {
            return Ok(0);
        }
    }
    Ok(path + Enc::A.len(&s))
}

fn path_append_a(ctx: &mut Ctx, path: u32, more: u32) -> Result<bool, Fault> {
    let base = Enc::A.read(ctx.mem(), path)?;
    let more = Enc::A.read(ctx.mem(), more)?;
    write_path(ctx, path, &combine(&base, &more))
}

fn path_canonicalize_a(ctx: &mut Ctx, dst: u32, src: u32) -> Result<bool, Fault> {
    let source = Enc::A.read(ctx.mem(), src)?;
    write_path(ctx, dst, &canonicalize(&source))
}

fn path_remove_file_spec_a(ctx: &mut Ctx, path: u32) -> Result<bool, Fault> {
    let s = Enc::A.read(ctx.mem(), path)?;
    let root = root_len(&s).unwrap_or(0);
    let cut = match s[root..].rfind('\\') {
        Some(i) => root + i,
        None => root,
    };
    if cut >= s.len() {
        return Ok(false);
    }
    Enc::A.write(ctx.mem(), path, &s[..cut])?;
    Ok(true)
}

fn path_skip_root_a(ctx: &mut Ctx, path: u32) -> Result<u32, Fault> {
    let s = Enc::A.read(ctx.mem(), path)?;
    Ok(match root_len(&s) {
        Some(len) if !(len == 2 && s.len() >= 2 && &s[1..2] == ":") => path + Enc::A.len(&s[..len]),
        _ => 0,
    })
}

fn components(path: &str) -> Vec<&str> {
    path.split('\\').filter(|p| !p.is_empty()).collect()
}

/// `..\` steps from the directory `from` to `to`, or `None` when they do
/// not share a root.
pub fn relative_path(from_dir: &str, to: &str) -> Option<String> {
    let from = components(from_dir);
    let target = components(to);
    if from.is_empty() || target.is_empty() || !from[0].eq_ignore_ascii_case(target[0]) {
        return None;
    }
    let common = from.iter().zip(&target).take_while(|(a, b)| a.eq_ignore_ascii_case(b)).count();
    let mut out = if common == from.len() { ".".to_string() } else { vec![".."; from.len() - common].join("\\") };
    for part in &target[common..] {
        out.push('\\');
        out.push_str(part);
    }
    Some(out)
}

fn path_relative_path_to_a(ctx: &mut Ctx, out: u32, from: u32, from_attrs: u32, to: u32, _to_attrs: u32) -> Result<bool, Fault> {
    let from = Enc::A.read(ctx.mem(), from)?;
    let to = Enc::A.read(ctx.mem(), to)?;
    let from_dir = if from_attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        from
    } else {
        match from.rfind('\\') {
            Some(i) => from[..i].to_string(),
            None => String::new(),
        }
    };
    match relative_path(&from_dir, &to) {
        Some(path) => write_path(ctx, out, &path),
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TestEnv;

    #[test]
    fn pure_helpers() {
        assert_eq!(canonicalize("C:\\a\\.\\b\\..\\c"), "C:\\a\\c");
        assert_eq!(canonicalize("C:\\..\\x"), "C:\\x");
        assert_eq!(canonicalize("a\\..\\.."), "\\");
        assert_eq!(combine("C:\\XIII\\System", "..\\Maps"), "C:\\XIII\\Maps");
        assert_eq!(combine("C:\\XIII\\", "\\Save"), "C:\\XIII\\Save");
        assert_eq!(relative_path("C:\\XIII\\System", "C:\\XIII\\Maps\\a.unr").unwrap(), "..\\Maps\\a.unr");
        assert_eq!(relative_path("C:\\XIII", "c:\\xiii\\System\\x.ini").unwrap(), ".\\System\\x.ini");
        assert!(relative_path("C:\\XIII", "D:\\x").is_none());
    }

    #[test]
    fn guest_calls() {
        let mut env = TestEnv::new();
        let buf = env.alloc(260);
        Enc::A.write(env.mem(), buf, "C:\\XIII").unwrap();
        assert_eq!(env.call("shlwapi", "PathAddBackslashA", &[buf]), buf + 8);
        assert_eq!(env.read_cstr(buf), "C:\\XIII\\");
        let more = env.cstr("System\\..\\Maps");
        assert_eq!(env.call("shlwapi", "PathAppendA", &[buf, more]), 1);
        assert_eq!(env.read_cstr(buf), "C:\\XIII\\Maps");
        let src = env.cstr("C:\\XIII\\.\\System\\..\\Help");
        let dst = env.alloc(260);
        assert_eq!(env.call("shlwapi", "PathCanonicalizeA", &[dst, src]), 1);
        assert_eq!(env.read_cstr(dst), "C:\\XIII\\Help");
        assert_eq!(env.call("shlwapi", "PathRemoveFileSpecA", &[dst]), 1);
        assert_eq!(env.read_cstr(dst), "C:\\XIII");
        assert_eq!(env.call("shlwapi", "PathRemoveFileSpecA", &[dst]), 1);
        assert_eq!(env.read_cstr(dst), "C:\\");
        assert_eq!(env.call("shlwapi", "PathRemoveFileSpecA", &[dst]), 0);
        let rooted = env.cstr("C:\\XIII\\x");
        assert_eq!(env.call("shlwapi", "PathSkipRootA", &[rooted]), rooted + 3);
        let relative = env.cstr("XIII");
        assert_eq!(env.call("shlwapi", "PathSkipRootA", &[relative]), 0);
        let from = env.cstr("C:\\XIII\\System\\XIII.exe");
        let to = env.cstr("C:\\XIII\\Maps\\a.unr");
        assert_eq!(env.call("shlwapi", "PathRelativePathToA", &[dst, from, 0, to, 0]), 1);
        assert_eq!(env.read_cstr(dst), "..\\Maps\\a.unr");
    }
}
