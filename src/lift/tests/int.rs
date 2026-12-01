//! Integer instructions: arithmetic, flags, partial registers, stack.

use iced_x86::code_asm::*;

use super::{DATA, FLAGS_SLOT, Machine, Rng};
use crate::cpu::{EAX, EBP, EBX, ECX, EDI, EDX, ESI, ESP};

const CF: u32 = 1;
const PF: u32 = 1 << 2;
const AF: u32 = 1 << 4;
const ZF: u32 = 1 << 6;
const SF: u32 = 1 << 7;
const OF: u32 = 1 << 11;
const ARITH: u32 = CF | PF | AF | ZF | SF | OF;

fn mask(bits: u32) -> u64 {
    (1u64 << bits) - 1
}

fn msb(v: u64, bits: u32) -> bool {
    v >> (bits - 1) & 1 == 1
}

/// ZF, SF and PF of a result.
fn szp(res: u64, bits: u32) -> u32 {
    let mut f = 0;
    if res & mask(bits) == 0 {
        f |= ZF;
    }
    if msb(res, bits) {
        f |= SF;
    }
    if (res as u8).count_ones() % 2 == 0 {
        f |= PF;
    }
    f
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Alu {
    Add,
    Adc,
    Sub,
    Sbb,
    Cmp,
    And,
    Or,
    Xor,
    Test,
}

/// Reference semantics from the Intel manual: (result, flags, defined flags).
fn ref_alu(op: Alu, bits: u32, a: u64, b: u64, cf: bool) -> (u64, u32, u32) {
    let m = mask(bits);
    let (a, b) = (a & m, b & m);
    let c = u64::from(cf && matches!(op, Alu::Adc | Alu::Sbb));
    match op {
        Alu::Add | Alu::Adc => {
            let full = a + b + c;
            let res = full & m;
            let mut f = szp(res, bits);
            if full > m {
                f |= CF;
            }
            if msb(a, bits) == msb(b, bits) && msb(res, bits) != msb(a, bits) {
                f |= OF;
            }
            if (a ^ b ^ res) & 0x10 != 0 {
                f |= AF;
            }
            (res, f, ARITH)
        }
        Alu::Sub | Alu::Sbb | Alu::Cmp => {
            let res = a.wrapping_sub(b).wrapping_sub(c) & m;
            let mut f = szp(res, bits);
            if a < b + c {
                f |= CF;
            }
            if msb(a, bits) != msb(b, bits) && msb(res, bits) != msb(a, bits) {
                f |= OF;
            }
            if (a ^ b ^ res) & 0x10 != 0 {
                f |= AF;
            }
            (if op == Alu::Cmp { a } else { res }, f, ARITH)
        }
        Alu::And | Alu::Or | Alu::Xor | Alu::Test => {
            let res = match op {
                Alu::And | Alu::Test => a & b,
                Alu::Or => a | b,
                _ => a ^ b,
            };
            (if op == Alu::Test { a } else { res }, szp(res, bits), ARITH & !AF)
        }
    }
}

macro_rules! sized2 {
    ($a:expr, $m:ident, $bits:expr) => {
        match $bits {
            8 => $a.$m(al, bl),
            16 => $a.$m(ax, bx),
            _ => $a.$m(eax, ebx),
        }
    };
}

/// Loads EAX, EBX and EFLAGS from `DATA`, runs `body`, stores EFLAGS to
/// `FLAGS_SLOT` and EAX..EDX to `DATA + 16..`.
fn harness(m: &mut Machine, body: impl FnOnce(&mut CodeAssembler) -> Result<(), IcedError>) {
    m.run(|a| {
        a.mov(eax, dword_ptr(DATA))?;
        a.mov(ebx, dword_ptr(DATA + 4))?;
        a.mov(ecx, dword_ptr(DATA + 12))?;
        a.push(dword_ptr(DATA + 8))?;
        a.popfd()?;
        body(a)?;
        a.pushfd()?;
        a.pop(dword_ptr(FLAGS_SLOT))?;
        a.mov(dword_ptr(DATA + 16), eax)?;
        a.mov(dword_ptr(DATA + 20), ebx)?;
        a.mov(dword_ptr(DATA + 24), ecx)?;
        a.mov(dword_ptr(DATA + 28), edx)?;
        a.ret()
    });
}

/// Re-runs the lifted harness with new inputs.
fn rerun(m: &mut Machine, in_eax: u32, in_ebx: u32, flags: u32, in_ecx: u32) {
    m.w32(DATA, in_eax);
    m.w32(DATA + 4, in_ebx);
    m.w32(DATA + 8, flags);
    m.w32(DATA + 12, in_ecx);
    let f = m.main.unwrap();
    m.call(f, &[]);
}

#[test]
fn alu_flags_match_reference() {
    let mut rng = Rng::new(1);
    for op in [Alu::Add, Alu::Adc, Alu::Sub, Alu::Sbb, Alu::Cmp, Alu::And, Alu::Or, Alu::Xor, Alu::Test] {
        for bits in [8, 16, 32] {
            let mut m = Machine::new();
            harness(&mut m, |a| match op {
                Alu::Add => sized2!(a, add, bits),
                Alu::Adc => sized2!(a, adc, bits),
                Alu::Sub => sized2!(a, sub, bits),
                Alu::Sbb => sized2!(a, sbb, bits),
                Alu::Cmp => sized2!(a, cmp, bits),
                Alu::And => sized2!(a, and, bits),
                Alu::Or => sized2!(a, or, bits),
                Alu::Xor => sized2!(a, xor, bits),
                Alu::Test => sized2!(a, test, bits),
            });
            for _ in 0..200 {
                let (x, y) = (rng.edgy(), rng.edgy());
                let cf = rng.next() & 1 == 1;
                rerun(&mut m, x, y, if cf { 0x202 | CF } else { 0x202 }, 0);
                let (res, flags, defined) = ref_alu(op, bits, x.into(), y.into(), cf);
                let got = m.r32(DATA + 16);
                assert_eq!(
                    u64::from(got) & mask(bits),
                    res,
                    "{op:?}{bits} {x:#x}, {y:#x} cf={cf}: result"
                );
                assert_eq!(got & !(mask(bits) as u32), x & !(mask(bits) as u32), "{op:?}{bits}: upper bits");
                assert_eq!(
                    m.saved_flags() & defined,
                    flags & defined,
                    "{op:?}{bits} {x:#x}, {y:#x} cf={cf}: flags"
                );
            }
        }
    }
}

#[test]
fn alu_flag_edge_cases() {
    // (op, a, b, result, flags) for 32-bit operands.
    let cases: &[(Alu, u32, u32, u32, u32)] = &[
        (Alu::Add, 0x7fff_ffff, 1, 0x8000_0000, OF | SF | AF | PF),
        (Alu::Add, 0xffff_ffff, 1, 0, CF | ZF | AF | PF),
        (Alu::Add, 0x8000_0000, 0x8000_0000, 0, CF | OF | ZF | PF),
        (Alu::Sub, 0, 1, 0xffff_ffff, CF | SF | AF | PF),
        (Alu::Sub, 0x8000_0000, 1, 0x7fff_ffff, OF | AF | PF),
        (Alu::Sub, 5, 5, 0, ZF | PF),
        (Alu::And, 0xf0, 0x0f, 0, ZF | PF),
        (Alu::Xor, 0x8000_0001, 0, 0x8000_0001, SF),
    ];
    for &(op, x, y, res, flags) in cases {
        let mut m = Machine::new();
        harness(&mut m, |a| match op {
            Alu::Add => a.add(eax, ebx),
            Alu::Sub => a.sub(eax, ebx),
            Alu::And => a.and(eax, ebx),
            _ => a.xor(eax, ebx),
        });
        rerun(&mut m, x, y, 0x202, 0);
        assert_eq!(m.r32(DATA + 16), res, "{op:?} {x:#x} {y:#x}");
        let defined = if matches!(op, Alu::And | Alu::Xor) { ARITH & !AF } else { ARITH };
        assert_eq!(m.saved_flags() & defined, flags, "{op:?} {x:#x} {y:#x} flags");
    }
}

#[test]
fn inc_dec_neg_not_keep_or_set_flags() {
    let mut rng = Rng::new(2);
    for (name, bits) in [("inc", 32), ("dec", 32), ("neg", 32), ("not", 32), ("inc", 8), ("dec", 16), ("neg", 8)] {
        let mut m = Machine::new();
        harness(&mut m, |a| match (name, bits) {
            ("inc", 32) => a.inc(eax),
            ("dec", 32) => a.dec(eax),
            ("neg", 32) => a.neg(eax),
            ("not", 32) => a.not(eax),
            ("inc", 8) => a.inc(al),
            ("dec", 16) => a.dec(ax),
            _ => a.neg(al),
        });
        for i in 0..200 {
            let x = rng.edgy();
            let cf_in = i % 2 == 1;
            rerun(&mut m, x, 0, if cf_in { 0x203 } else { 0x202 }, 0);
            let mk = mask(bits);
            let xv = u64::from(x) & mk;
            let (res, mut flags, defined) = match name {
                "inc" => {
                    let (r, f, _) = ref_alu(Alu::Add, bits, xv, 1, false);
                    (r, (f & !CF) | if cf_in { CF } else { 0 }, ARITH)
                }
                "dec" => {
                    let (r, f, _) = ref_alu(Alu::Sub, bits, xv, 1, false);
                    (r, (f & !CF) | if cf_in { CF } else { 0 }, ARITH)
                }
                "neg" => {
                    let (r, f, _) = ref_alu(Alu::Sub, bits, 0, xv, false);
                    (r, f, ARITH)
                }
                _ => (!xv & mk, if cf_in { CF } else { 0 }, ARITH),
            };
            if name == "neg" {
                flags = (flags & !CF) | if xv != 0 { CF } else { 0 };
            }
            let got = m.r32(DATA + 16);
            assert_eq!(u64::from(got) & mk, res, "{name}{bits} {x:#x}");
            assert_eq!(m.saved_flags() & defined, flags & defined, "{name}{bits} {x:#x} flags");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sh {
    Shl,
    Shr,
    Sar,
    Rol,
    Ror,
    Rcl,
    Rcr,
}

/// Reference shift/rotate: (result, flags, flags to compare).
fn ref_shift(op: Sh, bits: u32, a: u64, count: u32, flags_in: u32) -> (u64, u32, u32) {
    let m = mask(bits);
    let a = a & m;
    let c = count & 31;
    if c == 0 {
        return (a, flags_in, ARITH);
    }
    let cf_in = flags_in & CF != 0;
    let mut f = flags_in & ARITH;
    let set = |f: &mut u32, flag: u32, on: bool| {
        if on {
            *f |= flag
        } else {
            *f &= !flag
        }
    };
    match op {
        Sh::Shl | Sh::Shr | Sh::Sar => {
            let res = match op {
                Sh::Shl => (a << c) & m,
                Sh::Shr => a >> c,
                _ => {
                    let s = (a << (64 - bits)) as i64 >> (64 - bits);
                    (s >> c.min(63)) as u64 & m
                }
            };
            let cf = match op {
                Sh::Shl => c <= bits && (a >> (bits - c)) & 1 == 1,
                Sh::Shr => c <= bits && (a >> (c - 1)) & 1 == 1,
                _ => {
                    let s = (a << (64 - bits)) as i64 >> (64 - bits);
                    (s >> (c - 1).min(63)) & 1 == 1
                }
            };
            f = (f & !(ZF | SF | PF)) | szp(res, bits);
            set(&mut f, CF, cf);
            let of = match op {
                Sh::Shl => msb(res, bits) ^ cf,
                Sh::Shr => msb(a, bits),
                _ => false,
            };
            set(&mut f, OF, of);
            // CF is undefined when the count reaches the operand size, OF
            // when it is not 1, AF always.
            let mut defined = ARITH & !AF;
            if c > 1 {
                defined &= !OF;
            }
            if c >= bits && op != Sh::Sar {
                defined &= !CF;
            }
            (res, f, defined)
        }
        Sh::Rol | Sh::Ror => {
            let r = c % bits;
            let res = if op == Sh::Rol {
                ((a << r) | (a >> ((bits - r) % bits))) & m
            } else {
                ((a >> r) | (a << ((bits - r) % bits))) & m
            };
            let res = if r == 0 { a } else { res };
            let cf = if op == Sh::Rol { res & 1 == 1 } else { msb(res, bits) };
            set(&mut f, CF, cf);
            let of = if op == Sh::Rol { msb(res, bits) ^ cf } else { msb(res, bits) ^ ((res >> (bits - 2)) & 1 == 1) };
            set(&mut f, OF, of);
            // Rotates leave SF, ZF, AF and PF alone; OF is defined for 1 only.
            (res, f, if c == 1 { ARITH } else { ARITH & !OF })
        }
        Sh::Rcl | Sh::Rcr => {
            let n = c % (bits + 1);
            let wide = (u64::from(cf_in) << bits) | a;
            let wm = mask(bits + 1);
            let r = if n == 0 {
                wide
            } else if op == Sh::Rcl {
                ((wide << n) | (wide >> (bits + 1 - n))) & wm
            } else {
                ((wide >> n) | (wide << (bits + 1 - n))) & wm
            };
            let res = r & m;
            let cf = (r >> bits) & 1 == 1;
            set(&mut f, CF, cf);
            let of = if op == Sh::Rcl { msb(res, bits) ^ cf } else { msb(res, bits) ^ ((res >> (bits - 2)) & 1 == 1) };
            set(&mut f, OF, of);
            (res, f, if c == 1 { ARITH } else { ARITH & !OF })
        }
    }
}

macro_rules! shift_cl {
    ($a:expr, $m:ident, $bits:expr) => {
        match $bits {
            8 => $a.$m(al, cl),
            16 => $a.$m(ax, cl),
            _ => $a.$m(eax, cl),
        }
    };
}

#[test]
fn shifts_by_cl_match_reference() {
    let mut rng = Rng::new(3);
    for op in [Sh::Shl, Sh::Shr, Sh::Sar, Sh::Rol, Sh::Ror, Sh::Rcl, Sh::Rcr] {
        for bits in [8, 16, 32] {
            let mut m = Machine::new();
            harness(&mut m, |a| match op {
                Sh::Shl => shift_cl!(a, shl, bits),
                Sh::Shr => shift_cl!(a, shr, bits),
                Sh::Sar => shift_cl!(a, sar, bits),
                Sh::Rol => shift_cl!(a, rol, bits),
                Sh::Ror => shift_cl!(a, ror, bits),
                Sh::Rcl => shift_cl!(a, rcl, bits),
                Sh::Rcr => shift_cl!(a, rcr, bits),
            });
            let counts = [0u32, 1, 2, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 255];
            for i in 0..300 {
                let x = rng.edgy();
                let count = if i < counts.len() * 2 { counts[i % counts.len()] } else { (rng.next() % 64) as u32 };
                let flags_in = (rng.next() as u32 & ARITH) | 0x202;
                rerun(&mut m, x, 0, flags_in, count);
                let (res, flags, defined) = ref_shift(op, bits, x.into(), count, flags_in);
                let got = m.r32(DATA + 16);
                assert_eq!(u64::from(got) & mask(bits), res, "{op:?}{bits} {x:#x} by {count}");
                assert_eq!(
                    m.saved_flags() & defined,
                    flags & defined,
                    "{op:?}{bits} {x:#x} by {count} flags_in {flags_in:#x}"
                );
            }
        }
    }
}

#[test]
fn shifts_by_immediate() {
    let mut rng = Rng::new(4);
    for count in [0u32, 1, 4, 31, 32] {
        for op in [Sh::Shl, Sh::Shr, Sh::Sar, Sh::Rol, Sh::Ror, Sh::Rcl, Sh::Rcr] {
            let mut m = Machine::new();
            harness(&mut m, |a| match op {
                Sh::Shl => a.shl(eax, count),
                Sh::Shr => a.shr(eax, count),
                Sh::Sar => a.sar(eax, count),
                Sh::Rol => a.rol(eax, count),
                Sh::Ror => a.ror(eax, count),
                Sh::Rcl => a.rcl(eax, count),
                Sh::Rcr => a.rcr(eax, count),
            });
            for _ in 0..20 {
                let x = rng.edgy();
                let flags_in = (rng.next() as u32 & ARITH) | 0x202;
                rerun(&mut m, x, 0, flags_in, 0);
                let (res, flags, defined) = ref_shift(op, 32, x.into(), count, flags_in);
                assert_eq!(u64::from(m.r32(DATA + 16)), res, "{op:?} {x:#x} by {count}");
                assert_eq!(m.saved_flags() & defined, flags & defined, "{op:?} {x:#x} by {count} flags");
            }
        }
    }
}

#[test]
fn shld_shrd() {
    // (shld?, dst, src, count, result, CF)
    let cases: &[(bool, u32, u32, u32, u32, bool)] = &[
        (true, 0x1234_5678, 0x9abc_def0, 4, 0x2345_6789, true),
        (true, 0x8000_0000, 0xffff_ffff, 1, 0x0000_0001, true),
        (false, 0x1234_5678, 0x9abc_def0, 4, 0x0123_4567, true),
        (false, 0x0000_0001, 0x0000_0000, 1, 0x0000_0000, true),
        (false, 0x1234_5678, 0xffff_ffff, 8, 0xff12_3456, false),
    ];
    for &(left, dst, src, count, res, cf) in cases {
        for by_cl in [false, true] {
            let mut m = Machine::new();
            harness(&mut m, |a| match (left, by_cl) {
                (true, false) => a.shld(eax, ebx, count),
                (true, true) => a.shld(eax, ebx, cl),
                (false, false) => a.shrd(eax, ebx, count),
                (false, true) => a.shrd(eax, ebx, cl),
            });
            rerun(&mut m, dst, src, 0x202, count);
            assert_eq!(m.r32(DATA + 16), res, "shld={left} {dst:#x} {src:#x} {count}");
            assert_eq!(m.saved_flags() & CF != 0, cf, "shld={left} {dst:#x} {src:#x} {count} CF");
        }
    }
    // A zero count by CL leaves the destination and the flags alone.
    let mut m = Machine::new();
    harness(&mut m, |a| a.shld(eax, ebx, cl));
    rerun(&mut m, 0x1234_5678, 0xffff_ffff, 0x202 | CF | ZF | OF, 32);
    assert_eq!(m.r32(DATA + 16), 0x1234_5678);
    assert_eq!(m.saved_flags() & ARITH, CF | ZF | OF);
}

#[test]
fn multiply() {
    let mut rng = Rng::new(5);
    let mut mul = Machine::new();
    harness(&mut mul, |a| a.mul(ebx));
    let mut imul1 = Machine::new();
    harness(&mut imul1, |a| a.imul(ebx));
    let mut imul2 = Machine::new();
    harness(&mut imul2, |a| a.imul_2(eax, ebx));
    let mut imul3 = Machine::new();
    harness(&mut imul3, |a| a.imul_3(ecx, ebx, -3));
    let mut mul8 = Machine::new();
    harness(&mut mul8, |a| a.mul(bl));
    let mut imul16 = Machine::new();
    harness(&mut imul16, |a| a.imul(bx));
    for _ in 0..300 {
        let (x, y) = (rng.edgy(), rng.edgy());
        rerun(&mut mul, x, y, 0x202, 0);
        let p = u64::from(x) * u64::from(y);
        assert_eq!(mul.r32(DATA + 16), p as u32);
        assert_eq!(mul.r32(DATA + 28), (p >> 32) as u32);
        assert_eq!(mul.saved_flags() & (CF | OF) != 0, p >> 32 != 0, "mul {x:#x} {y:#x}");

        rerun(&mut imul1, x, y, 0x202, 0);
        let p = i64::from(x as i32) * i64::from(y as i32);
        assert_eq!(imul1.r32(DATA + 16), p as u32);
        assert_eq!(imul1.r32(DATA + 28), (p >> 32) as u32);
        assert_eq!(imul1.saved_flags() & (CF | OF) != 0, p != i64::from(p as i32));

        rerun(&mut imul2, x, y, 0x202, 0);
        assert_eq!(imul2.r32(DATA + 16), p as u32);
        assert_eq!(imul2.saved_flags() & CF != 0, p != i64::from(p as i32));
        assert_eq!(imul2.saved_flags() & OF != 0, p != i64::from(p as i32));

        rerun(&mut imul3, x, y, 0x202, 0);
        let p3 = i64::from(y as i32) * -3;
        assert_eq!(imul3.r32(DATA + 24), p3 as u32);
        assert_eq!(imul3.saved_flags() & CF != 0, p3 != i64::from(p3 as i32));

        rerun(&mut mul8, x, y, 0x202, 0);
        let p8 = u32::from(x as u8) * u32::from(y as u8);
        assert_eq!(mul8.r32(DATA + 16), (x & 0xffff_0000) | p8, "mul bl");
        assert_eq!(mul8.saved_flags() & CF != 0, p8 > 0xff);

        rerun(&mut imul16, x, y, 0x202, 0);
        let p16 = i32::from(x as i16) * i32::from(y as i16);
        assert_eq!(imul16.r32(DATA + 16) & 0xffff, p16 as u32 & 0xffff);
        assert_eq!(imul16.r32(DATA + 28) & 0xffff, (p16 >> 16) as u32 & 0xffff);
        assert_eq!(imul16.saved_flags() & OF != 0, p16 != i32::from(p16 as i16));
    }
}

#[test]
fn divide() {
    let mut rng = Rng::new(6);
    // The first run inside `harness` divides 0 by 1.
    let divisor_one = || {
        let mut m = Machine::new();
        m.w32(DATA + 4, 1);
        m
    };
    let mut div = divisor_one();
    harness(&mut div, |a| {
        a.mov(edx, ecx)?;
        a.div(ebx)
    });
    let mut idiv = divisor_one();
    harness(&mut idiv, |a| {
        a.mov(edx, ecx)?;
        a.idiv(ebx)
    });
    let mut div8 = divisor_one();
    harness(&mut div8, |a| a.div(bl));
    let mut idiv16 = divisor_one();
    harness(&mut idiv16, |a| {
        a.mov(edx, ecx)?;
        a.idiv(bx)
    });
    for _ in 0..400 {
        let (lo, hi, d) = (rng.edgy(), rng.edgy() % 7, rng.edgy() | 1);
        let n = u64::from(hi) << 32 | u64::from(lo);
        let q = n / u64::from(d);
        if q <= u64::from(u32::MAX) {
            rerun(&mut div, lo, d, 0x202, hi);
            assert_eq!(div.r32(DATA + 16), q as u32, "div {n:#x} / {d:#x}");
            assert_eq!(div.r32(DATA + 28), (n % u64::from(d)) as u32);
        }
        let sn = i64::from(lo as i32);
        let sd = i64::from(d as i32);
        if sn / sd == i64::from((sn / sd) as i32) {
            rerun(&mut idiv, lo, d, 0x202, if (lo as i32) < 0 { u32::MAX } else { 0 });
            assert_eq!(idiv.r32(DATA + 16), (sn / sd) as u32, "idiv {sn} / {sd}");
            assert_eq!(idiv.r32(DATA + 28), (sn % sd) as u32);
        }

        let n8 = lo & 0xffff;
        let d8 = (d as u8).max(1);
        if n8 / u32::from(d8) <= 0xff {
            rerun(&mut div8, lo, u32::from(d8), 0x202, 0);
            let got = div8.r32(DATA + 16);
            assert_eq!(got & 0xff, n8 / u32::from(d8), "div8 {n8} / {d8}");
            assert_eq!((got >> 8) & 0xff, n8 % u32::from(d8));
            assert_eq!(got >> 16, lo >> 16);
        }
        let n16 = i32::from(lo as i16);
        let d16 = i32::from(d as i16);
        if d16 != 0 && (n16 / d16) as i16 as i32 == n16 / d16 {
            let hi16 = if n16 < 0 { 0xffff } else { 0 };
            rerun(&mut idiv16, lo, d, 0x202, hi16);
            assert_eq!(idiv16.r32(DATA + 16) & 0xffff, (n16 / d16) as u32 & 0xffff, "idiv16 {n16} / {d16}");
            assert_eq!(idiv16.r32(DATA + 28) & 0xffff, (n16 % d16) as u32 & 0xffff);
        }
    }
    assert!(super::events().is_empty());

    // Division by zero and quotient overflow call the divide-error helper.
    for (signed, lo, divisor, hi) in
        [(false, 1, 0, 0), (false, 0, 2, 2), (true, 0x8000_0000, 0xffff_ffff, 0xffff_ffff), (true, 5, 0, 0)]
    {
        let machine = if signed { &mut idiv } else { &mut div };
        super::EVENTS.with(|e| e.borrow_mut().clear());
        let saved_sp = machine.cpu.regs[ESP];
        rerun(machine, lo, divisor, 0x202, hi);
        let events = super::events();
        assert!(
            matches!(events.as_slice(), [super::Event::DivideError(_)]),
            "{hi:#x}:{lo:#x}/{divisor:#x}: {events:?}"
        );
        // The trap returned to the caller without the `ret`: drop the
        // return address the test pushed.
        machine.cpu.regs[ESP] = saved_sp;
    }
}

#[test]
fn partial_registers() {
    let mut m = Machine::new();
    m.cpu.regs[EAX] = 0x1122_3344;
    m.cpu.regs[EBX] = 0xaabb_ccdd;
    m.cpu.regs[ECX] = 0x0102_0304;
    m.cpu.regs[EDX] = 0xffff_ffff;
    m.run(|a| {
        a.mov(al, 0x99)?; // 0x11223399
        a.mov(ah, bl)?; // 0x1122dd99
        a.add(bh, ch)?; // ebx 0xaabb_cfdd
        a.mov(cx, 0x5555)?; // ecx 0x0102_5555
        a.xchg(dl, dh)?;
        a.mov(dh, 0)?; // edx 0xffff00ff
        a.inc(si)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX], 0x1122_dd99);
    assert_eq!(m.cpu.regs[EBX], 0xaabb_cfdd);
    assert_eq!(m.cpu.regs[ECX], 0x0102_5555);
    assert_eq!(m.cpu.regs[EDX], 0xffff_00ff);
    assert_eq!(m.cpu.regs[ESI], 1);
}

#[test]
fn moves_extensions_and_lea() {
    let mut m = Machine::new();
    m.w32(DATA, 0x8081_82f3);
    m.cpu.regs[EBX] = DATA;
    m.cpu.regs[ESI] = 2;
    m.run(|a| {
        a.movzx(eax, byte_ptr(ebx))?;
        a.movsx(ecx, byte_ptr(ebx))?;
        a.movzx(edx, word_ptr(ebx + 2))?;
        a.movsx(edi, word_ptr(ebx + esi))?;
        a.lea(ebp, ptr(ebx + esi * 8 - 3))?;
        a.movsx(si, bl)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX], 0xf3);
    assert_eq!(m.cpu.regs[ECX], 0xffff_fff3);
    assert_eq!(m.cpu.regs[EDX], 0x8081);
    assert_eq!(m.cpu.regs[EDI], 0xffff_8081);
    assert_eq!(m.cpu.regs[EBP], DATA + 16 - 3);
    assert_eq!(m.cpu.regs[ESI], 0);
}

#[test]
fn sign_extension_and_byte_swap() {
    let mut m = Machine::new();
    m.cpu.regs[EAX] = 0x1234_8081;
    m.cpu.regs[ECX] = 0x1122_3344;
    m.run(|a| {
        a.mov(ebx, eax)?;
        a.cbw()?; // ax = 0xff81
        a.mov(edi, eax)?;
        a.cwde()?; // eax = 0xffffff81
        a.mov(esi, eax)?;
        a.cdq()?; // edx = 0xffffffff
        a.mov(ebp, edx)?;
        a.mov(eax, 0x0000_7000)?;
        a.cwd()?; // dx = 0
        a.bswap(ecx)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EDI], 0x1234_ff81);
    assert_eq!(m.cpu.regs[ESI], 0xffff_ff81);
    assert_eq!(m.cpu.regs[EBP], 0xffff_ffff);
    assert_eq!(m.cpu.regs[EDX], 0xffff_0000);
    assert_eq!(m.cpu.regs[ECX], 0x4433_2211);
}

/// Reference condition evaluation from EFLAGS.
fn ref_cond(cc: usize, f: u32) -> bool {
    let (c, z, s, o, p) = (f & CF != 0, f & ZF != 0, f & SF != 0, f & OF != 0, f & PF != 0);
    let v = match cc / 2 {
        0 => o,
        1 => c,
        2 => z,
        3 => c || z,
        4 => s,
        5 => p,
        6 => s != o,
        _ => z || (s != o),
    };
    v ^ (cc % 2 == 1)
}

macro_rules! all_setcc {
    ($a:expr, $cc:expr, $dst:expr) => {
        match $cc {
            0 => $a.seto($dst),
            1 => $a.setno($dst),
            2 => $a.setb($dst),
            3 => $a.setae($dst),
            4 => $a.sete($dst),
            5 => $a.setne($dst),
            6 => $a.setbe($dst),
            7 => $a.seta($dst),
            8 => $a.sets($dst),
            9 => $a.setns($dst),
            10 => $a.setp($dst),
            11 => $a.setnp($dst),
            12 => $a.setl($dst),
            13 => $a.setge($dst),
            14 => $a.setle($dst),
            _ => $a.setg($dst),
        }
    };
}

macro_rules! all_cmov {
    ($a:expr, $cc:expr) => {
        match $cc {
            0 => $a.cmovo(eax, ebx),
            1 => $a.cmovno(eax, ebx),
            2 => $a.cmovb(eax, ebx),
            3 => $a.cmovae(eax, ebx),
            4 => $a.cmove(eax, ebx),
            5 => $a.cmovne(eax, ebx),
            6 => $a.cmovbe(eax, ebx),
            7 => $a.cmova(eax, ebx),
            8 => $a.cmovs(eax, ebx),
            9 => $a.cmovns(eax, ebx),
            10 => $a.cmovp(eax, ebx),
            11 => $a.cmovnp(eax, ebx),
            12 => $a.cmovl(eax, ebx),
            13 => $a.cmovge(eax, ebx),
            14 => $a.cmovle(eax, ebx),
            _ => $a.cmovg(eax, ebx),
        }
    };
}

macro_rules! all_jcc {
    ($a:expr, $cc:expr, $l:expr) => {
        match $cc {
            0 => $a.jo($l),
            1 => $a.jno($l),
            2 => $a.jb($l),
            3 => $a.jae($l),
            4 => $a.je($l),
            5 => $a.jne($l),
            6 => $a.jbe($l),
            7 => $a.ja($l),
            8 => $a.js($l),
            9 => $a.jns($l),
            10 => $a.jp($l),
            11 => $a.jnp($l),
            12 => $a.jl($l),
            13 => $a.jge($l),
            14 => $a.jle($l),
            _ => $a.jg($l),
        }
    };
}

#[test]
fn conditions_from_flag_variables() {
    // Flags come from popfd, so every condition reads the flag variables.
    for cc in 0..16 {
        let mut set = Machine::new();
        harness(&mut set, |a| {
            a.mov(ecx, 0x5555_5555)?;
            all_setcc!(a, cc, cl)
        });
        let mut cmov = Machine::new();
        harness(&mut cmov, |a| all_cmov!(a, cc));
        let mut jcc = Machine::new();
        harness(&mut jcc, |a| {
            let mut taken = a.create_label();
            let mut end = a.create_label();
            all_jcc!(a, cc, taken)?;
            a.mov(ecx, 0)?;
            a.jmp(end)?;
            a.set_label(&mut taken)?;
            a.mov(ecx, 1)?;
            a.set_label(&mut end)?;
            a.nop()
        });
        for flags in 0..64u32 {
            let f = (flags & 1) * CF
                | (flags >> 1 & 1) * ZF
                | (flags >> 2 & 1) * SF
                | (flags >> 3 & 1) * OF
                | (flags >> 4 & 1) * PF
                | (flags >> 5 & 1) * AF;
            let want = ref_cond(cc, f);
            rerun(&mut set, 0, 0, f | 0x202, 0);
            assert_eq!(set.r32(DATA + 24), 0x5555_5500 | u32::from(want), "setcc {cc} flags {f:#x}");
            rerun(&mut cmov, 1, 2, f | 0x202, 0);
            assert_eq!(set.saved_flags() & ARITH, f, "flags preserved");
            assert_eq!(cmov.r32(DATA + 16), if want { 2 } else { 1 }, "cmov {cc} flags {f:#x}");
            rerun(&mut jcc, 0, 0, f | 0x202, 0);
            assert_eq!(jcc.r32(DATA + 24), u32::from(want), "jcc {cc} flags {f:#x}");
        }
    }
}

#[test]
fn conditions_fused_with_compare_and_test() {
    let mut rng = Rng::new(7);
    for cc in 0..16 {
        for kind in 0..3 {
            let mut m = Machine::new();
            harness(&mut m, |a| {
                match kind {
                    0 => a.cmp(eax, ebx)?,
                    1 => a.test(eax, ebx)?,
                    _ => a.sub(eax, ebx)?,
                }
                a.mov(ecx, 0)?;
                all_setcc!(a, cc, cl)?;
                let mut skip = a.create_label();
                all_jcc!(a, cc, skip)?;
                a.or(ecx, 0x100)?;
                a.set_label(&mut skip)?;
                a.nop()
            });
            for _ in 0..60 {
                let (x, y) = (rng.edgy(), if rng.next() % 4 == 0 { 0 } else { rng.edgy() });
                rerun(&mut m, x, y, 0x202, 0);
                let op = [Alu::Cmp, Alu::Test, Alu::Sub][kind];
                let (_, f, _) = ref_alu(op, 32, x.into(), y.into(), false);
                let want = ref_cond(cc, f);
                let got = m.r32(DATA + 24);
                assert_eq!(got & 0xff, u32::from(want), "{op:?} {x:#x},{y:#x} setcc {cc}");
                assert_eq!(got & 0x100 == 0, want, "{op:?} {x:#x},{y:#x} jcc {cc}");
            }
        }
    }
}

#[test]
fn lahf_sahf_pushfd_popfd() {
    let mut m = Machine::new();
    harness(&mut m, |a| {
        a.lahf()?;
        a.mov(ecx, eax)?;
        a.mov(ah, 0xd5)?;
        a.sahf()?;
        a.pushfd()?;
        a.pop(edx)?;
        // Toggle the ID bit the way CPUID detection does.
        a.pushfd()?;
        a.pop(eax)?;
        a.xor(eax, 0x20_0000)?;
        a.push(eax)?;
        a.popfd()?;
        a.pushfd()?;
        a.pop(ebx)?;
        a.cmc()
    });
    rerun(&mut m, 0, 0, 0x202 | CF | ZF, 0);
    assert_eq!((m.r32(DATA + 24) >> 8) & 0xff, 0x43, "lahf");
    assert_eq!(m.r32(DATA + 28) & ARITH, CF | PF | AF | ZF | SF, "sahf");
    assert_eq!(m.r32(DATA + 20) & 0x20_0000, 0x20_0000, "ID bit set by popfd");
    assert_eq!(m.saved_flags() & CF, 0, "cmc");
}

#[test]
fn bit_scan_and_bit_test() {
    let mut m = Machine::new();
    m.w32(DATA, 0x0000_0000);
    m.w32(DATA + 4, 0x8000_0010);
    m.cpu.regs[ESI] = 0x1234;
    m.run(|a| {
        a.mov(eax, 0x0000_0a00)?;
        a.bsf(ecx, eax)?; // 9
        a.bsr(edx, eax)?; // 11
        a.mov(edi, 77)?;
        a.bsf(edi, dword_ptr(DATA))?; // zero source: unchanged, ZF = 1
        a.sete(bl)?;
        a.mov(ebp, 35)?;
        a.bts(dword_ptr(DATA), ebp)?; // sets bit 3 of DATA + 4
        a.setb(bh)?; // 0
        a.btr(dword_ptr(DATA + 4), 31)?; // clears bit 31
        a.setb(al)?; // 1
        a.btc(esi, 2)?; // 0x1230
        a.bt(esi, 4)?;
        a.setb(ah)?; // 1
        a.ret()
    });
    assert_eq!(m.cpu.regs[ECX], 9);
    assert_eq!(m.cpu.regs[EDX], 11);
    assert_eq!(m.cpu.regs[EDI], 77);
    assert_eq!(m.cpu.regs[EBX] & 0xffff, 0x0001);
    assert_eq!(m.r32(DATA + 4), 0x0000_0018);
    assert_eq!(m.cpu.regs[EAX] & 0xffff, 0x0101);
    assert_eq!(m.cpu.regs[ESI], 0x1230);
}

#[test]
fn exchange_and_atomics() {
    let mut m = Machine::new();
    m.w32(DATA, 10);
    m.w32(DATA + 4, 5);
    m.w64(DATA + 8, 0x1111_1111_2222_2222);
    m.run(|a| {
        a.mov(eax, 3)?;
        a.lock().xadd(dword_ptr(DATA), eax)?; // [DATA] = 13, eax = 10
        a.mov(ecx, eax)?;
        a.mov(eax, 5)?;
        a.mov(edx, 99)?;
        a.lock().cmpxchg(dword_ptr(DATA + 4), edx)?; // equal: [DATA+4] = 99
        a.sete(bl)?;
        a.mov(eax, 1)?;
        a.cmpxchg(dword_ptr(DATA + 4), edx)?; // differs: eax = 99
        a.sete(bh)?;
        a.mov(esi, 7)?;
        a.xchg(dword_ptr(DATA), esi)?; // esi = 13, [DATA] = 7
        a.lock().inc(dword_ptr(DATA))?; // 8
        a.lock().add(dword_ptr(DATA), 0x7fff_fff8)?; // 0x80000000, OF
        a.seto(dl)?;
        a.mov(edi, edx)?;
        a.mov(eax, 0x2222_2222)?;
        a.mov(edx, 0x1111_1111)?;
        a.mov(ebx, 0x4444_4444)?;
        a.mov(ecx, 0x3333_3333)?;
        a.lock().cmpxchg8b(qword_ptr(DATA + 8))?;
        a.sete(cl)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[ESI], 13);
    assert_eq!(m.r32(DATA), 0x8000_0000);
    assert_eq!(m.r32(DATA + 4), 99);
    assert_eq!(m.cpu.regs[EDI] & 0xff, 1);
    assert_eq!(m.r64(DATA + 8), 0x3333_3333_4444_4444);
    assert_eq!(m.cpu.regs[ECX] & 0xff, 1);
}

#[test]
fn xadd_and_cmpxchg_on_registers() {
    let mut m = Machine::new();
    m.run(|a| {
        a.mov(eax, 5)?;
        a.mov(ebx, 7)?;
        a.xadd(ebx, eax)?; // ebx = 12, eax = 7
        a.mov(ecx, 12)?;
        a.mov(edx, 40)?;
        a.mov(esi, eax)?;
        a.mov(eax, 12)?;
        a.cmpxchg(ecx, edx)?; // equal: ecx = 40
        a.mov(edi, ecx)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EBX], 12);
    assert_eq!(m.cpu.regs[ESI], 7);
    assert_eq!(m.cpu.regs[EDI], 40);
    assert_eq!(m.cpu.regs[EAX], 12);
}

#[test]
fn stack_instructions() {
    let mut m = Machine::new();
    m.cpu.regs[EAX] = 1;
    m.cpu.regs[ECX] = 2;
    m.cpu.regs[EDX] = 3;
    m.cpu.regs[EBX] = 4;
    m.cpu.regs[EBP] = 6;
    m.cpu.regs[ESI] = 7;
    m.cpu.regs[EDI] = 8;
    m.w32(DATA, 0x1234);
    m.run(|a| {
        a.pushad()?;
        a.mov(eax, dword_ptr(esp + 12))?; // the pushed ESP
        a.mov(dword_ptr(DATA + 4), eax)?;
        a.xor(eax, eax)?;
        a.mov(ecx, eax)?;
        a.mov(edx, eax)?;
        a.mov(ebx, eax)?;
        a.mov(ebp, eax)?;
        a.mov(esi, eax)?;
        a.mov(edi, eax)?;
        a.popad()?;
        a.push(dword_ptr(DATA))?;
        a.pop(dword_ptr(DATA + 8))?;
        a.push(-5)?;
        a.pop(dword_ptr(DATA + 12))?;
        a.push(esp)?;
        a.pop(dword_ptr(DATA + 16))?;
        a.ret()
    });
    let entry_sp = super::STACK_TOP - 4;
    assert_eq!(m.r32(DATA + 4), entry_sp);
    assert_eq!(
        [m.cpu.regs[EAX], m.cpu.regs[ECX], m.cpu.regs[EDX], m.cpu.regs[EBX]],
        [1, 2, 3, 4]
    );
    assert_eq!([m.cpu.regs[EBP], m.cpu.regs[ESI], m.cpu.regs[EDI]], [6, 7, 8]);
    assert_eq!(m.r32(DATA + 8), 0x1234);
    assert_eq!(m.r32(DATA + 12), (-5i32) as u32);
    assert_eq!(m.r32(DATA + 16), entry_sp);
}

#[test]
fn enter_and_leave() {
    let mut m = Machine::new();
    m.cpu.regs[EBP] = 0x5555;
    m.run(|a| {
        a.enter(16u32, 0u32)?;
        a.mov(dword_ptr(ebp - 4), 0x77)?;
        a.mov(eax, ebp)?;
        a.mov(ecx, esp)?;
        a.mov(edx, dword_ptr(ebp - 4))?;
        a.leave()?;
        a.ret()
    });
    let frame = super::STACK_TOP - 8;
    assert_eq!(m.cpu.regs[EAX], frame);
    assert_eq!(m.cpu.regs[ECX], frame - 16);
    assert_eq!(m.cpu.regs[EDX], 0x77);
    assert_eq!(m.cpu.regs[EBP], 0x5555);
}

#[test]
fn xlatb_translates_through_a_table() {
    let mut m = Machine::new();
    for i in 0..=255u32 {
        m.w8(DATA + i, (255 - i) as u8);
    }
    m.cpu.regs[EBX] = DATA;
    m.cpu.regs[EAX] = 0x1234_5603;
    m.run(|a| {
        a.xlatb()?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX], 0x1234_56fc);
}

#[test]
fn fs_segment_override() {
    let mut m = Machine::new();
    m.cpu.fs_base = DATA + 0x100;
    m.w32(DATA + 0x118, DATA + 0x100);
    m.w32(DATA + 0x100, 0xcafe);
    m.run(|a| {
        a.mov(eax, dword_ptr(0x18).fs())?;
        a.mov(ecx, dword_ptr(0).fs())?;
        a.mov(dword_ptr(4).fs(), ecx)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX], DATA + 0x100);
    assert_eq!(m.cpu.regs[ECX], 0xcafe);
    assert_eq!(m.r32(DATA + 0x104), 0xcafe);
}

#[test]
fn memory_operand_forms() {
    let mut m = Machine::new();
    for i in 0..16 {
        m.w32(DATA + 4 * i, i * 100);
    }
    m.cpu.regs[EBX] = DATA;
    m.cpu.regs[ESI] = 3;
    m.run(|a| {
        a.mov(eax, dword_ptr(DATA + 8))?; // absolute
        a.mov(ecx, dword_ptr(ebx + 4))?; // base + disp8
        a.mov(edx, dword_ptr(ebx + esi * 4))?; // base + index * 4
        a.mov(edi, dword_ptr(esi * 8 + DATA))?; // index * 8 + disp32
        a.mov(ebp, dword_ptr(ebx + esi * 2 + 0x20))?; // base + index * 2 + disp
        a.add(dword_ptr(ebx + 60), 1)?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX], 200);
    assert_eq!(m.cpu.regs[ECX], 100);
    assert_eq!(m.cpu.regs[EDX], 300);
    assert_eq!(m.cpu.regs[EDI], 600);
    assert_eq!(m.cpu.regs[EBP], m.r32(DATA + 0x26));
    assert_eq!(m.r32(DATA + 60), 1501);
}

#[test]
fn rdtsc_and_cpuid_use_helpers() {
    let mut m = Machine::new();
    m.run(|a| {
        a.xor(eax, eax)?;
        a.cpuid()?;
        a.mov(esi, ebx)?;
        a.mov(edi, edx)?;
        a.mov(ebp, ecx)?;
        a.mov(eax, 1)?;
        a.cpuid()?;
        a.mov(dword_ptr(DATA), edx)?;
        a.rdtsc()?;
        a.ret()
    });
    let vendor: Vec<u8> = [m.cpu.regs[ESI], m.cpu.regs[EDI], m.cpu.regs[EBP]]
        .iter()
        .flat_map(|r| r.to_le_bytes())
        .collect();
    assert_eq!(vendor, b"GenuineIntel");
    assert_eq!(m.r32(DATA), super::super::helpers::CPUID_FEATURES_EDX);
}
