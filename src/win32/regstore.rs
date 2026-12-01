//! The Windows registry as an in-memory tree persisted to a text file.
//!
//! Key paths are absolute (`HKEY_LOCAL_MACHINE\Software\...`) and compared
//! without regard to case. String values are stored as UTF-16LE with their
//! terminator, as Windows stores them; the ANSI API converts on the way in
//! and out.
//!
//! File format, one record per line:
//! `key <path>` starts a key, `value <type> <hex data or -> <name>` adds a
//! value to the last key. Names are percent-encoded for `%` and control
//! characters.

use std::collections::BTreeMap;
use std::path::PathBuf;

pub const REG_NONE: u32 = 0;
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_BINARY: u32 = 3;
pub const REG_DWORD: u32 = 4;
pub const REG_MULTI_SZ: u32 = 7;

pub const ROOTS: &[(u32, &str)] = &[
    (0x8000_0000, "HKEY_CLASSES_ROOT"),
    (0x8000_0001, "HKEY_CURRENT_USER"),
    (0x8000_0002, "HKEY_LOCAL_MACHINE"),
    (0x8000_0003, "HKEY_USERS"),
    (0x8000_0005, "HKEY_CURRENT_CONFIG"),
];

pub fn root_name(hkey: u32) -> Option<&'static str> {
    ROOTS.iter().find(|(h, _)| *h == hkey).map(|(_, n)| *n)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    pub name: String,
    pub kind: u32,
    pub data: Vec<u8>,
}

#[derive(Default, Debug)]
struct Key {
    name: String,
    subkeys: BTreeMap<String, Key>,
    values: BTreeMap<String, Value>,
}

pub struct RegistryStore {
    root: Key,
    file: Option<PathBuf>,
}

impl RegistryStore {
    /// An empty registry with the predefined root keys; loads `file` when
    /// it exists, and saves back to it after every change.
    pub fn open(file: Option<PathBuf>) -> std::io::Result<Self> {
        let mut store = RegistryStore { root: Key::default(), file };
        for (_, name) in ROOTS {
            store.create_key(name);
        }
        if let Some(path) = store.file.clone()
            && path.exists()
        {
            let text = std::fs::read_to_string(&path)?;
            store.parse(&text);
        }
        Ok(store)
    }

    fn parse(&mut self, text: &str) {
        let mut current: Option<String> = None;
        for line in text.lines() {
            if let Some(path) = line.strip_prefix("key ") {
                self.create_key(path);
                current = Some(path.to_string());
            } else if let Some(rest) = line.strip_prefix("value ") {
                let mut fields = rest.splitn(3, ' ');
                let (Some(kind), Some(hex), name) = (fields.next(), fields.next(), fields.next()) else { continue };
                let (Some(path), Ok(kind)) = (&current, kind.parse::<u32>()) else { continue };
                let data = if hex == "-" { Vec::new() } else { from_hex(hex) };
                let name = unescape(name.unwrap_or(""));
                self.insert_value(path, Value { name, kind, data });
            }
        }
    }

    fn serialize(&self) -> String {
        let mut out = String::new();
        fn walk(key: &Key, path: &str, out: &mut String) {
            out.push_str(&format!("key {path}\n"));
            for value in key.values.values() {
                let hex = if value.data.is_empty() { "-".to_string() } else { to_hex(&value.data) };
                out.push_str(&format!("value {} {} {}\n", value.kind, hex, escape(&value.name)));
            }
            for sub in key.subkeys.values() {
                walk(sub, &format!("{path}\\{}", sub.name), out);
            }
        }
        for sub in self.root.subkeys.values() {
            walk(sub, &sub.name, &mut out);
        }
        out
    }

    /// Writes the registry to its file, if it has one.
    pub fn save(&self) -> std::io::Result<()> {
        match &self.file {
            Some(path) => std::fs::write(path, self.serialize()),
            None => Ok(()),
        }
    }

    fn parts(path: &str) -> impl Iterator<Item = &str> {
        path.split('\\').filter(|p| !p.is_empty())
    }

    fn key(&self, path: &str) -> Option<&Key> {
        let mut key = &self.root;
        for part in Self::parts(path) {
            key = key.subkeys.get(&part.to_lowercase())?;
        }
        Some(key)
    }

    fn key_mut(&mut self, path: &str) -> Option<&mut Key> {
        let mut key = &mut self.root;
        for part in Self::parts(path) {
            key = key.subkeys.get_mut(&part.to_lowercase())?;
        }
        Some(key)
    }

    pub fn key_exists(&self, path: &str) -> bool {
        self.key(path).is_some()
    }

    /// Creates the key and its missing parents; returns true when the key
    /// did not exist before.
    pub fn create_key(&mut self, path: &str) -> bool {
        let mut key = &mut self.root;
        let mut created = false;
        for part in Self::parts(path) {
            key = key.subkeys.entry(part.to_lowercase()).or_insert_with(|| {
                created = true;
                Key { name: part.to_string(), ..Key::default() }
            });
        }
        created
    }

    /// Deletes a key that has no subkeys.
    pub fn delete_key(&mut self, path: &str) -> bool {
        let Some((parent, name)) = path.trim_end_matches('\\').rsplit_once('\\') else { return false };
        let Some(parent) = self.key_mut(parent) else { return false };
        match parent.subkeys.get(&name.to_lowercase()) {
            Some(key) if key.subkeys.is_empty() => {
                parent.subkeys.remove(&name.to_lowercase());
                true
            }
            _ => false,
        }
    }

    pub fn value(&self, path: &str, name: &str) -> Option<&Value> {
        self.key(path)?.values.get(&name.to_lowercase())
    }

    /// Sets a value; the key must exist.
    pub fn set_value(&mut self, path: &str, value: Value) -> bool {
        self.insert_value(path, value)
    }

    fn insert_value(&mut self, path: &str, value: Value) -> bool {
        match self.key_mut(path) {
            Some(key) => {
                key.values.insert(value.name.to_lowercase(), value);
                true
            }
            None => false,
        }
    }

    pub fn delete_value(&mut self, path: &str, name: &str) -> bool {
        self.key_mut(path).is_some_and(|k| k.values.remove(&name.to_lowercase()).is_some())
    }

    pub fn subkey_name(&self, path: &str, index: usize) -> Option<&str> {
        self.key(path)?.subkeys.values().nth(index).map(|k| k.name.as_str())
    }

    pub fn value_at(&self, path: &str, index: usize) -> Option<&Value> {
        self.key(path)?.values.values().nth(index)
    }

    /// The stored spelling of a key path.
    pub fn canonical(&self, path: &str) -> Option<String> {
        let mut key = &self.root;
        let mut out = Vec::new();
        for part in Self::parts(path) {
            key = key.subkeys.get(&part.to_lowercase())?;
            out.push(key.name.clone());
        }
        Some(out.join("\\"))
    }
}

fn to_hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()).collect()
}

fn escape(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c == '%' || c.is_control() {
            for b in c.to_string().bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unescape(text: &str) -> String {
    let mut bytes = Vec::new();
    let raw = text.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && let Some(b) = text.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            bytes.push(b);
            i += 3;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// UTF-16LE bytes with a terminator, the stored form of `REG_SZ`.
pub fn sz_data(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win32::testing::TempDir;

    #[test]
    fn keys_and_values_ignore_case() {
        let mut reg = RegistryStore::open(None).unwrap();
        assert!(reg.key_exists("HKEY_LOCAL_MACHINE"));
        assert!(reg.create_key("HKEY_LOCAL_MACHINE\\Software\\Ubisoft\\XIII"));
        assert!(!reg.create_key("hkey_local_machine\\SOFTWARE\\ubisoft\\xiii"));
        assert_eq!(reg.canonical("hkey_local_machine\\software").unwrap(), "HKEY_LOCAL_MACHINE\\Software");
        let v = Value { name: "Path".into(), kind: REG_SZ, data: sz_data("C:\\XIII") };
        assert!(reg.set_value("HKEY_LOCAL_MACHINE\\Software\\Ubisoft\\XIII", v.clone()));
        assert_eq!(reg.value("HKEY_LOCAL_MACHINE\\software\\ubisoft\\xiii", "PATH"), Some(&v));
        assert!(!reg.set_value("HKEY_LOCAL_MACHINE\\Nope", v.clone()));
        assert_eq!(reg.subkey_name("HKEY_LOCAL_MACHINE\\Software", 0), Some("Ubisoft"));
        assert!(!reg.delete_key("HKEY_LOCAL_MACHINE\\Software"), "keys with subkeys stay");
        assert!(reg.delete_value("HKEY_LOCAL_MACHINE\\Software\\Ubisoft\\XIII", "path"));
        assert!(reg.delete_key("HKEY_LOCAL_MACHINE\\Software\\Ubisoft\\XIII"));
        assert!(!reg.key_exists("HKEY_LOCAL_MACHINE\\Software\\Ubisoft\\XIII"));
    }

    #[test]
    fn persists_to_file() {
        let dir = TempDir::new("reg");
        let file = dir.path().join("registry.txt");
        {
            let mut reg = RegistryStore::open(Some(file.clone())).unwrap();
            reg.create_key("HKEY_CURRENT_USER\\Software\\Test");
            for (name, kind, data) in [
                ("", REG_SZ, sz_data("default")),
                ("Weird %name\twith tab", REG_DWORD, vec![1, 0, 0, 0]),
                ("Empty", REG_BINARY, vec![]),
            ] {
                reg.set_value("HKEY_CURRENT_USER\\Software\\Test", Value { name: name.into(), kind, data });
            }
            reg.save().unwrap();
        }
        let reg = RegistryStore::open(Some(file)).unwrap();
        let key = "HKEY_CURRENT_USER\\Software\\Test";
        assert_eq!(reg.value(key, "").unwrap().data, sz_data("default"));
        assert_eq!(reg.value(key, "weird %NAME\twith tab").unwrap().data, vec![1, 0, 0, 0]);
        assert_eq!(reg.value(key, "Weird %name\twith tab").unwrap().name, "Weird %name\twith tab");
        assert_eq!(reg.value(key, "empty").unwrap().kind, REG_BINARY);
        assert_eq!(reg.canonical(key).unwrap(), key);
    }
}
