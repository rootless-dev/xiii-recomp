//! MMX, SSE and SSE2.

use iced_x86::code_asm::*;

use super::{DATA, FLAGS_SLOT, Machine};
use crate::cpu::{EAX, EBX, ECX, EDX, ESI};

fn set_f32(m: &mut Machine, reg: usize, v: [f32; 4]) {
    for (i, x) in v.iter().enumerate() {
        m.cpu.xmm[reg][4 * i..4 * i + 4].copy_from_slice(&x.to_le_bytes());
    }
}

fn f32s(m: &Machine, reg: usize) -> [f32; 4] {
    std::array::from_fn(|i| f32::from_le_bytes(m.cpu.xmm[reg][4 * i..4 * i + 4].try_into().unwrap()))
}

fn u32s(m: &Machine, reg: usize) -> [u32; 4] {
    std::array::from_fn(|i| u32::from_le_bytes(m.cpu.xmm[reg][4 * i..4 * i + 4].try_into().unwrap()))
}

fn f64s(m: &Machine, reg: usize) -> [f64; 2] {
    std::array::from_fn(|i| f64::from_le_bytes(m.cpu.xmm[reg][8 * i..8 * i + 8].try_into().unwrap()))
}

fn set_u16x4(m: &mut Machine, reg: usize, v: [u16; 4]) {
    m.cpu.mm[reg] = v.iter().enumerate().map(|(i, &x)| u64::from(x) << (16 * i)).sum();
}

fn u16x4(m: &Machine, reg: usize) -> [u16; 4] {
    std::array::from_fn(|i| (m.cpu.mm[reg] >> (16 * i)) as u16)
}

#[test]
fn packed_single_arithmetic() {
    let mut m = Machine::new();
    set_f32(&mut m, 0, [1.0, 2.0, 3.0, 4.0]);
    set_f32(&mut m, 1, [0.5, -2.0, 8.0, 0.0]);
    for (i, v) in [9.0f32, 16.0, 0.25, 4.0].iter().enumerate() {
        m.wf32(DATA + 4 * i as u32, *v);
    }
    m.run(|a| {
        a.movaps(xmm2, xmm0)?;
        a.addps(xmm2, xmm1)?;
        a.movaps(xmm3, xmm0)?;
        a.mulps(xmm3, xmm1)?;
        a.movaps(xmm4, xmm0)?;
        a.subps(xmm4, xmm1)?;
        a.movups(xmm5, xmmword_ptr(DATA))?;
        a.sqrtps(xmm5, xmm5)?;
        a.movaps(xmm6, xmm0)?;
        a.divps(xmm6, xmmword_ptr(DATA))?;
        a.movaps(xmm7, xmm0)?;
        a.minps(xmm7, xmm1)?;
        a.maxps(xmm1, xmm0)?;
        a.movups(xmmword_ptr(DATA + 0x20), xmm2)?;
        a.ret()
    });
    assert_eq!(f32s(&m, 2), [1.5, 0.0, 11.0, 4.0]);
    assert_eq!(f32s(&m, 3), [0.5, -4.0, 24.0, 0.0]);
    assert_eq!(f32s(&m, 4), [0.5, 4.0, -5.0, 4.0]);
    assert_eq!(f32s(&m, 5), [3.0, 4.0, 0.5, 2.0]);
    assert_eq!(f32s(&m, 6), [1.0 / 9.0, 2.0 / 16.0, 3.0 / 0.25, 1.0]);
    assert_eq!(f32s(&m, 7), [0.5, -2.0, 3.0, 0.0]);
    assert_eq!(f32s(&m, 1), [1.0, 2.0, 8.0, 4.0]);
    assert_eq!(m.rf32(DATA + 0x28), 11.0);
}

#[test]
fn min_max_return_the_second_operand_on_nan_and_zeros() {
    let mut m = Machine::new();
    set_f32(&mut m, 0, [f32::NAN, 1.0, 0.0, -0.0]);
    set_f32(&mut m, 1, [1.0, f32::NAN, -0.0, 0.0]);
    m.run(|a| {
        a.movaps(xmm2, xmm0)?;
        a.minps(xmm2, xmm1)?;
        a.movaps(xmm3, xmm0)?;
        a.maxss(xmm3, xmm1)?;
        a.ret()
    });
    let mins = u32s(&m, 2);
    let second = u32s(&m, 1);
    assert_eq!(mins, second);
    assert_eq!(f32s(&m, 3)[0], 1.0);
    assert_eq!(f32s(&m, 3)[1], 1.0, "upper lanes of maxss come from the destination");
}

#[test]
fn scalar_single_and_double() {
    let mut m = Machine::new();
    set_f32(&mut m, 0, [1.0, 7.0, 7.0, 7.0]);
    set_f32(&mut m, 1, [4.0, 9.0, 9.0, 9.0]);
    m.wf32(DATA, 2.0);
    m.wf64(DATA + 8, 1.25);
    m.wf64(DATA + 16, 3.0);
    m.run(|a| {
        a.addss(xmm0, xmm1)?; // 5
        a.mulss(xmm0, dword_ptr(DATA))?; // 10
        a.sqrtss(xmm2, xmm1)?;
        a.movss(xmm3, dword_ptr(DATA))?; // [2, 0, 0, 0]
        a.movss(dword_ptr(DATA + 0x40), xmm0)?;
        a.movsd_2(xmm4, qword_ptr(DATA + 8))?;
        a.addsd(xmm4, qword_ptr(DATA + 16))?;
        a.divsd(xmm4, qword_ptr(DATA + 8))?; // 4.25 / 1.25
        a.cvtsd2ss(xmm5, xmm4)?;
        a.cvtss2sd(xmm6, xmm0)?;
        a.ret()
    });
    assert_eq!(f32s(&m, 0), [10.0, 7.0, 7.0, 7.0]);
    assert_eq!(f32s(&m, 2)[0], 2.0);
    assert_eq!(f32s(&m, 3), [2.0, 0.0, 0.0, 0.0]);
    assert_eq!(m.rf32(DATA + 0x40), 10.0);
    assert_eq!(f64s(&m, 4), [4.25 / 1.25, 0.0]);
    assert_eq!(f32s(&m, 5)[0], (4.25f64 / 1.25) as f32);
    assert_eq!(f64s(&m, 6)[0], 10.0);
}

#[test]
fn moves_shuffles_and_unpacks() {
    let mut m = Machine::new();
    set_f32(&mut m, 0, [1.0, 2.0, 3.0, 4.0]);
    set_f32(&mut m, 1, [5.0, 6.0, 7.0, 8.0]);
    m.wf32(DATA, 10.0);
    m.wf32(DATA + 4, 11.0);
    m.run(|a| {
        a.movaps(xmm2, xmm0)?;
        a.shufps(xmm2, xmm1, 0b00_01_10_11)?; // [4, 3, 6, 5]
        a.movaps(xmm3, xmm0)?;
        a.unpcklps(xmm3, xmm1)?; // [1, 5, 2, 6]
        a.movaps(xmm4, xmm0)?;
        a.unpckhps(xmm4, xmm1)?; // [3, 7, 4, 8]
        a.movaps(xmm5, xmm0)?;
        a.movhlps(xmm5, xmm1)?; // [7, 8, 3, 4]
        a.movlhps(xmm5, xmm0)?; // [7, 8, 1, 2]
        a.movaps(xmm6, xmm0)?;
        a.movhps(xmm6, qword_ptr(DATA))?; // [1, 2, 10, 11]
        a.movlps(qword_ptr(DATA + 0x10), xmm1)?;
        a.pshufd(xmm7, xmm1, 0x1b)?; // reversed
        a.ret()
    });
    assert_eq!(f32s(&m, 2), [4.0, 3.0, 6.0, 5.0]);
    assert_eq!(f32s(&m, 3), [1.0, 5.0, 2.0, 6.0]);
    assert_eq!(f32s(&m, 4), [3.0, 7.0, 4.0, 8.0]);
    assert_eq!(f32s(&m, 5), [7.0, 8.0, 1.0, 2.0]);
    assert_eq!(f32s(&m, 6), [1.0, 2.0, 10.0, 11.0]);
    assert_eq!([m.rf32(DATA + 0x10), m.rf32(DATA + 0x14)], [5.0, 6.0]);
    assert_eq!(f32s(&m, 7), [8.0, 7.0, 6.0, 5.0]);
}

#[test]
fn logic_compare_and_masks() {
    let mut m = Machine::new();
    set_f32(&mut m, 0, [1.0, -2.0, f32::NAN, 4.0]);
    set_f32(&mut m, 1, [1.0, 3.0, 0.0, -4.0]);
    m.run(|a| {
        a.movaps(xmm2, xmm0)?;
        a.cmpps(xmm2, xmm1, 1)?; // lt
        a.movaps(xmm3, xmm0)?;
        a.cmpps(xmm3, xmm1, 4)?; // neq (true on NaN)
        a.movaps(xmm4, xmm0)?;
        a.cmpss(xmm4, xmm1, 0)?; // eq on lane 0
        a.movmskps(eax, xmm0)?; // sign bits: lanes 1 (and NaN sign 0)
        a.xorps(xmm5, xmm5)?;
        a.movaps(xmm6, xmm2)?;
        a.andnps(xmm6, xmm0)?; // keep lanes where !lt
        a.orps(xmm5, xmm1)?;
        a.andps(xmm5, xmm3)?;
        a.ret()
    });
    assert_eq!(u32s(&m, 2), [0, u32::MAX, 0, 0]);
    assert_eq!(u32s(&m, 3), [0, u32::MAX, u32::MAX, u32::MAX]);
    assert_eq!(u32s(&m, 4)[0], u32::MAX);
    assert_eq!(f32s(&m, 4)[1], -2.0);
    assert_eq!(m.cpu.regs[EAX], 0b0010);
    let x0 = u32s(&m, 0);
    assert_eq!(u32s(&m, 6), [x0[0], 0, x0[2], x0[3]]);
    let x1 = u32s(&m, 1);
    assert_eq!(u32s(&m, 5), [0, x1[1], x1[2], x1[3]]);
}

#[test]
fn every_compare_predicate_handles_nan() {
    let a = [1.0f32, f32::NAN, 2.0, -0.0];
    let b = [1.0f32, 3.0, f32::NAN, 0.0];
    let reference = |p: u32, x: f32, y: f32| -> bool {
        let un = x.is_nan() || y.is_nan();
        match p {
            0 => x == y,
            1 => x < y,
            2 => x <= y,
            3 => un,
            4 => x != y || un,
            5 => !(x < y),
            6 => !(x <= y),
            _ => !un,
        }
    };
    for p in 0..8u32 {
        let mut m = Machine::new();
        set_f32(&mut m, 0, a);
        set_f32(&mut m, 1, b);
        m.run(|asm| {
            asm.movaps(xmm2, xmm0)?;
            asm.cmpps(xmm2, xmm1, p)?;
            asm.movaps(xmm3, xmm0)?;
            asm.cmpss(xmm3, xmm1, p)?;
            asm.ret()
        });
        let want: [u32; 4] = std::array::from_fn(|i| if reference(p, a[i], b[i]) { u32::MAX } else { 0 });
        assert_eq!(u32s(&m, 2), want, "cmpps predicate {p}");
        assert_eq!(u32s(&m, 3)[0], want[0], "cmpss predicate {p}");
    }
}

#[test]
fn comiss_sets_eflags() {
    let mut m = Machine::new();
    m.run(|a| {
        a.comiss(xmm0, xmm1)?;
        a.pushfd()?;
        a.pop(dword_ptr(FLAGS_SLOT))?;
        a.ucomisd(xmm2, xmm3)?;
        a.seta(al)?;
        a.ret()
    });
    let f = m.main.unwrap();
    for (x, y) in [(1.0f32, 2.0f32), (2.0, 1.0), (3.0, 3.0), (f32::NAN, 1.0)] {
        set_f32(&mut m, 0, [x, 0.0, 0.0, 0.0]);
        set_f32(&mut m, 1, [y, 0.0, 0.0, 0.0]);
        m.cpu.xmm[2][..8].copy_from_slice(&f64::from(y).to_le_bytes());
        m.cpu.xmm[3][..8].copy_from_slice(&f64::from(x).to_le_bytes());
        m.call(f, &[]);
        let un = x.is_nan() || y.is_nan();
        let flags = m.saved_flags();
        assert_eq!(flags & 1 != 0, x < y || un, "CF {x} {y}");
        assert_eq!(flags & 0x40 != 0, x == y || un, "ZF {x} {y}");
        assert_eq!(flags & 0x4 != 0, un, "PF {x} {y}");
        assert_eq!(flags & 0x880, 0, "OF and SF clear");
        assert_eq!(m.cpu.regs[EAX] & 0xff, u32::from(y > x), "ucomisd {y} > {x}");
    }
}

#[test]
fn conversions() {
    let mut m = Machine::new();
    set_f32(&mut m, 0, [-2.5, 2.5, 3.7, -3.7]);
    m.w32(DATA, (-17i32) as u32);
    m.wf32(DATA + 4, 3e9);
    m.w32(DATA + 8, 0x3f80); // MXCSR: round down
    m.run(|a| {
        a.cvttss2si(eax, xmm0)?; // -2
        a.cvtss2si(ebx, xmm0)?; // -2 (nearest even)
        a.cvtsi2ss(xmm1, dword_ptr(DATA))?;
        a.cvtsi2sd(xmm2, ecx)?;
        a.cvttss2si(edx, dword_ptr(DATA + 4))?; // out of range
        a.cvttps2dq(xmm3, xmm0)?;
        a.cvtdq2ps(xmm4, xmm3)?;
        a.cvtps2pd(xmm5, xmm0)?;
        a.cvtpd2ps(xmm6, xmm5)?;
        a.cvtdq2pd(xmm7, xmm3)?;
        a.ldmxcsr(dword_ptr(DATA + 8))?;
        a.cvtss2si(esi, xmm0)?; // round down: -3
        a.stmxcsr(dword_ptr(DATA + 12))?;
        a.ret()
    });
    assert_eq!(m.cpu.regs[EAX] as i32, -2);
    assert_eq!(m.cpu.regs[EBX] as i32, -2);
    assert_eq!(f32s(&m, 1)[0], -17.0);
    assert_eq!(f64s(&m, 2)[0], 0.0);
    assert_eq!(m.cpu.regs[EDX], 0x8000_0000);
    assert_eq!(u32s(&m, 3).map(|x| x as i32), [-2, 2, 3, -3]);
    assert_eq!(f32s(&m, 4), [-2.0, 2.0, 3.0, -3.0]);
    assert_eq!(f64s(&m, 5), [-2.5, 2.5]);
    assert_eq!(f32s(&m, 6), [-2.5, 2.5, 0.0, 0.0]);
    assert_eq!(f64s(&m, 7), [-2.0, 2.0]);
    assert_eq!(m.cpu.regs[ESI] as i32, -3);
    assert_eq!(m.r32(DATA + 12), 0x3f80);
}

#[test]
fn mmx_arithmetic_and_saturation() {
    let mut m = Machine::new();
    set_u16x4(&mut m, 0, [1, 0x7fff, 0xffff, 100]);
    set_u16x4(&mut m, 1, [2, 1, 1, 0xff00]);
    m.run(|a| {
        a.movq(mm2, mm0)?;
        a.paddw(mm2, mm1)?;
        a.movq(mm3, mm0)?;
        a.paddsw(mm3, mm1)?;
        a.movq(mm4, mm0)?;
        a.paddusw(mm4, mm1)?;
        a.movq(mm5, mm0)?;
        a.pmullw(mm5, mm1)?;
        a.movq(mm6, mm0)?;
        a.pmulhw(mm6, mm1)?;
        a.movq(mm7, mm0)?;
        a.pcmpgtw(mm7, mm1)?;
        a.emms()?;
        a.ret()
    });
    assert_eq!(u16x4(&m, 2), [3, 0x8000, 0, 0xff64]);
    assert_eq!(u16x4(&m, 3), [3, 0x7fff, 0, 0xff64]);
    assert_eq!(u16x4(&m, 4), [3, 0x8000, 0xffff, 0xff64]);
    assert_eq!(u16x4(&m, 5), [2, 0x7fff, 0xffff, (100u32 * 0xff00) as u16]);
    let hi = |a: i16, b: i16| ((i32::from(a) * i32::from(b)) >> 16) as u16;
    assert_eq!(u16x4(&m, 6), [0, 0, 0xffff, hi(100, 0xff00u16 as i16)]);
    assert_eq!(u16x4(&m, 7), [0, 0xffff, 0, 0xffff]);
}

#[test]
fn pmaddwd_sums_signed_products_in_pairs() {
    let mut m = Machine::new();
    set_u16x4(&mut m, 0, [3, 0xfffe, 0x8000, 0x8000]);
    set_u16x4(&mut m, 1, [1000, 7, 0x8000, 0x8000]);
    m.run(|a| {
        a.movq(mm2, mm0)?;
        a.pmaddwd(mm2, mm1)?;
        a.emms()?;
        a.ret()
    });
    let low = m.cpu.mm[2] as u32;
    let high = (m.cpu.mm[2] >> 32) as u32;
    assert_eq!(low, (3 * 1000 - 2 * 7) as u32);
    // Both products are 0x4000_0000; their sum wraps to 0x8000_0000.
    assert_eq!(high, 0x8000_0000);
}

#[test]
fn mmx_shifts_unpacks_packs_and_moves() {
    let mut m = Machine::new();
    m.cpu.mm[0] = 0x8877_6655_4433_2211;
    m.cpu.mm[1] = 0xffee_ddcc_bbaa_9988;
    m.cpu.mm[2] = 3;
    m.run(|a| {
        a.movq(mm3, mm0)?;
        a.psllw(mm3, 4)?;
        a.movq(mm4, mm0)?;
        a.psraw(mm4, mm2)?;
        a.movq(mm5, mm0)?;
        a.psrlq(mm5, 64)?; // count >= 64 clears
        a.movq(mm6, mm0)?;
        a.punpcklbw(mm6, mm1)?;
        a.movq(mm7, mm0)?;
        a.punpckhwd(mm7, mm1)?;
        a.movd(eax, mm0)?;
        a.mov(ecx, 0x1234_5678)?;
        a.movd(mm1, ecx)?;
        a.pmovmskb(edx, mm0)?;
        a.pextrw(ebx, mm0, 3)?;
        a.mov(esi, 0xbeef)?;
        a.pinsrw(mm2, esi, 1)?;
        a.movq(mm0, mm7)?;
        a.packsswb(mm0, mm0)?;
        a.movq(qword_ptr(DATA), mm6)?;
        a.emms()?;
        a.ret()
    });
    let shl = |v: u64, n: u32| -> u64 {
        (0..4).map(|i| u64::from(((v >> (16 * i)) as u16) << n) << (16 * i)).sum()
    };
    assert_eq!(m.cpu.mm[3], shl(0x8877_6655_4433_2211, 4));
    let sra: u64 = (0..4)
        .map(|i| u64::from((((0x8877_6655_4433_2211u64 >> (16 * i)) as i16) >> 3) as u16) << (16 * i))
        .sum();
    assert_eq!(m.cpu.mm[4], sra);
    assert_eq!(m.cpu.mm[5], 0);
    assert_eq!(m.cpu.mm[6], 0xbb44_aa33_9922_8811);
    assert_eq!(m.r64(DATA), 0xbb44_aa33_9922_8811);
    assert_eq!(m.cpu.mm[7], 0xffee_8877_ddcc_6655);
    assert_eq!(m.cpu.regs[EAX], 0x4433_2211);
    assert_eq!(m.cpu.mm[1], 0x1234_5678);
    assert_eq!(m.cpu.regs[EDX], 0b1000_0000);
    assert_eq!(m.cpu.regs[EBX], 0x8877);
    assert_eq!(m.cpu.mm[2], 0xbeef_0003);
    // Words of mm7: 0x6655, 0xddcc, 0x8877, 0xffee -> 0x7f, 0x80, 0x80, 0xee.
    assert_eq!(m.cpu.mm[0], 0xee80_807f_ee80_807f);
    assert_eq!(m.cpu.fpu_tags, 0);
}

#[test]
fn sse2_integer_operations() {
    let mut m = Machine::new();
    for i in 0..16 {
        m.cpu.xmm[0][i] = i as u8;
        m.cpu.xmm[1][i] = 0xf0 + i as u8;
    }
    m.run(|a| {
        a.movdqa(xmm2, xmm0)?;
        a.paddb(xmm2, xmm1)?;
        a.movdqa(xmm3, xmm0)?;
        a.psrldq(xmm3, 4)?;
        a.movdqa(xmm4, xmm0)?;
        a.pslldq(xmm4, 2)?;
        a.movdqa(xmm5, xmm0)?;
        a.pcmpeqb(xmm5, xmm0)?;
        a.movdqa(xmm6, xmm0)?;
        a.punpcklqdq(xmm6, xmm1)?;
        a.movq(xmm7, xmm1)?;
        a.pmovmskb(eax, xmm1)?;
        a.movd(ecx, xmm1)?;
        a.pxor(xmm0, xmm0)?;
        a.ret()
    });
    let x2: Vec<u8> = (0..16).map(|i| (i + 0xf0 + i) as u8).collect();
    assert_eq!(m.cpu.xmm[2].to_vec(), x2);
    let x3: Vec<u8> = (0..16).map(|i| if i < 12 { i as u8 + 4 } else { 0 }).collect();
    assert_eq!(m.cpu.xmm[3].to_vec(), x3);
    let x4: Vec<u8> = (0..16).map(|i| if i < 2 { 0 } else { i as u8 - 2 }).collect();
    assert_eq!(m.cpu.xmm[4].to_vec(), x4);
    assert_eq!(m.cpu.xmm[5], [0xff; 16]);
    let x6: Vec<u8> = (0..16).map(|i| if i < 8 { i as u8 } else { 0xf0 + i as u8 - 8 }).collect();
    assert_eq!(m.cpu.xmm[6].to_vec(), x6);
    let x7: Vec<u8> = (0..16).map(|i| if i < 8 { 0xf0 + i as u8 } else { 0 }).collect();
    assert_eq!(m.cpu.xmm[7].to_vec(), x7);
    assert_eq!(m.cpu.regs[EAX], 0xffff);
    assert_eq!(m.cpu.regs[ECX], 0xf3f2_f1f0);
    assert_eq!(m.cpu.xmm[0], [0; 16]);
}
