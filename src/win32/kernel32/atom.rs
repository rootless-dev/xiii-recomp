//! The global atom table (`GlobalAddAtom` and friends).
//!
//! String atoms are numbered from 0xC000 and compared without regard to
//! case; each `Add` of an existing string counts a reference that
//! `GlobalDeleteAtom` releases. Integer atoms (`MAKEINTATOM(n)` or the
//! string `#n`, 1..=0xBFFF) stand for themselves and are never stored.

use std::collections::HashMap;

use super::{Enc, ERROR_INVALID_PARAMETER, copy_out};
use crate::mem::Fault;
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::table::HostTable;

const ERROR_FILE_NOT_FOUND: u32 = 2;
const FIRST_STRING_ATOM: u16 = 0xC000;
const MAX_INTEGER_ATOM: u32 = 0xBFFF;
const MAX_NAME: usize = 255;

#[derive(Default)]
pub struct AtomTable {
    /// Atom to (name as first added, references).
    atoms: HashMap<u16, (String, u32)>,
    by_name: HashMap<String, u16>,
    next: u16,
}

/// What an atom argument names.
enum AtomName {
    Integer(u16),
    Text(String),
}

impl AtomTable {
    fn add(&mut self, name: &str) -> Option<u16> {
        let key = name.to_lowercase();
        if let Some(&atom) = self.by_name.get(&key) {
            self.atoms.get_mut(&atom)?.1 += 1;
            return Some(atom);
        }
        let start = self.next.max(FIRST_STRING_ATOM);
        let atom = (start..=u16::MAX).chain(FIRST_STRING_ATOM..start).find(|a| !self.atoms.contains_key(a))?;
        self.next = atom.wrapping_add(1);
        self.atoms.insert(atom, (name.to_string(), 1));
        self.by_name.insert(key, atom);
        Some(atom)
    }

    fn find(&self, name: &str) -> Option<u16> {
        self.by_name.get(&name.to_lowercase()).copied()
    }

    fn delete(&mut self, atom: u16) -> bool {
        let Some(entry) = self.atoms.get_mut(&atom) else { return false };
        entry.1 -= 1;
        if entry.1 == 0 {
            let name = entry.0.to_lowercase();
            self.atoms.remove(&atom);
            self.by_name.remove(&name);
        }
        true
    }

    fn name(&self, atom: u16) -> Option<&str> {
        self.atoms.get(&atom).map(|(name, _)| name.as_str())
    }
}

pub fn register(t: &mut HostTable) {
    let k = "kernel32";
    t.add(k, "GlobalAddAtomA", stdcall!(global_add_atom_a));
    t.add(k, "GlobalAddAtomW", stdcall!(global_add_atom_w));
    t.add(k, "GlobalFindAtomA", stdcall!(global_find_atom_a));
    t.add(k, "GlobalFindAtomW", stdcall!(global_find_atom_w));
    t.add(k, "GlobalDeleteAtom", stdcall!(global_delete_atom));
    t.add(k, "GlobalGetAtomNameA", stdcall!(global_get_atom_name_a));
    t.add(k, "GlobalGetAtomNameW", stdcall!(global_get_atom_name_w));
}

/// Decodes an atom name argument: `MAKEINTATOM` values, `#n` strings and
/// plain names. `None` for invalid names.
fn atom_name(ctx: &Ctx, ptr: u32, enc: Enc) -> Result<Option<AtomName>, Fault> {
    if ptr <= 0xFFFF {
        return Ok((1..=MAX_INTEGER_ATOM).contains(&ptr).then_some(AtomName::Integer(ptr as u16)));
    }
    let name = enc.read(ctx.mem(), ptr)?;
    if let Some(digits) = name.strip_prefix('#') {
        return Ok(digits
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=MAX_INTEGER_ATOM).contains(n))
            .map(|n| AtomName::Integer(n as u16)));
    }
    Ok((!name.is_empty() && name.chars().count() <= MAX_NAME).then_some(AtomName::Text(name)))
}

fn global_add_atom(ctx: &mut Ctx, ptr: u32, enc: Enc) -> Result<u32, Fault> {
    let atom = match atom_name(ctx, ptr, enc)? {
        Some(AtomName::Integer(n)) => Some(n),
        Some(AtomName::Text(name)) => ctx.process.atoms.lock().unwrap().add(&name),
        None => None,
    };
    Ok(match atom {
        Some(atom) => u32::from(atom),
        None => ctx.fail(ERROR_INVALID_PARAMETER, 0),
    })
}

fn global_add_atom_a(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    global_add_atom(ctx, name, Enc::A)
}

fn global_add_atom_w(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    global_add_atom(ctx, name, Enc::W)
}

fn global_find_atom(ctx: &mut Ctx, ptr: u32, enc: Enc) -> Result<u32, Fault> {
    let atom = match atom_name(ctx, ptr, enc)? {
        Some(AtomName::Integer(n)) => Some(n),
        Some(AtomName::Text(name)) => ctx.process.atoms.lock().unwrap().find(&name),
        None => None,
    };
    Ok(match atom {
        Some(atom) => u32::from(atom),
        None => ctx.fail(ERROR_FILE_NOT_FOUND, 0),
    })
}

fn global_find_atom_a(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    global_find_atom(ctx, name, Enc::A)
}

fn global_find_atom_w(ctx: &mut Ctx, name: u32) -> Result<u32, Fault> {
    global_find_atom(ctx, name, Enc::W)
}

/// Returns 0 on success, the atom itself on failure.
fn global_delete_atom(ctx: &mut Ctx, atom: u32) -> u32 {
    let atom = atom as u16;
    if u32::from(atom) <= MAX_INTEGER_ATOM && atom != 0 {
        return 0;
    }
    if ctx.process.atoms.lock().unwrap().delete(atom) { 0 } else { ctx.fail(ERROR_INVALID_PARAMETER, u32::from(atom)) }
}

fn global_get_atom_name(ctx: &mut Ctx, atom: u32, buf: u32, size: u32, enc: Enc) -> Result<u32, Fault> {
    let atom = atom as u16;
    let name = if atom != 0 && u32::from(atom) <= MAX_INTEGER_ATOM {
        Some(format!("#{atom}"))
    } else {
        ctx.process.atoms.lock().unwrap().name(atom).map(str::to_string)
    };
    let Some(name) = name else { return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0)) };
    let written = copy_out(ctx.mem(), enc, buf, size, &name)?;
    // Too small a buffer gets the truncated name, as Windows does.
    if written > enc.len(&name) {
        if size == 0 {
            return Ok(ctx.fail(ERROR_INVALID_PARAMETER, 0));
        }
        let truncated: String = name.chars().take(size as usize - 1).collect();
        enc.write(ctx.mem(), buf, &truncated)?;
        return Ok(enc.len(&truncated));
    }
    Ok(written)
}

fn global_get_atom_name_a(ctx: &mut Ctx, atom: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    global_get_atom_name(ctx, atom, buf, size, Enc::A)
}

fn global_get_atom_name_w(ctx: &mut Ctx, atom: u32, buf: u32, size: u32) -> Result<u32, Fault> {
    global_get_atom_name(ctx, atom, buf, size, Enc::W)
}

#[cfg(test)]
mod tests {
    use crate::win32::testing::TestEnv;

    #[test]
    fn string_atoms_are_counted_and_case_insensitive() {
        let mut env = TestEnv::new();
        let name = env.cstr("UnrealAltEsc");
        let atom = env.call("kernel32", "GlobalAddAtomA", &[name]);
        assert!(atom >= 0xC000);
        let upper = env.cstr("UNREALALTESC");
        assert_eq!(env.call("kernel32", "GlobalAddAtomA", &[upper]), atom);
        assert_eq!(env.call("kernel32", "GlobalFindAtomA", &[upper]), atom);
        let buf = env.alloc(64);
        assert_eq!(env.call("kernel32", "GlobalGetAtomNameA", &[atom, buf, 64]), 12);
        assert_eq!(env.read_cstr(buf), "UnrealAltEsc");
        // Two references: the first delete keeps the atom.
        assert_eq!(env.call("kernel32", "GlobalDeleteAtom", &[atom]), 0);
        assert_eq!(env.call("kernel32", "GlobalFindAtomA", &[name]), atom);
        assert_eq!(env.call("kernel32", "GlobalDeleteAtom", &[atom]), 0);
        assert_eq!(env.call("kernel32", "GlobalFindAtomA", &[name]), 0);
        assert_eq!(env.call("kernel32", "GlobalDeleteAtom", &[atom]), atom);
    }

    #[test]
    fn integer_atoms_stand_for_themselves() {
        let mut env = TestEnv::new();
        let hash = env.cstr("#1234");
        assert_eq!(env.call("kernel32", "GlobalAddAtomA", &[hash]), 1234);
        assert_eq!(env.call("kernel32", "GlobalAddAtomA", &[77]), 77);
        assert_eq!(env.call("kernel32", "GlobalAddAtomA", &[0]), 0);
        let buf = env.alloc(16);
        assert_eq!(env.call("kernel32", "GlobalGetAtomNameA", &[77, buf, 16]), 3);
        assert_eq!(env.read_cstr(buf), "#77");
    }
}
