//! Diagnostic scan of a raw 2352-byte CD image: checks every sector's
//! sync pattern, header address, mode, EDC and ECC, and reports the sectors
//! that are not a well-formed MODE1 sector at their own address.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};

const RAW: usize = 2352;
const SYNC: [u8; 12] = [0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0];
/// Sectors before LBA 0 (the two-second pregap) in MSF addresses.
const PREGAP: u32 = 150;
/// Anomalous sectors listed one by one before only counting.
const LISTED: usize = 64;

struct Tables {
    ecc_f: [u8; 256],
    ecc_b: [u8; 256],
    edc: [u32; 256],
}

impl Tables {
    fn new() -> Tables {
        let mut t = Tables { ecc_f: [0; 256], ecc_b: [0; 256], edc: [0; 256] };
        for i in 0..256u32 {
            let j = (i << 1) ^ if i & 0x80 != 0 { 0x11d } else { 0 };
            t.ecc_f[i as usize] = j as u8;
            t.ecc_b[(i ^ j) as usize & 0xff] = i as u8;
            let mut edc = i;
            for _ in 0..8 {
                edc = (edc >> 1) ^ if edc & 1 != 0 { 0xd801_8001 } else { 0 };
            }
            t.edc[i as usize] = edc;
        }
        t
    }

    fn edc(&self, data: &[u8]) -> u32 {
        data.iter().fold(0, |edc, &b| (edc >> 8) ^ self.edc[((edc ^ u32::from(b)) & 0xff) as usize])
    }

    /// One Reed-Solomon product code (P or Q) over `src`, written to `dest`.
    fn ecc_block(&self, src: &[u8], major_count: usize, minor_count: usize, major_mult: usize, minor_inc: usize, dest: &mut [u8]) {
        let size = major_count * minor_count;
        for major in 0..major_count {
            let mut index = (major >> 1) * major_mult + (major & 1);
            let (mut a, mut b) = (0u8, 0u8);
            for _ in 0..minor_count {
                let value = src[index];
                index += minor_inc;
                if index >= size {
                    index -= size;
                }
                a ^= value;
                b ^= value;
                a = self.ecc_f[a as usize];
            }
            a = self.ecc_b[(self.ecc_f[a as usize] ^ b) as usize];
            dest[major] = a;
            dest[major + major_count] = a ^ b;
        }
    }

    /// Whether the P and Q parity of a MODE1 sector match its contents.
    fn ecc_ok(&self, sector: &[u8]) -> bool {
        let mut p = [0u8; 172];
        let mut q = [0u8; 104];
        self.ecc_block(&sector[0xc..], 86, 24, 2, 86, &mut p);
        if p[..] != sector[0x81c..0x8c8] {
            return false;
        }
        self.ecc_block(&sector[0xc..], 52, 43, 86, 88, &mut q);
        q[..] == sector[0x8c8..0x930]
    }
}

fn bcd(value: u8) -> Option<u32> {
    let (hi, lo) = (value >> 4, value & 0xf);
    (hi < 10 && lo < 10).then_some(u32::from(hi) * 10 + u32::from(lo))
}

/// The LBA a sector header claims, if its MSF is valid BCD.
fn header_lba(sector: &[u8]) -> Option<u32> {
    let (m, s, f) = (bcd(sector[12])?, bcd(sector[13])?, bcd(sector[14])?);
    (m * 60 * 75 + s * 75 + f).checked_sub(PREGAP)
}

#[derive(Default)]
struct Counts {
    sectors: u32,
    bad_sync: u32,
    wrong_address: u32,
    not_mode1: u32,
    bad_edc: u32,
    bad_ecc: u32,
    nonzero_reserved: u32,
    uniform_fill: u32,
}

/// Scans `image` and prints a report of every anomalous sector.
pub fn scan(image: &Path) -> Result<()> {
    let file = File::open(image).with_context(|| format!("opening {}", image.display()))?;
    let length = file.metadata()?.len();
    ensure!(length % RAW as u64 == 0, "{} is not a whole number of 2352-byte sectors", image.display());
    let mut reader = BufReader::with_capacity(1 << 22, file);
    let tables = Tables::new();
    let mut counts = Counts::default();
    let mut listed = 0usize;
    let mut sector = vec![0u8; RAW];
    for lba in 0..(length / RAW as u64) as u32 {
        reader.read_exact(&mut sector)?;
        counts.sectors += 1;
        let mut problems = Vec::new();
        if sector[..12] != SYNC {
            counts.bad_sync += 1;
            problems.push("no sync".to_string());
        }
        let claimed = header_lba(&sector);
        if claimed != Some(lba) {
            counts.wrong_address += 1;
            problems.push(format!(
                "header {:02x}:{:02x}:{:02x} ({})",
                sector[12],
                sector[13],
                sector[14],
                claimed.map_or("invalid".to_string(), |c| format!("lba {c}"))
            ));
        }
        if sector[15] != 1 {
            counts.not_mode1 += 1;
            problems.push(format!("mode {}", sector[15]));
        } else {
            let stored = u32::from_le_bytes(sector[0x810..0x814].try_into().unwrap());
            if tables.edc(&sector[..0x810]) != stored {
                counts.bad_edc += 1;
                problems.push("EDC mismatch".to_string());
            }
            if sector[0x814..0x81c].iter().any(|&b| b != 0) {
                counts.nonzero_reserved += 1;
                problems.push("reserved bytes not zero".to_string());
            }
            if !tables.ecc_ok(&sector) {
                counts.bad_ecc += 1;
                problems.push("ECC mismatch".to_string());
            }
        }
        let data = &sector[16..16 + 2048];
        if data[0] != 0 && data.iter().all(|&b| b == data[0]) {
            counts.uniform_fill += 1;
            problems.push(format!("user data all {:#04x}", data[0]));
        }
        if !problems.is_empty() {
            if listed < LISTED {
                println!("lba {lba:>7}: {}", problems.join(", "));
            }
            listed += 1;
        }
    }
    println!(
        "{}: {} sectors; anomalous {listed}: bad sync {}, wrong address {}, not MODE1 {}, \
         EDC mismatch {}, ECC mismatch {}, reserved bytes set {}, uniform non-zero fill {}",
        image.display(),
        counts.sectors,
        counts.bad_sync,
        counts.wrong_address,
        counts.not_mode1,
        counts.bad_edc,
        counts.bad_ecc,
        counts.nonzero_reserved,
        counts.uniform_fill
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A MODE1 sector built by hand: sync, header, data, EDC, ECC.
    fn sector(lba: u32, fill: u8) -> Vec<u8> {
        let t = Tables::new();
        let mut s = vec![0u8; RAW];
        s[..12].copy_from_slice(&SYNC);
        let msf = lba + PREGAP;
        let to_bcd = |v: u32| ((v / 10) << 4 | (v % 10)) as u8;
        s[12] = to_bcd(msf / 4500);
        s[13] = to_bcd(msf / 75 % 60);
        s[14] = to_bcd(msf % 75);
        s[15] = 1;
        s[16..16 + 2048].iter_mut().enumerate().for_each(|(i, b)| *b = fill.wrapping_add(i as u8));
        let edc = t.edc(&s[..0x810]);
        s[0x810..0x814].copy_from_slice(&edc.to_le_bytes());
        let mut p = [0u8; 172];
        t.ecc_block(&s[0xc..], 86, 24, 2, 86, &mut p);
        s[0x81c..0x8c8].copy_from_slice(&p);
        let mut q = [0u8; 104];
        t.ecc_block(&s[0xc..], 52, 43, 86, 88, &mut q);
        s[0x8c8..0x930].copy_from_slice(&q);
        s
    }

    #[test]
    fn well_formed_sector_passes_and_corruption_is_seen() {
        let t = Tables::new();
        let mut s = sector(16, 7);
        assert_eq!(header_lba(&s), Some(16));
        assert!(t.ecc_ok(&s));
        s[100] ^= 1;
        assert!(!t.ecc_ok(&s));
        let stored = u32::from_le_bytes(s[0x810..0x814].try_into().unwrap());
        assert_ne!(t.edc(&s[..0x810]), stored);
    }
}
