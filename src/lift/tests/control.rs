//! Control flow: calls, returns, recursion, switch tables, dispatch, traps
//! and string instructions.

use iced_x86::code_asm::*;

use super::{CODE, DATA, Event, Machine, STACK_TOP, asm, asm_labels, events};
use crate::cpu::{EAX, EBX, ECX, EDI, EDX, ESI, ESP, FLAG_DF};

impl Machine {
    /// Assembles a function at `at`, writes it and returns `(entry, end)`.
    fn place(&mut self, at: u32, body: impl FnOnce(&mut CodeAssembler) -> Result<(), IcedError>) -> (u32, u32) {
        let code = asm(at, body);
        self.write(at, &code);
        (at, at + code.len() as u32)
    }
}

const F2: u32 = CODE + 0x400;
const F3: u32 = CODE + 0x800;

#[test]
fn recursive_factorial_cdecl() {
    let mut m = Machine::new();
    let fact = m.place(CODE, |a| {
        let mut base = a.create_label();
        a.mov(eax, dword_ptr(esp + 4))?;
        a.cmp(eax, 1)?;
        a.jle(base)?;
        a.push(eax)?;
        a.dec(eax)?;
        a.push(eax)?;
        a.call(u64::from(CODE))?;
        a.add(esp, 4)?;
        a.pop(ecx)?;
        a.imul_2(eax, ecx)?;
        a.ret()?;
        a.set_label(&mut base)?;
        a.mov(eax, 1)?;
        a.ret()
    });
    let f = m.lift(&[fact])[0];
    for (n, want) in [(1u32, 1u32), (5, 120), (10, 3_628_800), (12, 479_001_600)] {
        m.cpu.regs[ESP] = STACK_TOP;
        m.call(f, &[n]);
        assert_eq!(m.cpu.regs[EAX], want, "fact({n})");
        // cdecl: the caller removes the argument.
        assert_eq!(m.cpu.regs[ESP], STACK_TOP - 4);
    }
    assert!(m.reports[0].is_clean());
}

#[test]
fn recursive_fibonacci_with_frame_pointer() {
    let mut m = Machine::new();
    let fib = m.place(CODE, |a| {
        let mut done = a.create_label();
        a.push(ebp)?;
        a.mov(ebp, esp)?;
        a.push(ebx)?;
        a.mov(eax, dword_ptr(ebp + 8))?;
        a.cmp(eax, 2)?;
        // fib(0) = 0 and fib(1) = 1 are already in EAX.
        a.jb(done)?;
        a.lea(ecx, ptr(eax - 1))?;
        a.push(ecx)?;
        a.call(u64::from(CODE))?;
        a.add(esp, 4)?;
        a.mov(ebx, eax)?;
        a.mov(eax, dword_ptr(ebp + 8))?;
        a.sub(eax, 2)?;
        a.push(eax)?;
        a.call(u64::from(CODE))?;
        a.add(esp, 4)?;
        a.add(eax, ebx)?;
        a.set_label(&mut done)?;
        a.pop(ebx)?;
        a.pop(ebp)?;
        a.ret()
    });
    let f = m.lift(&[fib])[0];
    m.cpu.regs[EBX] = 0x1234;
    m.call(f, &[20]);
    assert_eq!(m.cpu.regs[EAX], 6765);
    assert_eq!(m.cpu.regs[EBX], 0x1234, "callee-saved register restored");
}

#[test]
fn stdcall_callee_cleans_arguments() {
    let mut m = Machine::new();
    let callee = m.place(F2, |a| {
        a.mov(eax, dword_ptr(esp + 4))?;
        a.sub(eax, dword_ptr(esp + 8))?;
        a.ret_1(8)
    });
    let caller = m.place(CODE, |a| {
        a.push(3)?;
        a.push(10)?;
        a.call(u64::from(F2))?;
        // No `add esp`: the callee popped its arguments.
        a.mov(ecx, esp)?;
        a.ret()
    });
    let f = m.lift(&[caller, callee])[0];
    m.call(f, &[]);
    assert_eq!(m.cpu.regs[EAX], 7);
    assert_eq!(m.cpu.regs[ECX], STACK_TOP - 4);
    assert_eq!(m.cpu.regs[ESP], STACK_TOP);
}

#[test]
fn indirect_calls_dispatch_and_imports() {
    let mut m = Machine::new();
    let slot = DATA + 0x40;
    m.w32(slot, F2);
    let callee = m.place(F2, |a| {
        a.add(eax, 1)?;
        a.ret()
    });
    let caller = m.place(CODE, |a| {
        a.xor(eax, eax)?;
        a.mov(ecx, F2)?;
        a.call(ecx)?; // through dispatch
        a.call(dword_ptr(slot))?; // import slot: direct symbol call
        a.mov(edx, slot)?;
        a.call(dword_ptr(edx))?; // memory, not an import slot: dispatch
        a.call(u64::from(F3))?; // unknown target: dispatch
        a.ret()
    });
    m.imports.insert(slot, super::guest_symbol(F2));
    let f = m.lift(&[caller, callee])[0];
    m.call(f, &[]);
    assert_eq!(m.cpu.regs[EAX], 3);
    assert_eq!(m.cpu.regs[ESP], STACK_TOP);
    assert_eq!(events(), vec![Event::Dispatch(F2), Event::Dispatch(F2), Event::UnknownDispatch(F3)]);
}

#[test]
fn unresolved_direct_call_goes_through_dispatch() {
    let mut m = Machine::new();
    let callee = m.place(F2, |a| {
        a.mov(eax, 42)?;
        a.ret()
    });
    let caller = m.place(CODE, |a| {
        a.call(u64::from(F2))?;
        a.ret()
    });
    m.unresolved.push(F2);
    let f = m.lift(&[caller, callee])[0];
    m.call(f, &[]);
    assert_eq!(m.cpu.regs[EAX], 42);
    assert_eq!(events(), vec![Event::Dispatch(F2)]);
}

#[test]
fn tail_jump_to_another_function() {
    let mut m = Machine::new();
    let g = m.place(F2, |a| {
        a.add(eax, 1)?;
        a.ret_1(4)
    });
    let f = m.place(CODE, |a| {
        a.mov(eax, dword_ptr(esp + 4))?;
        a.jmp(u64::from(F2))
    });
    let entry = m.lift(&[f, g])[0];
    m.call(entry, &[41]);
    assert_eq!(m.cpu.regs[EAX], 42);
    assert_eq!(m.cpu.regs[ESP], STACK_TOP);
}

#[test]
fn indirect_jump_materialises_flags_for_dispatch() {
    let mut m = Machine::new();
    let g = m.place(F2, |a| {
        a.setb(al)?;
        a.movzx(eax, al)?;
        a.ret()
    });
    let f = m.place(CODE, |a| {
        a.mov(ecx, F2)?;
        a.cmp(eax, ebx)?;
        a.jmp(ecx)
    });
    m.unresolved.push(F2);
    let entry = m.lift(&[f, g])[0];
    for (x, y, want) in [(1, 2, 1), (2, 1, 0), (5, 5, 0)] {
        m.cpu.regs[EAX] = x;
        m.cpu.regs[EBX] = y;
        m.call(entry, &[]);
        assert_eq!(m.cpu.regs[EAX], want, "{x} < {y}");
    }
}

#[test]
fn flags_cross_direct_jump_exits_and_flag_returning_calls() {
    let mut m = Machine::new();
    // Reads CF on entry: reached by a direct jump with CF live.
    let reads_cf = m.place(F2, |a| {
        a.setb(al)?;
        a.movzx(eax, al)?;
        a.ret()
    });
    // Hands the result of a comparison back in the flags.
    let compares = m.place(F3, |a| {
        a.cmp(eax, ebx)?;
        a.ret()
    });
    let caller = m.place(CODE, |a| {
        a.call(u64::from(F3))?;
        a.seta(cl)?;
        a.movzx(ecx, cl)?;
        a.cmp(ebx, eax)?;
        a.jmp(u64::from(F2))
    });
    let input_function = super::Function {
        entry: CODE,
        blocks: vec![super::Block { start: caller.0, end: caller.1 }],
    };
    let tables = std::collections::HashMap::new();
    let input = super::LiftInput {
        function: &input_function,
        code: &m.mem,
        code_base: 0,
        switch_tables: &tables,
        resume_points: &[],
    };
    assert_eq!(super::super::flag_returning_call_targets(&input).unwrap(), vec![F3]);
    m.flag_returning.push(F3);
    let f = m.lift(&[caller, reads_cf, compares])[0];
    for (x, y) in [(1u32, 2u32), (2, 1), (7, 7)] {
        m.cpu.regs[ESP] = STACK_TOP;
        m.cpu.regs[EAX] = x;
        m.cpu.regs[EBX] = y;
        m.call(f, &[]);
        assert_eq!(m.cpu.regs[ECX], u32::from(x > y), "seta after the call: {x} vs {y}");
        assert_eq!(m.cpu.regs[EAX], u32::from(y < x), "CF across the jump: {y} vs {x}");
    }
}

/// A switch with four cases and a default, through `jmp [eax*4 + table]`.
fn switch_function(m: &mut Machine, table: u32) -> (u32, u32, u32, Vec<u32>) {
    let (code, labels) = asm_labels(CODE, |a| {
        let mut jump = a.create_label();
        let mut default = a.create_label();
        let mut cases: Vec<CodeLabel> = (0..4).map(|_| a.create_label()).collect();
        let mut end = a.create_label();
        a.mov(eax, dword_ptr(esp + 4))?;
        a.cmp(eax, 3)?;
        a.ja(default)?;
        a.set_label(&mut jump)?;
        a.jmp(dword_ptr(eax * 4 + table))?;
        for (i, case) in cases.iter_mut().enumerate() {
            a.set_label(case)?;
            a.mov(eax, 100 + i as u32)?;
            a.jmp(end)?;
        }
        a.set_label(&mut default)?;
        a.mov(eax, 0xffff_ffffu32)?;
        a.set_label(&mut end)?;
        a.ret()?;
        let mut all = vec![jump];
        all.extend(cases);
        Ok(all)
    });
    m.write(CODE, &code);
    let jump = labels[0];
    let targets = labels[1..].to_vec();
    for (i, t) in targets.iter().enumerate() {
        m.w32(table + 4 * i as u32, *t);
    }
    (CODE, CODE + code.len() as u32, jump, targets)
}

#[test]
fn switch_table_becomes_br_table() {
    let mut m = Machine::new();
    let (start, end, jump, targets) = switch_function(&mut m, DATA);
    m.switch_tables.insert(jump, targets);
    let f = m.lift(&[(start, end)])[0];
    assert!(m.reports[0].is_clean());
    for i in 0..6u32 {
        m.cpu.regs[ESP] = STACK_TOP;
        m.call(f, &[i]);
        let want = if i < 4 { 100 + i } else { 0xffff_ffff };
        assert_eq!(m.cpu.regs[EAX], want, "case {i}");
    }
    assert!(events().is_empty(), "{:?}", events());
}

#[test]
fn switch_without_table_falls_back_to_dispatch() {
    let mut m = Machine::new();
    let (start, end, _, targets) = switch_function(&mut m, DATA);
    let f = m.lift(&[(start, end)])[0];
    m.call(f, &[2]);
    assert_eq!(events(), vec![Event::UnknownDispatch(targets[2])]);
}

#[test]
fn switch_through_register_uses_compare_tree() {
    let mut m = Machine::new();
    let table = DATA;
    let (code, labels) = asm_labels(CODE, |a| {
        let mut jump = a.create_label();
        let mut cases: Vec<CodeLabel> = (0..3).map(|_| a.create_label()).collect();
        a.mov(eax, dword_ptr(esp + 4))?;
        a.mov(ecx, dword_ptr(eax * 4 + table))?;
        a.set_label(&mut jump)?;
        a.jmp(ecx)?;
        for (i, case) in cases.iter_mut().enumerate() {
            a.set_label(case)?;
            a.mov(eax, 7 * i as u32)?;
            a.ret()?;
        }
        let mut all = vec![jump];
        all.extend(cases);
        Ok(all)
    });
    m.write(CODE, &code);
    for (i, t) in labels[1..].iter().enumerate() {
        m.w32(table + 4 * i as u32, *t);
    }
    m.switch_tables.insert(labels[0], labels[1..].to_vec());
    let f = m.lift(&[(CODE, CODE + code.len() as u32)])[0];
    for i in 0..3 {
        m.cpu.regs[ESP] = STACK_TOP;
        m.call(f, &[i]);
        assert_eq!(m.cpu.regs[EAX], 7 * i);
    }
    assert!(events().is_empty());
}

#[test]
fn get_eip_idiom_and_loops() {
    let mut m = Machine::new();
    let (code, labels) = asm_labels(CODE, |a| {
        let mut here = a.create_label();
        let mut top = a.create_label();
        let mut skip = a.create_label();
        let mut search = a.create_label();
        let mut found = a.create_label();
        a.call(here)?;
        a.set_label(&mut here)?;
        a.pop(esi)?;
        // Sum 1..=10 with `loop`.
        a.xor(eax, eax)?;
        a.mov(ecx, 10)?;
        a.set_label(&mut top)?;
        a.add(eax, ecx)?;
        a.loop_(top)?;
        // jecxz with ECX = 0 jumps.
        a.mov(edx, 1)?;
        a.jecxz(skip)?;
        a.mov(edx, 2)?;
        a.set_label(&mut skip)?;
        // loopne: count down until EBX reaches 3.
        a.mov(ecx, 10)?;
        a.mov(ebx, 7)?;
        a.set_label(&mut search)?;
        a.dec(ebx)?;
        a.cmp(ebx, 3)?;
        a.loopne(search)?;
        a.set_label(&mut found)?;
        a.mov(edi, ecx)?;
        a.ret()?;
        Ok(vec![here])
    });
    m.write(CODE, &code);
    let f = m.lift(&[(CODE, CODE + code.len() as u32)])[0];
    m.call(f, &[]);
    assert!(m.reports[0].is_clean(), "{:?}", m.reports[0]);
    assert_eq!(m.cpu.regs[ESI], labels[0]);
    assert_eq!(m.cpu.regs[EAX], 55);
    assert_eq!(m.cpu.regs[EDX], 1);
    assert_eq!(m.cpu.regs[EBX], 3);
    assert_eq!(m.cpu.regs[EDI], 6);
    assert_eq!(m.cpu.regs[ESP], STACK_TOP);
}

#[test]
fn flags_live_across_blocks() {
    let mut m = Machine::new();
    m.run(|a| {
        let mut next = a.create_label();
        let mut less = a.create_label();
        let mut end = a.create_label();
        a.cmp(eax, ebx)?;
        a.mov(ecx, 0)?;
        a.jmp(next)?;
        a.set_label(&mut next)?;
        a.jl(less)?;
        a.mov(ecx, 2)?;
        a.jmp(end)?;
        a.set_label(&mut less)?;
        a.adc(ecx, 0)?; // CF from the cmp two blocks earlier
        a.set_label(&mut end)?;
        a.ret()
    });
    let f = m.main.unwrap();
    for (x, y, want) in [(1u32, 2u32, 1u32), (0xffff_fffe, 1, 0), (3, 1, 2)] {
        m.cpu.regs[EAX] = x;
        m.cpu.regs[EBX] = y;
        m.call(f, &[]);
        assert_eq!(m.cpu.regs[ECX], want, "{x:#x} vs {y:#x}");
    }
}

#[test]
fn string_instructions_forward_and_backward() {
    let mut m = Machine::new();
    let src = DATA;
    let dst = DATA + 0x100;
    m.write(src, b"Hello, lifted world!\0");
    m.run(|a| {
        // rep movsb forward.
        a.cld()?;
        a.mov(esi, src)?;
        a.mov(edi, dst)?;
        a.mov(ecx, 21)?;
        a.rep().movsb()?;
        a.mov(dword_ptr(DATA + 0x80), esi)?;
        a.mov(dword_ptr(DATA + 0x84), edi)?;
        // rep stosd backward with DF = 1.
        a.std()?;
        a.mov(eax, 0xabab_abab_u32)?;
        a.mov(edi, dst + 0x4c)?;
        a.mov(ecx, 4)?;
        a.rep().stosd()?;
        a.cld()?;
        a.mov(dword_ptr(DATA + 0x88), edi)?;
        // repne scasb as strlen.
        a.mov(edi, src)?;
        a.xor(eax, eax)?;
        a.mov(ecx, 0xffff_ffff_u32)?;
        a.repne().scasb()?;
        a.not(ecx)?;
        a.dec(ecx)?;
        a.mov(dword_ptr(DATA + 0x8c), ecx)?;
        // repe cmpsb stops at the first difference.
        a.mov(esi, src)?;
        a.mov(edi, dst)?;
        a.mov(byte_ptr(dst + 7), b'L' as u32)?;
        a.mov(ecx, 21)?;
        a.repe().cmpsb()?;
        a.setne(al)?;
        a.mov(dword_ptr(DATA + 0x90), ecx)?;
        a.mov(dword_ptr(DATA + 0x94), eax)?;
        // lodsd and a single movsd.
        a.mov(esi, src)?;
        a.lodsd()?;
        a.mov(edi, DATA + 0x200)?;
        a.movsd()?;
        a.ret()
    });
    assert_eq!(m.read(dst, 21), b"Hello, Lifted world!\0");
    assert_eq!(m.r32(DATA + 0x80), src + 21);
    assert_eq!(m.r32(DATA + 0x84), dst + 21);
    for i in 0..4 {
        assert_eq!(m.r32(dst + 0x40 + 4 * i), 0xabab_abab);
    }
    assert_eq!(m.r32(DATA + 0x88), dst + 0x3c);
    assert_eq!(m.r32(DATA + 0x8c), 20, "strlen");
    // Mismatch at index 7: 8 bytes compared, 13 left.
    assert_eq!(m.r32(DATA + 0x90), 13);
    assert_eq!(m.r32(DATA + 0x94) & 0xff, 1);
    assert_eq!(m.cpu.regs[EAX], u32::from_le_bytes(*b"Hell"));
    assert_eq!(m.r32(DATA + 0x200), u32::from_le_bytes(*b"o, l"));
    assert_eq!(m.cpu.regs[ESI], src + 8);
    assert_eq!(m.cpu.eflags & FLAG_DF, 0);
}

#[test]
fn rep_with_zero_count_does_nothing() {
    let mut m = Machine::new();
    m.w32(DATA, 0x1111_1111);
    m.run(|a| {
        a.mov(edi, DATA)?;
        a.xor(ecx, ecx)?;
        a.mov(eax, 7)?;
        a.cmp(eax, 7)?; // ZF = 1
        a.rep().stosd()?;
        a.repne().scasd()?; // no iteration: ZF stays 1
        a.sete(bl)?;
        a.ret()
    });
    assert_eq!(m.r32(DATA), 0x1111_1111);
    assert_eq!(m.cpu.regs[EDI], DATA);
    assert_eq!(m.cpu.regs[EBX] & 0xff, 1);
}

#[test]
fn traps_and_unimplemented_instructions() {
    let mut m = Machine::new();
    let (start, end) = m.place(CODE, |a| {
        a.mov(eax, 1)?;
        a.aaa()?; // not translated: helper call, then execution continues
        a.mov(ebx, 2)?;
        a.int3()?;
        a.mov(ecx, 3)?;
        a.ret()
    });
    let f = m.lift(&[(start, end)])[0];
    let report = &m.reports[0];
    assert_eq!(report.unimplemented.len(), 1);
    assert_eq!(report.unimplemented[0].1, "aaa");
    m.cpu.regs[ECX] = 0;
    m.call(f, &[]);
    assert_eq!(m.cpu.regs[EBX], 2);
    assert_eq!(m.cpu.regs[ECX], 0, "int3 leaves the function");
    let aaa_at = CODE + 5;
    assert_eq!(events(), vec![Event::Unimplemented(aaa_at), Event::Interrupt(aaa_at + 6, 3)]);
}

#[test]
fn undecodable_bytes_call_the_unimplemented_helper() {
    let mut m = Machine::new();
    // mov eax, 5 followed by bytes that do not decode.
    let mut code = asm(CODE, |a| a.mov(eax, 5));
    code.extend_from_slice(&[0xf0, 0x90]); // lock nop: invalid
    m.write(CODE, &code);
    let f = m.lift(&[(CODE, CODE + code.len() as u32)])[0];
    assert_eq!(m.reports[0].invalid, vec![CODE + 5]);
    m.call(f, &[]);
    assert_eq!(m.cpu.regs[EAX], 5);
    assert_eq!(events(), vec![Event::Unimplemented(CODE + 5)]);
}
