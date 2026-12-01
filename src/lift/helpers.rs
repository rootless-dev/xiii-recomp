//! Runtime helpers called by lifted code, with default host implementations.
//!
//! Lifted code refers to each helper by symbol name. [`default_symbols`]
//! lists the implementations below; a runtime replaces any of them by
//! registering its own function under the same name.

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};
use std::time::Instant;

use crate::cpu::{Cpu, EAX, EBX, ECX, EDX, GuestFn};

/// Value types of helper parameters and results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Ptr,
    I32,
    F64,
}

/// Name and signature of a helper.
#[derive(Clone, Copy, Debug)]
pub struct Helper {
    pub name: &'static str,
    pub params: &'static [Ty],
    pub ret: Option<Ty>,
}

const fn helper(name: &'static str, params: &'static [Ty], ret: Option<Ty>) -> Helper {
    Helper { name, params, ret }
}

/// `fn(cpu, target)`: runs the guest code at `target` as a call. Used for
/// indirect calls and jumps and for direct ones to unknown functions.
pub const DISPATCH: Helper = helper("xiii_dispatch", &[Ty::Ptr, Ty::I32], None);
/// `fn(cpu, eip)`: an instruction the lifter does not translate. All guest
/// state is in `cpu` when it is called; execution continues after the
/// instruction when it returns, so it may emulate the instruction.
pub const UNIMPLEMENTED: Helper = helper("xiii_unimplemented_instruction", &[Ty::Ptr, Ty::I32], None);
/// `fn(cpu, eip)`: `div`/`idiv` by zero or with a quotient that overflows.
/// The lifted function returns to its caller if the helper returns.
pub const DIVIDE_ERROR: Helper = helper("xiii_divide_error", &[Ty::Ptr, Ty::I32], None);
/// `fn(cpu, eip, vector)`: `int3`, `int n`, `ud2`, `hlt` and undecodable
/// bytes (vector 6). The lifted function returns if the helper returns.
pub const INTERRUPT: Helper = helper("xiii_interrupt", &[Ty::Ptr, Ty::I32, Ty::I32], None);
/// `fn(cpu)`: `cpuid` with the leaf in EAX and subleaf in ECX.
pub const CPUID: Helper = helper("xiii_cpuid", &[Ty::Ptr], None);
/// `fn(cpu)`: `rdtsc` into EDX:EAX.
pub const RDTSC: Helper = helper("xiii_rdtsc", &[Ty::Ptr], None);
/// `fn(host_ptr) -> f64`: reads an 80-bit extended real.
pub const F80_LOAD: Helper = helper("xiii_f80_load", &[Ty::Ptr], Some(Ty::F64));
/// `fn(host_ptr, value)`: writes an 80-bit extended real.
pub const F80_STORE: Helper = helper("xiii_f80_store", &[Ty::Ptr, Ty::F64], None);
pub const SIN: Helper = helper("xiii_sin", &[Ty::F64], Some(Ty::F64));
pub const COS: Helper = helper("xiii_cos", &[Ty::F64], Some(Ty::F64));
pub const TAN: Helper = helper("xiii_tan", &[Ty::F64], Some(Ty::F64));
/// `fn(y, x) -> atan2(y, x)` for `fpatan`.
pub const ATAN2: Helper = helper("xiii_atan2", &[Ty::F64, Ty::F64], Some(Ty::F64));
/// `fn(x) -> 2^x - 1`.
pub const F2XM1: Helper = helper("xiii_f2xm1", &[Ty::F64], Some(Ty::F64));
/// `fn(x, y) -> y * log2(x)`.
pub const YL2X: Helper = helper("xiii_yl2x", &[Ty::F64, Ty::F64], Some(Ty::F64));
/// `fn(x, y) -> y * log2(x + 1)`.
pub const YL2XP1: Helper = helper("xiii_yl2xp1", &[Ty::F64, Ty::F64], Some(Ty::F64));
/// `fn(x, y) -> x * 2^trunc(y)`.
pub const SCALE: Helper = helper("xiii_fscale", &[Ty::F64, Ty::F64], Some(Ty::F64));
/// `fn(a, b) -> remainder` with a truncated quotient (`fprem`).
pub const FPREM: Helper = helper("xiii_fprem", &[Ty::F64, Ty::F64], Some(Ty::F64));
/// `fn(a, b) -> remainder` with a round-to-nearest quotient (`fprem1`).
pub const FPREM1: Helper = helper("xiii_fprem1", &[Ty::F64, Ty::F64], Some(Ty::F64));
/// `fn(a, b) -> status bits` (C0, C1, C3 = quotient bits) of `fprem`.
pub const FPREM_CC: Helper = helper("xiii_fprem_cc", &[Ty::F64, Ty::F64], Some(Ty::I32));
/// `fn(a, b) -> status bits` of `fprem1`.
pub const FPREM1_CC: Helper = helper("xiii_fprem1_cc", &[Ty::F64, Ty::F64], Some(Ty::I32));

/// `fn(cpu, host_ptr)`: `fnstenv`, with the x87 state synced into `cpu`.
pub const FNSTENV: Helper = helper("xiii_fnstenv", &[Ty::Ptr, Ty::Ptr], None);
/// `fn(cpu, host_ptr)`: `fldenv`; lifted code reloads the x87 state after it.
pub const FLDENV: Helper = helper("xiii_fldenv", &[Ty::Ptr, Ty::Ptr], None);
/// `fn(cpu, host_ptr)`: `fnsave` (environment, registers, then `fninit`).
pub const FNSAVE: Helper = helper("xiii_fnsave", &[Ty::Ptr, Ty::Ptr], None);
/// `fn(cpu, host_ptr)`: `frstor`.
pub const FRSTOR: Helper = helper("xiii_frstor", &[Ty::Ptr, Ty::Ptr], None);

/// Every helper lifted code may reference: the symbols a runtime linking
/// object-file output must provide.
#[allow(dead_code, reason = "for runtimes linking object-file output")]
pub const ALL: &[Helper] = &[
    DISPATCH,
    UNIMPLEMENTED,
    DIVIDE_ERROR,
    INTERRUPT,
    CPUID,
    RDTSC,
    F80_LOAD,
    F80_STORE,
    SIN,
    COS,
    TAN,
    ATAN2,
    F2XM1,
    YL2X,
    YL2XP1,
    SCALE,
    FPREM,
    FPREM1,
    FPREM_CC,
    FPREM1_CC,
    FNSTENV,
    FLDENV,
    FNSAVE,
    FRSTOR,
];

/// Default implementations of every helper in [`ALL`], by symbol name.
pub fn default_symbols() -> Vec<(&'static str, *const u8)> {
    vec![
        (DISPATCH.name, xiii_dispatch as *const u8),
        (UNIMPLEMENTED.name, xiii_unimplemented_instruction as *const u8),
        (DIVIDE_ERROR.name, xiii_divide_error as *const u8),
        (INTERRUPT.name, xiii_interrupt as *const u8),
        (CPUID.name, xiii_cpuid as *const u8),
        (RDTSC.name, xiii_rdtsc as *const u8),
        (F80_LOAD.name, xiii_f80_load as *const u8),
        (F80_STORE.name, xiii_f80_store as *const u8),
        (SIN.name, xiii_sin as *const u8),
        (COS.name, xiii_cos as *const u8),
        (TAN.name, xiii_tan as *const u8),
        (ATAN2.name, xiii_atan2 as *const u8),
        (F2XM1.name, xiii_f2xm1 as *const u8),
        (YL2X.name, xiii_yl2x as *const u8),
        (YL2XP1.name, xiii_yl2xp1 as *const u8),
        (SCALE.name, xiii_fscale as *const u8),
        (FPREM.name, xiii_fprem as *const u8),
        (FPREM1.name, xiii_fprem1 as *const u8),
        (FPREM_CC.name, xiii_fprem_cc as *const u8),
        (FPREM1_CC.name, xiii_fprem1_cc as *const u8),
        (FNSTENV.name, xiii_fnstenv as *const u8),
        (FLDENV.name, xiii_fldenv as *const u8),
        (FNSAVE.name, xiii_fnsave as *const u8),
        (FRSTOR.name, xiii_frstor as *const u8),
    ]
}

static GUEST_FUNCTIONS: LazyLock<RwLock<HashMap<u32, GuestFn>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Makes `f` the target of the default dispatch for guest address `guest`.
#[allow(dead_code, reason = "used by the runtime once it is wired to the lifter")]
pub fn register_guest_function(guest: u32, f: GuestFn) {
    GUEST_FUNCTIONS.write().unwrap().insert(guest, f);
}

/// Default dispatch: calls the function registered for `target`.
///
/// # Safety
/// `cpu` must point to a valid `Cpu` whose stack holds the return address.
pub unsafe extern "C" fn xiii_dispatch(cpu: *mut Cpu, target: u32) {
    let f = GUEST_FUNCTIONS.read().unwrap().get(&target).copied();
    match f {
        // SAFETY: registered functions follow the guest ABI.
        Some(f) => unsafe { f(cpu) },
        None => fatal(&format!("dispatch to unknown guest address {target:#010x}")),
    }
}

pub extern "C" fn xiii_unimplemented_instruction(_cpu: *mut Cpu, eip: u32) {
    fatal(&format!("unimplemented instruction at {eip:#010x}"));
}

pub extern "C" fn xiii_divide_error(_cpu: *mut Cpu, eip: u32) {
    fatal(&format!("divide error at {eip:#010x}"));
}

pub extern "C" fn xiii_interrupt(_cpu: *mut Cpu, eip: u32, vector: u32) {
    fatal(&format!("interrupt {vector} at {eip:#010x}"));
}

fn fatal(message: &str) -> ! {
    eprintln!("xiii-recomp: guest fault: {message}");
    std::process::abort();
}

/// CPU features advertised by the default `cpuid` (leaf 1, EDX): FPU, TSC,
/// CX8, CMOV, MMX, SSE and SSE2.
pub const CPUID_FEATURES_EDX: u32 = 1 | 1 << 4 | 1 << 8 | 1 << 15 | 1 << 23 | 1 << 25 | 1 << 26;

/// Default `cpuid`: a GenuineIntel family 6 processor with the features of
/// [`CPUID_FEATURES_EDX`] and no extended leaves.
///
/// # Safety
/// `cpu` must point to a valid `Cpu`.
pub unsafe extern "C" fn xiii_cpuid(cpu: *mut Cpu) {
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &mut *cpu };
    let leaf = cpu.regs[EAX];
    let (a, b, c, d) = match leaf {
        0 => (1, u32::from_le_bytes(*b"Genu"), u32::from_le_bytes(*b"ntel"), u32::from_le_bytes(*b"ineI")),
        1 => (0x0000_0673, 0, 0, CPUID_FEATURES_EDX),
        0x8000_0000 => (0x8000_0000, 0, 0, 0),
        _ => (0, 0, 0, 0),
    };
    cpu.regs[EAX] = a;
    cpu.regs[EBX] = b;
    cpu.regs[ECX] = c;
    cpu.regs[EDX] = d;
}

static TSC_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Default `rdtsc`: nanoseconds since the first call.
///
/// # Safety
/// `cpu` must point to a valid `Cpu`.
pub unsafe extern "C" fn xiii_rdtsc(cpu: *mut Cpu) {
    let ticks = TSC_EPOCH.elapsed().as_nanos() as u64;
    // SAFETY: guaranteed by the caller.
    let cpu = unsafe { &mut *cpu };
    cpu.regs[EAX] = ticks as u32;
    cpu.regs[EDX] = (ticks >> 32) as u32;
}

/// # Safety
/// `ptr` must be valid for reading 10 bytes.
pub unsafe extern "C" fn xiii_f80_load(ptr: *const u8) -> f64 {
    let mut bytes = [0u8; 10];
    // SAFETY: guaranteed by the caller.
    unsafe { std::ptr::copy_nonoverlapping(ptr, bytes.as_mut_ptr(), 10) };
    f80_to_f64(bytes)
}

/// # Safety
/// `ptr` must be valid for writing 10 bytes.
pub unsafe extern "C" fn xiii_f80_store(ptr: *mut u8, value: f64) {
    let bytes = f64_to_f80(value);
    // SAFETY: guaranteed by the caller.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, 10) };
}

/// Size of the 32-bit protected-mode x87 environment image.
const ENV_SIZE: usize = 28;
/// Size of the `fnsave` image: environment and eight 80-bit registers.
const SAVE_SIZE: usize = ENV_SIZE + 80;

/// Full x87 tag word: 00 valid, 01 zero, 10 special, 11 empty.
fn tag_word(cpu: &Cpu) -> u16 {
    let mut tw = 0u16;
    for p in 0..8 {
        let tag = if cpu.fpu_tags & (1 << p) == 0 {
            3
        } else {
            let v = cpu.fpu[p];
            if v == 0.0 {
                1
            } else if !v.is_normal() {
                2
            } else {
                0
            }
        };
        tw |= tag << (2 * p);
    }
    tw
}

fn store_env(cpu: &Cpu, out: &mut [u8]) {
    out[..ENV_SIZE].fill(0);
    out[0..2].copy_from_slice(&cpu.fpu_control.to_le_bytes());
    out[4..6].copy_from_slice(&cpu.fpu_status.to_le_bytes());
    out[8..10].copy_from_slice(&tag_word(cpu).to_le_bytes());
}

fn load_env(cpu: &mut Cpu, data: &[u8]) {
    cpu.fpu_control = u16::from_le_bytes([data[0], data[1]]);
    cpu.fpu_status = u16::from_le_bytes([data[4], data[5]]);
    cpu.fpu_top = u32::from(cpu.fpu_status >> 11) & 7;
    let tw = u16::from_le_bytes([data[8], data[9]]);
    cpu.fpu_tags = (0..8).filter(|p| (tw >> (2 * p)) & 3 != 3).fold(0, |t, p| t | 1 << p);
}

/// # Safety
/// `cpu` must be valid and `ptr` writable for 28 bytes.
pub unsafe extern "C" fn xiii_fnstenv(cpu: *mut Cpu, ptr: *mut u8) {
    // SAFETY: guaranteed by the caller.
    let (cpu, out) = unsafe { (&mut *cpu, std::slice::from_raw_parts_mut(ptr, ENV_SIZE)) };
    store_env(cpu, out);
    // fnstenv masks all floating-point exceptions after storing.
    cpu.fpu_control |= 0x3f;
}

/// # Safety
/// `cpu` must be valid and `ptr` readable for 28 bytes.
pub unsafe extern "C" fn xiii_fldenv(cpu: *mut Cpu, ptr: *const u8) {
    // SAFETY: guaranteed by the caller.
    let (cpu, data) = unsafe { (&mut *cpu, std::slice::from_raw_parts(ptr, ENV_SIZE)) };
    load_env(cpu, data);
}

/// # Safety
/// `cpu` must be valid and `ptr` writable for 108 bytes.
pub unsafe extern "C" fn xiii_fnsave(cpu: *mut Cpu, ptr: *mut u8) {
    // SAFETY: guaranteed by the caller.
    let (cpu, out) = unsafe { (&mut *cpu, std::slice::from_raw_parts_mut(ptr, SAVE_SIZE)) };
    store_env(cpu, out);
    for i in 0..8 {
        let p = (cpu.fpu_top as usize + i) & 7;
        out[ENV_SIZE + 10 * i..ENV_SIZE + 10 * i + 10].copy_from_slice(&f64_to_f80(cpu.fpu[p]));
    }
    cpu.fpu_control = 0x037f;
    cpu.fpu_status = 0;
    cpu.fpu_top = 0;
    cpu.fpu_tags = 0;
}

/// # Safety
/// `cpu` must be valid and `ptr` readable for 108 bytes.
pub unsafe extern "C" fn xiii_frstor(cpu: *mut Cpu, ptr: *const u8) {
    // SAFETY: guaranteed by the caller.
    let (cpu, data) = unsafe { (&mut *cpu, std::slice::from_raw_parts(ptr, SAVE_SIZE)) };
    load_env(cpu, data);
    for i in 0..8 {
        let p = (cpu.fpu_top as usize + i) & 7;
        cpu.fpu[p] = f80_to_f64(data[ENV_SIZE + 10 * i..ENV_SIZE + 10 * i + 10].try_into().unwrap());
    }
}

/// Converts an 80-bit extended real to the nearest `f64`.
pub fn f80_to_f64(bytes: [u8; 10]) -> f64 {
    let mantissa = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let top = u16::from_le_bytes([bytes[8], bytes[9]]);
    let negative = top & 0x8000 != 0;
    let exponent = i32::from(top & 0x7fff);
    let magnitude = if exponent == 0x7fff {
        if mantissa << 1 == 0 {
            f64::INFINITY
        } else {
            // Keep the top payload bits of the NaN and force it quiet.
            let payload = (mantissa << 1) >> 12;
            f64::from_bits(0x7ff8_0000_0000_0000 | payload)
        }
    } else if mantissa == 0 {
        0.0
    } else {
        // Value is mantissa * 2^(exponent - 16383 - 63); a zero exponent
        // encodes denormals with the same scale as exponent 1.
        let exponent = if exponent == 0 { 1 } else { exponent };
        scale2(mantissa as f64, exponent - 16383 - 63)
    };
    if negative { -magnitude } else { magnitude }
}

/// Converts an `f64` to the 80-bit extended format; the conversion is exact.
pub fn f64_to_f80(value: f64) -> [u8; 10] {
    let bits = value.to_bits();
    let sign = ((bits >> 63) as u16) << 15;
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (top, mantissa) = if exponent == 0x7ff {
        if fraction == 0 {
            (0x7fff, 1u64 << 63)
        } else {
            (0x7fff, 0xc000_0000_0000_0000 | (fraction << 11))
        }
    } else if exponent == 0 {
        if fraction == 0 {
            (0, 0)
        } else {
            // f64 denormal: normalise into the wider exponent range.
            let shift = fraction.leading_zeros() as i32;
            let mantissa = fraction << shift;
            let unbiased = -1022 - (shift - 11);
            ((unbiased + 16383) as u16, mantissa)
        }
    } else {
        ((exponent - 1023 + 16383) as u16, 1u64 << 63 | fraction << 11)
    };
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&mantissa.to_le_bytes());
    out[8..].copy_from_slice(&(top | sign).to_le_bytes());
    out
}

/// `x * 2^n` without intermediate overflow or underflow.
pub fn scale2(mut x: f64, mut n: i32) -> f64 {
    while n > 1000 {
        x *= f64::from_bits(((1000 + 1023) as u64) << 52);
        n -= 1000;
        if x.is_infinite() {
            return x;
        }
    }
    while n < -1000 {
        x *= f64::from_bits(((-1000 + 1023) as u64) << 52);
        n += 1000;
        if x == 0.0 {
            return x;
        }
    }
    x * f64::from_bits(((n + 1023) as u64) << 52)
}

pub extern "C" fn xiii_sin(x: f64) -> f64 {
    x.sin()
}

pub extern "C" fn xiii_cos(x: f64) -> f64 {
    x.cos()
}

pub extern "C" fn xiii_tan(x: f64) -> f64 {
    x.tan()
}

pub extern "C" fn xiii_atan2(y: f64, x: f64) -> f64 {
    y.atan2(x)
}

pub extern "C" fn xiii_f2xm1(x: f64) -> f64 {
    (x * std::f64::consts::LN_2).exp_m1()
}

pub extern "C" fn xiii_yl2x(x: f64, y: f64) -> f64 {
    y * x.log2()
}

pub extern "C" fn xiii_yl2xp1(x: f64, y: f64) -> f64 {
    y * x.ln_1p() / std::f64::consts::LN_2
}

pub extern "C" fn xiii_fscale(x: f64, y: f64) -> f64 {
    let n = y.trunc();
    if n.is_nan() {
        return f64::NAN;
    }
    scale2(x, n.clamp(-100_000.0, 100_000.0) as i32)
}

pub extern "C" fn xiii_fprem(a: f64, b: f64) -> f64 {
    a % b
}

/// IEEE remainder: `a - b * q` with `q` the quotient rounded to nearest even.
pub extern "C" fn xiii_fprem1(a: f64, b: f64) -> f64 {
    let r = a % b;
    if !r.is_finite() || r == 0.0 {
        return r;
    }
    let half = b.abs() / 2.0;
    let q_odd = quotient_low_bits(a, b, r) & 1 == 1;
    if r.abs() > half || (r.abs() == half && q_odd) {
        r - b.abs().copysign(r)
    } else {
        r
    }
}

fn quotient_low_bits(a: f64, b: f64, r: f64) -> u32 {
    let q = ((a - r) / b).abs();
    if q.is_finite() { (q % 8.0) as u32 } else { 0 }
}

/// x87 condition bits for a quotient: C0 = Q2, C3 = Q1, C1 = Q0; C2 = 0.
fn quotient_cc(q: u32) -> i32 {
    let c0 = (q >> 2) & 1;
    let c3 = (q >> 1) & 1;
    let c1 = q & 1;
    (c0 << 8 | c1 << 9 | c3 << 14) as i32
}

pub extern "C" fn xiii_fprem_cc(a: f64, b: f64) -> i32 {
    let r = a % b;
    if !r.is_finite() {
        return 0;
    }
    quotient_cc(quotient_low_bits(a, b, r))
}

pub extern "C" fn xiii_fprem1_cc(a: f64, b: f64) -> i32 {
    let r = xiii_fprem1(a, b);
    if !r.is_finite() {
        return 0;
    }
    let q = ((a - r) / b).round().abs();
    let q = if q.is_finite() { (q % 8.0) as u32 } else { 0 };
    quotient_cc(q)
}
