//! Instruction decoding, control-flow classification and byte-pattern
//! recognisers (padding, prologues, implausible instructions).

use std::collections::HashMap;

use iced_x86::{Code, CpuidFeature, Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register};

use crate::pe::Image;

/// Executable ranges of an image, as `[start, end)` RVAs.
pub(super) struct CodeMap {
    pub ranges: Vec<(u32, u32)>,
}

impl CodeMap {
    pub fn new(image: &Image) -> Self {
        let mut ranges: Vec<(u32, u32)> = image
            .sections
            .iter()
            .filter(|s| s.is_code())
            .map(|s| {
                let size = if s.virtual_size != 0 { s.virtual_size } else { s.raw_size };
                let end = s.rva.saturating_add(size).min(image.data.len() as u32);
                (s.rva, end)
            })
            .filter(|(start, end)| start < end)
            .collect();
        ranges.sort_unstable();
        CodeMap { ranges }
    }

    pub fn range_of(&self, rva: u32) -> Option<(u32, u32)> {
        let i = self.ranges.partition_point(|&(start, _)| start <= rva);
        let (start, end) = *self.ranges.get(i.checked_sub(1)?)?;
        (rva < end).then_some((start, end))
    }

    pub fn contains(&self, rva: u32) -> bool {
        self.range_of(rva).is_some()
    }
}

/// How control leaves an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Flow {
    /// Falls through to the next instruction.
    Next,
    /// Unconditional direct jump.
    Jump(u32),
    /// Conditional direct branch (`jcc`, `loop`, `jecxz`); also falls through.
    Branch(u32),
    /// Direct call.
    Call(u32),
    /// `call $+5`: pushes its own return address and falls through.
    CallNext,
    /// `call dword ptr [iat_slot]`, with the import index.
    ImportCall(usize),
    /// `jmp dword ptr [iat_slot]`, with the import index.
    ImportJump(usize),
    /// Any other indirect call; falls through.
    IndirectCall,
    /// Indirect jump that is not (yet) a recovered jump table.
    IndirectJump,
    /// Indirect jump through a recovered jump table (index into the table list).
    Table(usize),
    Return,
    /// `int3`: execution does not continue in this function.
    Breakpoint,
    /// `ud2`, `hlt` and other instructions that always fault.
    Trap,
}

impl Flow {
    /// Whether the next instruction can execute after this one, ignoring calls
    /// that do not return.
    pub fn falls_through(self) -> bool {
        matches!(
            self,
            Flow::Next | Flow::Branch(_) | Flow::Call(_) | Flow::CallNext | Flow::ImportCall(_) | Flow::IndirectCall
        )
    }

    /// Whether the instruction ends a basic block.
    pub fn ends_block(self) -> bool {
        !matches!(self, Flow::Next | Flow::Call(_) | Flow::CallNext | Flow::ImportCall(_) | Flow::IndirectCall)
    }
}

/// Decodes the instruction at `rva`; `None` when it is invalid or would cross
/// the end of its code range.
pub(super) fn decode_at(image: &Image, map: &CodeMap, rva: u32) -> Option<Instruction> {
    let (_, end) = map.range_of(rva)?;
    let bytes = &image.data[rva as usize..end as usize];
    let mut decoder = Decoder::with_ip(32, bytes, u64::from(image.base.wrapping_add(rva)), DecoderOptions::NONE);
    let ins = decoder.decode();
    (!ins.is_invalid()).then_some(ins)
}

/// RVA of an absolute `[disp32]` memory operand without base or index.
pub(super) fn absolute_memory(ins: &Instruction, base: u32) -> Option<u32> {
    (ins.op0_kind() == OpKind::Memory
        && ins.memory_base() == Register::None
        && ins.memory_index() == Register::None
        && ins.segment_prefix() == Register::None)
        .then(|| ins.memory_displacement32().wrapping_sub(base))
}

/// Classifies the control flow of a decoded instruction. Branch targets are
/// returned as RVAs, unchecked.
pub(super) fn classify(ins: &Instruction, base: u32, iat: &HashMap<u32, usize>) -> Flow {
    let target = || (ins.near_branch_target() as u32).wrapping_sub(base);
    match ins.flow_control() {
        FlowControl::Next | FlowControl::XbeginXabortXend => Flow::Next,
        FlowControl::ConditionalBranch => Flow::Branch(target()),
        FlowControl::UnconditionalBranch => {
            if ins.op0_kind() == OpKind::NearBranch32 {
                Flow::Jump(target())
            } else {
                Flow::Trap
            }
        }
        FlowControl::Call => {
            if ins.op0_kind() != OpKind::NearBranch32 {
                Flow::Trap
            } else if ins.near_branch_target() == ins.next_ip() {
                Flow::CallNext
            } else {
                Flow::Call(target())
            }
        }
        FlowControl::IndirectCall => match absolute_memory(ins, base).and_then(|slot| iat.get(&slot)) {
            Some(&import) => Flow::ImportCall(import),
            None => Flow::IndirectCall,
        },
        FlowControl::IndirectBranch => match absolute_memory(ins, base).and_then(|slot| iat.get(&slot)) {
            Some(&import) => Flow::ImportJump(import),
            None => Flow::IndirectJump,
        },
        FlowControl::Return => {
            if matches!(ins.mnemonic(), Mnemonic::Ret) {
                Flow::Return
            } else {
                Flow::Trap
            }
        }
        FlowControl::Interrupt => {
            if ins.code() == Code::Int3 {
                Flow::Breakpoint
            } else {
                Flow::Trap
            }
        }
        FlowControl::Exception => Flow::Trap,
    }
}

/// CPU features a 2003 Windows game or its runtime can plausibly use.
fn era_feature(feature: CpuidFeature) -> bool {
    matches!(
        feature,
        CpuidFeature::INTEL8086
            | CpuidFeature::INTEL186
            | CpuidFeature::INTEL386
            | CpuidFeature::INTEL486
            | CpuidFeature::FPU
            | CpuidFeature::FPU287
            | CpuidFeature::FPU387
            | CpuidFeature::CMOV
            | CpuidFeature::CPUID
            | CpuidFeature::CX8
            | CpuidFeature::TSC
            | CpuidFeature::MMX
            | CpuidFeature::SSE
            | CpuidFeature::SSE2
            | CpuidFeature::D3NOW
            | CpuidFeature::D3NOWEXT
            | CpuidFeature::FXSR
            | CpuidFeature::PAUSE
            | CpuidFeature::PREFETCHW
            | CpuidFeature::CLFSH
    )
}

/// Instructions that compiled or hand-written user-mode Win32 code of the
/// time does not contain; reaching one almost always means the decoder is
/// walking through data.
pub(super) fn implausible(ins: &Instruction, bytes: &[u8]) -> Option<&'static str> {
    if ins.is_privileged() {
        return Some("privileged instruction");
    }
    if !ins.cpuid_features().iter().all(|&f| era_feature(f)) {
        return Some("instruction from an unexpected CPU extension");
    }
    if bytes.starts_with(&[0, 0]) {
        return Some("zero bytes decoded as code");
    }
    let reason = match ins.mnemonic() {
        Mnemonic::Aaa | Mnemonic::Aas | Mnemonic::Daa | Mnemonic::Das | Mnemonic::Aam | Mnemonic::Aad => {
            "BCD arithmetic"
        }
        Mnemonic::Into | Mnemonic::Bound | Mnemonic::Arpl | Mnemonic::Salc => "obsolete instruction",
        Mnemonic::Les | Mnemonic::Lds | Mnemonic::Lss | Mnemonic::Lfs | Mnemonic::Lgs => "far pointer load",
        Mnemonic::Retf | Mnemonic::Iret | Mnemonic::Iretd => "far return",
        Mnemonic::Int | Mnemonic::Int1 | Mnemonic::Hlt => "interrupt or halt",
        _ => "",
    };
    if !reason.is_empty() {
        return Some(reason);
    }
    if matches!(ins.flow_control(), FlowControl::Call | FlowControl::UnconditionalBranch)
        && matches!(ins.op0_kind(), OpKind::FarBranch16 | OpKind::FarBranch32)
    {
        return Some("far branch");
    }
    if matches!(ins.mnemonic(), Mnemonic::Call | Mnemonic::Jmp)
        && ins.op0_kind() == OpKind::Memory
        && matches!(ins.memory_size(), iced_x86::MemorySize::SegPtr16 | iced_x86::MemorySize::SegPtr32)
    {
        return Some("far indirect branch");
    }
    // Moves, pushes and pops of segment registers.
    for i in 0..ins.op_count() {
        if ins.op_kind(i) == OpKind::Register && ins.op_register(i).is_segment_register() {
            return Some("segment register operand");
        }
    }
    if has_memory_operand(ins) {
        // 16-bit addressing (`67` prefix) and a SIB scale without an index
        // register never appear in 32-bit compiled code.
        if ins.memory_base().is_gpr16() || ins.memory_index().is_gpr16() {
            return Some("16-bit addressing");
        }
        if ins.memory_index() == Register::None && ins.memory_index_scale() != 1 {
            return Some("scaled SIB without an index");
        }
    }
    // Segment overrides other than `fs:` (TEB access) are not emitted by MSVC.
    let prefix = ins.segment_prefix();
    if prefix != Register::None && prefix != Register::FS && ins.op_count() > 0 && has_memory_operand(ins) {
        return Some("unusual segment override");
    }
    None
}

/// Valid instructions that always fault in user mode: privileged ones and
/// software interrupts other than `int3`.
pub(super) fn faults(ins: &Instruction) -> bool {
    ins.is_privileged() || matches!(ins.mnemonic(), Mnemonic::Int | Mnemonic::Int1 | Mnemonic::Into)
}

fn has_memory_operand(ins: &Instruction) -> bool {
    (0..ins.op_count()).any(|i| {
        matches!(
            ins.op_kind(i),
            OpKind::Memory | OpKind::MemorySegSI | OpKind::MemorySegESI | OpKind::MemorySegDI | OpKind::MemorySegEDI
                | OpKind::MemoryESDI | OpKind::MemoryESEDI
        )
    })
}

/// Length of a single no-op used to pad between functions, if `bytes` starts
/// with one: `int3`, `nop`, `mov r,r`, `lea r,[r+0]` and `xchg ax,ax`.
pub(super) fn padding_len(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [0xcc, ..] | [0x90, ..] => Some(1),
        [0x66, 0x90, ..] => Some(2),
        // mov r32, r32 with identical registers (both encodings).
        [0x8b | 0x89, modrm, ..] if modrm >> 6 == 3 && (modrm >> 3) & 7 == modrm & 7 => Some(2),
        [0x8d, modrm, rest @ ..] => lea_nop(*modrm, rest),
        _ => None,
    }
}

/// `lea r, [r + 0]` in its disp8, disp32 and SIB forms.
fn lea_nop(modrm: u8, rest: &[u8]) -> Option<usize> {
    let mode = modrm >> 6;
    let reg = (modrm >> 3) & 7;
    let rm = modrm & 7;
    let (base, after) = if rm == 4 {
        // SIB: base must equal reg and the index must be "none" (100b).
        let sib = *rest.first()?;
        if (sib >> 3) & 7 != 4 || sib & 7 != reg {
            return None;
        }
        (sib & 7, &rest[1..])
    } else {
        (rm, rest)
    };
    if base != reg || (mode == 0 && base == 5) {
        return None;
    }
    let sib_len = usize::from(rm == 4);
    match mode {
        0 => Some(2 + sib_len),
        1 => (after.first() == Some(&0)).then_some(3 + sib_len),
        2 => (after.get(..4) == Some(&[0, 0, 0, 0])).then_some(6 + sib_len),
        _ => None,
    }
}

/// Byte sequences that MSVC and hand-written code of the period use to open a
/// function, strong enough to try in the middle of unexplained bytes.
pub(super) fn strong_prologue(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        // push ebp; mov ebp, esp
        [0x55, 0x8b, 0xec, ..] | [0x55, 0x89, 0xe5, ..]
        // push -1; push offset handler (C++ EH frame)
        | [0x6a, 0xff, 0x68, ..]
        // mov eax, fs:[0]
        | [0x64, 0xa1, 0, 0, 0, 0, ..]
        // sub esp, imm
        | [0x83, 0xec, _, ..] | [0x81, 0xec, _, _, _, _, ..]
        // mov eax, imm32; call __chkstk
        | [0xb8, _, _, _, _, 0xe8, ..]
        // push esi; mov esi, ecx / push edi; mov edi, ecx (thiscall)
        | [0x56, 0x8b, 0xf1, ..] | [0x57, 0x8b, 0xf9, ..] | [0x53, 0x8b, 0xd9, ..]
        // push ebx; push esi; push edi
        | [0x53, 0x56, 0x57, ..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Instruction {
        Decoder::with_ip(32, bytes, 0x1000_1000, DecoderOptions::NONE).decode()
    }

    #[test]
    fn padding_forms() {
        assert_eq!(padding_len(&[0xcc, 0xcc]), Some(1));
        assert_eq!(padding_len(&[0x8b, 0xff]), Some(2)); // mov edi, edi
        assert_eq!(padding_len(&[0x8b, 0xc1]), None); // mov eax, ecx
        assert_eq!(padding_len(&[0x8d, 0x49, 0x00]), Some(3)); // lea ecx, [ecx+0]
        assert_eq!(padding_len(&[0x8d, 0x49, 0x04]), None);
        assert_eq!(padding_len(&[0x8d, 0x64, 0x24, 0x00]), Some(4)); // lea esp, [esp+0]
        assert_eq!(padding_len(&[0x8d, 0xa4, 0x24, 0, 0, 0, 0]), Some(7)); // lea esp, [esp+0] disp32
        assert_eq!(padding_len(&[0x8d, 0x9b, 0, 0, 0, 0]), Some(6)); // lea ebx, [ebx+0] disp32
        assert_eq!(padding_len(&[0x8d, 0x05, 0, 0, 0, 0]), None); // lea eax, [abs]
    }

    #[test]
    fn classifies_calls_and_jumps() {
        let mut iat = HashMap::new();
        iat.insert(0x2000, 7usize);
        // call dword ptr [0x10002000]
        let ins = decode(&[0xff, 0x15, 0x00, 0x20, 0x00, 0x10]);
        assert_eq!(classify(&ins, 0x1000_0000, &iat), Flow::ImportCall(7));
        // jmp dword ptr [0x10002000]
        let ins = decode(&[0xff, 0x25, 0x00, 0x20, 0x00, 0x10]);
        assert_eq!(classify(&ins, 0x1000_0000, &iat), Flow::ImportJump(7));
        // call $+5
        let ins = decode(&[0xe8, 0, 0, 0, 0]);
        assert_eq!(classify(&ins, 0x1000_0000, &iat), Flow::CallNext);
        // jne -2 (to itself)
        let ins = decode(&[0x75, 0xfe]);
        assert_eq!(classify(&ins, 0x1000_0000, &iat), Flow::Branch(0x1000));
        // call eax
        let ins = decode(&[0xff, 0xd0]);
        assert_eq!(classify(&ins, 0x1000_0000, &iat), Flow::IndirectCall);
        // int3
        let ins = decode(&[0xcc]);
        assert_eq!(classify(&ins, 0x1000_0000, &iat), Flow::Breakpoint);
    }

    #[test]
    fn rejects_implausible_code() {
        assert!(implausible(&decode(&[0x00, 0x00]), &[0x00, 0x00]).is_some());
        assert!(implausible(&decode(&[0x63, 0xc0]), &[0x63, 0xc0]).is_some()); // arpl
        assert!(implausible(&decode(&[0xfa]), &[0xfa]).is_some()); // cli
        assert!(implausible(&decode(&[0x27]), &[0x27]).is_some()); // daa
        assert!(implausible(&decode(&[0x8e, 0xd8]), &[0x8e, 0xd8]).is_some()); // mov ds, ax
        let fs = [0x64, 0xa1, 0, 0, 0, 0]; // mov eax, fs:[0]
        assert!(implausible(&decode(&fs), &fs).is_none());
        let pf = [0x0f, 0x0d, 0x08]; // prefetch [eax] (3DNow!)
        assert!(implausible(&decode(&pf), &pf).is_none());
        let fld = [0xd9, 0x45, 0x08]; // fld dword ptr [ebp+8]
        assert!(implausible(&decode(&fld), &fld).is_none());
    }

    #[test]
    fn prologues() {
        assert!(strong_prologue(&[0x55, 0x8b, 0xec, 0x83]));
        assert!(strong_prologue(&[0x6a, 0xff, 0x68, 1, 2, 3, 4]));
        assert!(!strong_prologue(&[0x8b, 0x44, 0x24, 0x04]));
    }
}
