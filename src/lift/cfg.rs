//! Decoding, basic-block recovery and arithmetic-flag liveness.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, bail};
use iced_x86::{
    Code, CpuidFeature, Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic,
    OpKind, Register, RflagsBits,
};

use super::LiftInput;

// Arithmetic flags, in iced's bit numbering.
pub const OF: u8 = RflagsBits::OF as u8;
pub const SF: u8 = RflagsBits::SF as u8;
pub const ZF: u8 = RflagsBits::ZF as u8;
pub const AF: u8 = RflagsBits::AF as u8;
pub const CF: u8 = RflagsBits::CF as u8;
pub const PF: u8 = RflagsBits::PF as u8;
pub const ALL: u8 = OF | SF | ZF | AF | CF | PF;

pub struct Insn {
    pub ins: Instruction,
    /// Flags read, and flags whose value is replaced.
    pub uses: u8,
    pub defs: u8,
    /// Flags somebody may read after this instruction.
    pub live_after: u8,
}

pub struct GuestBlock {
    pub start: u32,
    /// Index of the first and one past the last instruction.
    pub first: usize,
    pub end: usize,
    pub succs: Vec<usize>,
    pub live_in: u8,
    pub live_out: u8,
}

pub struct Cfg {
    pub insns: Vec<Insn>,
    pub blocks: Vec<GuestBlock>,
    /// Guest address of a block start to the block index.
    pub block_at: HashMap<u32, usize>,
    pub entry_block: usize,
    /// The function contains x87 instructions.
    pub uses_fpu: bool,
    /// `ret` hands the flags back to the caller.
    pub returns_flags: bool,
}

impl Cfg {
    pub fn build(input: &LiftInput, returns_flags: bool) -> Result<Cfg> {
        let insns = decode(input);
        let index_at: HashMap<u32, usize> =
            insns.iter().enumerate().map(|(i, insn)| (insn.ins.ip32(), i)).collect();
        if !index_at.contains_key(&input.function.entry) {
            bail!("function entry {:#x} is not inside its blocks", input.function.entry);
        }

        let mut leaders = BTreeSet::new();
        leaders.insert(input.function.entry);
        for block in &input.function.blocks {
            leaders.insert(block.start);
        }
        for &point in input.resume_points {
            if index_at.contains_key(&point) {
                leaders.insert(point);
            }
        }
        for insn in &insns {
            let ins = &insn.ins;
            for target in branch_targets(ins, input) {
                if index_at.contains_key(&target) {
                    leaders.insert(target);
                }
            }
            if ends_block(ins) {
                leaders.insert(ins.next_ip32());
            }
        }

        let mut blocks: Vec<GuestBlock> = Vec::new();
        for (i, insn) in insns.iter().enumerate() {
            let ip = insn.ins.ip32();
            let contiguous = i > 0 && insns[i - 1].ins.next_ip32() == ip;
            if !contiguous || leaders.contains(&ip) {
                blocks.push(GuestBlock {
                    start: ip,
                    first: i,
                    end: i + 1,
                    succs: Vec::new(),
                    live_in: 0,
                    live_out: 0,
                });
            } else {
                blocks.last_mut().unwrap().end = i + 1;
            }
        }
        let block_at: HashMap<u32, usize> =
            blocks.iter().enumerate().map(|(i, b)| (b.start, i)).collect();

        // Successor edges and the flags live where control leaves the function.
        // Calls and returns follow the calling conventions, so flags are dead
        // there; a jump into code outside the function (shared tails of
        // hand-written code, for example) may still read them.
        let mut exit_live = vec![0u8; blocks.len()];
        for (bi, block) in blocks.iter_mut().enumerate() {
            let ins = &insns[block.end - 1].ins;
            let mut succs = Vec::new();
            if falls_through(ins) {
                match block_at.get(&ins.next_ip32()) {
                    Some(&next) => succs.push(next),
                    None => exit_live[bi] = ALL,
                }
            }
            match ins.flow_control() {
                FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch => {
                    match block_at.get(&ins.near_branch32()) {
                        Some(&t) => succs.push(t),
                        None => exit_live[bi] = ALL,
                    }
                }
                FlowControl::IndirectBranch => {
                    for target in input.switch_tables.get(&ins.ip32()).into_iter().flatten() {
                        if let Some(&t) = block_at.get(target) {
                            succs.push(t);
                        }
                    }
                    // Unknown targets are reached through dispatch, which may
                    // land anywhere: keep every flag.
                    exit_live[bi] = ALL;
                }
                FlowControl::Return if returns_flags => exit_live[bi] = ALL,
                _ => {}
            }
            succs.sort_unstable();
            succs.dedup();
            block.succs = succs;
        }

        let uses_fpu = insns.iter().any(|i| is_x87(&i.ins));
        let entry_block = block_at[&input.function.entry];
        let mut cfg = Cfg { insns, blocks, block_at, entry_block, uses_fpu, returns_flags };
        cfg.flag_liveness(&exit_live);
        Ok(cfg)
    }

    fn flag_liveness(&mut self, exit_live: &[u8]) {
        let mut changed = true;
        while changed {
            changed = false;
            for bi in (0..self.blocks.len()).rev() {
                let mut live = exit_live[bi];
                for &s in &self.blocks[bi].succs {
                    live |= self.blocks[s].live_in;
                }
                self.blocks[bi].live_out = live;
                for insn in self.insns[self.blocks[bi].first..self.blocks[bi].end].iter().rev() {
                    live = (live & !insn.defs) | insn.uses;
                }
                if live != self.blocks[bi].live_in {
                    self.blocks[bi].live_in = live;
                    changed = true;
                }
            }
        }
        for block in &self.blocks {
            let mut live = block.live_out;
            for insn in self.insns[block.first..block.end].iter_mut().rev() {
                insn.live_after = live;
                live = (live & !insn.defs) | insn.uses;
            }
        }
    }
}

fn decode(input: &LiftInput) -> Vec<Insn> {
    let mut insns: Vec<Insn> = decode_reachable(input)
        .into_iter()
        .map(|ins| {
            let (uses, defs) = if ins.code() == Code::INVALID { (0, 0) } else { flag_effects(&ins) };
            Insn { ins, uses, defs, live_after: 0 }
        })
        .collect();
    insns.sort_by_key(|i| i.ins.ip32());
    insns
}

/// Decodes the instructions of a function reachable from its block starts
/// and switch targets by following direct branches and fall-through within
/// its blocks, so that data between code is not decoded. A start inside an
/// already decoded instruction is ignored.
pub fn decode_reachable(input: &LiftInput) -> Vec<Instruction> {
    let blocks = &input.function.blocks;
    let in_function = |a: u32| blocks.iter().any(|b| a >= b.start && a < b.end);
    // Decoded instructions by start address, with their end.
    let mut decoded: BTreeMap<u32, u32> = BTreeMap::new();
    let mut out = Vec::new();
    let mut work: Vec<u32> = blocks.iter().rev().map(|b| b.start).collect();
    work.extend(input.switch_tables.values().flatten().copied());
    work.push(input.function.entry);
    while let Some(start) = work.pop() {
        let mut ip = start;
        loop {
            if !in_function(ip) || decoded.contains_key(&ip) {
                break;
            }
            if decoded.range(..ip).next_back().is_some_and(|(_, &end)| end > ip) {
                break;
            }
            let offset = ip.wrapping_sub(input.code_base) as usize;
            let bytes = input.code.get(offset..).unwrap_or(&[]);
            let ins = Decoder::with_ip(32, bytes, u64::from(ip), DecoderOptions::NONE).decode();
            decoded.insert(ip, ins.next_ip32());
            out.push(ins);
            if ins.code() == Code::INVALID {
                break;
            }
            if matches!(ins.flow_control(), FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch)
                && ins.op_kind(0) == OpKind::NearBranch32
            {
                work.push(ins.near_branch32());
            }
            if !falls_through(&ins) {
                break;
            }
            ip = ins.next_ip32();
        }
    }
    out
}

/// Intra-function control transfer targets of an instruction.
fn branch_targets(ins: &Instruction, input: &LiftInput) -> Vec<u32> {
    match ins.flow_control() {
        FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch => vec![ins.near_branch32()],
        FlowControl::IndirectBranch => {
            input.switch_tables.get(&ins.ip32()).cloned().unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// The instruction transfers control, so the next one starts a block.
pub fn ends_block(ins: &Instruction) -> bool {
    ins.code() == Code::INVALID
        || !matches!(
            ins.flow_control(),
            FlowControl::Next | FlowControl::Call | FlowControl::IndirectCall
        )
        || is_trap(ins)
}

/// Execution can continue at the next instruction.
pub fn falls_through(ins: &Instruction) -> bool {
    if ins.code() == Code::INVALID || is_trap(ins) {
        return false;
    }
    matches!(
        ins.flow_control(),
        FlowControl::Next | FlowControl::Call | FlowControl::IndirectCall | FlowControl::ConditionalBranch
    )
}

/// Instructions that raise an exception unconditionally.
pub fn is_trap(ins: &Instruction) -> bool {
    matches!(
        ins.mnemonic(),
        Mnemonic::Int3 | Mnemonic::Int | Mnemonic::Int1 | Mnemonic::Ud2 | Mnemonic::Hlt | Mnemonic::Ud0 | Mnemonic::Ud1
    )
}

/// The instruction reads or writes x87 state.
pub fn is_x87(ins: &Instruction) -> bool {
    ins.cpuid_features()
        .iter()
        .any(|f| matches!(f, CpuidFeature::FPU | CpuidFeature::FPU287 | CpuidFeature::FPU387))
        || format!("{:?}", ins.mnemonic()).starts_with('F')
}

/// Flags an instruction reads and replaces, for liveness.
///
/// Flag writes that depend on a run-time count (shifts by CL, `rep cmps`)
/// may leave flags unchanged, so they count as reads as well.
fn flag_effects(ins: &Instruction) -> (u8, u8) {
    let mut uses = ins.rflags_read() as u8 & ALL;
    let mut defs = ins.rflags_modified() as u8 & ALL;
    match ins.flow_control() {
        // Calls follow the x86 calling conventions: flags do not survive.
        FlowControl::Call | FlowControl::IndirectCall => return (0, ALL),
        FlowControl::Return => return (0, 0),
        _ => {}
    }
    match ins.mnemonic() {
        Mnemonic::Shl
        | Mnemonic::Sal
        | Mnemonic::Shr
        | Mnemonic::Sar
        | Mnemonic::Rol
        | Mnemonic::Ror
        | Mnemonic::Rcl
        | Mnemonic::Rcr
        | Mnemonic::Shld
        | Mnemonic::Shrd => {
            let count = ins.op_count() - 1;
            match ins.op_kind(count) {
                OpKind::Register if ins.op_register(count) == Register::CL => uses |= defs,
                OpKind::Immediate8 if ins.immediate(count) & 0x1f == 0 => {
                    uses = 0;
                    defs = 0;
                }
                _ => {}
            }
        }
        Mnemonic::Cmpsb | Mnemonic::Cmpsw | Mnemonic::Cmpsd | Mnemonic::Scasb | Mnemonic::Scasw | Mnemonic::Scasd
            if ins.has_rep_prefix() || ins.has_repne_prefix() =>
        {
            uses |= defs
        }
        _ => {}
    }
    (uses, defs)
}
