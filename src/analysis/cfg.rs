//! Per-function control-flow graphs, no-return inference and tracking of
//! registers loaded from the import address table.

use std::collections::{BTreeSet, HashMap, HashSet};

use iced_x86::{InstructionInfoFactory, OpAccess, OpKind, Register};

use super::decode::Flow;
use super::discover::{Engine, Insn, Seed};
use super::{Block, EntryKind, Function};

pub(super) struct Graph {
    /// Every non-dead entry, sorted.
    pub functions: Vec<Function>,
    /// Entries that a jump from another function reaches as a tail call.
    pub call_like: HashSet<u32>,
    /// Distinct instruction starts belonging to some function.
    pub code: BTreeSet<u32>,
    /// Instruction starts reachable only from dead-code fragments.
    pub dead: BTreeSet<u32>,
}

/// Calls `edge(target, is_jump)` for every successor of the instruction at
/// `at`. A direct call falls through only when `returns(callee)`.
pub(super) fn successors(
    engine: &Engine,
    at: u32,
    insn: &Insn,
    returns: impl Fn(u32) -> bool,
    mut edge: impl FnMut(u32, bool),
) {
    let next = at + insn.len();
    match insn.flow {
        Flow::Next | Flow::CallNext | Flow::IndirectCall => edge(next, false),
        Flow::Call(target) => {
            if returns(target) {
                edge(next, false);
            }
        }
        Flow::ImportCall(import) => {
            if !engine.noreturn_imports.contains(&import) {
                edge(next, false);
            }
        }
        Flow::Branch(target) => {
            edge(target, true);
            edge(next, true);
        }
        Flow::Jump(target) => edge(target, true),
        Flow::Table(index) => {
            for &target in &engine.tables[index].targets {
                edge(target, true);
            }
        }
        Flow::IndirectJump | Flow::ImportJump(_) | Flow::Return | Flow::Breakpoint | Flow::Trap => {}
    }
}

impl Graph {
    pub fn build(engine: &Engine) -> Graph {
        let call_like: HashSet<u32> = engine
            .entries
            .iter()
            .filter(|(_, seed)| matches!(seed, Seed::Function(kind) if kind.is_call_like()))
            .map(|(&entry, _)| entry)
            .collect();
        let mut graph = Graph { functions: Vec::new(), call_like, code: BTreeSet::new(), dead: BTreeSet::new() };
        for (&entry, &seed) in &engine.entries {
            let (function, reach) = graph.function(engine, entry);
            match seed {
                Seed::Function(_) => {
                    graph.code.extend(&reach);
                    graph.functions.push(function);
                }
                Seed::Dead => graph.dead.extend(&reach),
            }
        }
        let code = &graph.code;
        graph.dead.retain(|at| !code.contains(at));
        graph
    }

    fn function(&self, engine: &Engine, entry: u32) -> (Function, BTreeSet<u32>) {
        let mut reach = BTreeSet::new();
        let mut leaders = BTreeSet::from([entry]);
        let mut work = vec![entry];
        while let Some(at) = work.pop() {
            if !engine.insns.contains_key(&at) || !reach.insert(at) {
                continue;
            }
            let insn = &engine.insns[&at];
            successors(engine, at, insn, |callee| !engine.noreturn.contains(&callee), |target, jump| {
                if target != entry && self.call_like.contains(&target) {
                    return;
                }
                if jump {
                    leaders.insert(target);
                }
                work.push(target);
            });
        }

        let mut blocks: Vec<Block> = Vec::new();
        let mut open = false;
        for &at in &reach {
            let insn = &engine.insns[&at];
            let end = at + insn.len();
            match blocks.last_mut() {
                Some(block) if open && block.end == at && !leaders.contains(&at) => block.end = end,
                _ => blocks.push(Block { start: at, end }),
            }
            open = !insn.flow.ends_block()
                && !matches!(insn.flow, Flow::Call(callee) if engine.noreturn.contains(&callee))
                && !matches!(insn.flow, Flow::ImportCall(import) if engine.noreturn_imports.contains(&import));
        }
        (Function { entry, blocks }, reach)
    }

    /// Entries of functions with no path to a return, computed as a least
    /// fixed point. Unresolved indirect jumps, `int3` and paths that ended in
    /// a decode error count as possibly returning.
    pub fn noreturn(&self, engine: &Engine) -> HashSet<u32> {
        let mut returns: HashSet<u32> = HashSet::new();
        loop {
            let mut changed = false;
            for function in &self.functions {
                if !returns.contains(&function.entry) && self.may_return(engine, function.entry, &returns) {
                    returns.insert(function.entry);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        self.functions.iter().map(|f| f.entry).filter(|entry| !returns.contains(entry)).collect()
    }

    fn may_return(&self, engine: &Engine, entry: u32, returns: &HashSet<u32>) -> bool {
        let mut seen = HashSet::new();
        let mut work = vec![entry];
        // A C++ catch continuation is only reached through its address
        // (`mov eax, offset continuation` in a catch funclet) but runs in
        // the frame of the function it is laid out in, and may return from
        // it: a function whose try block always throws still returns.
        // Address-taken code between this entry and the next function that
        // is called or exported counts as part of the function.
        for (&at, &seed) in engine.entries.range(entry + 1..) {
            match seed {
                Seed::Function(EntryKind::CodePointer) => work.push(at),
                Seed::Function(EntryKind::DataPointer) | Seed::Dead => {}
                Seed::Function(_) => break,
            }
        }
        let callee_returns = |callee: u32| {
            !engine.noreturn.contains(&callee) && (returns.contains(&callee) || !engine.entries.contains_key(&callee))
        };
        while let Some(at) = work.pop() {
            if !seen.insert(at) {
                continue;
            }
            if at != entry && self.call_like.contains(&at) {
                if returns.contains(&at) {
                    return true;
                }
                continue;
            }
            let Some(insn) = engine.insns.get(&at) else { return true };
            match insn.flow {
                Flow::Return | Flow::IndirectJump | Flow::Breakpoint => return true,
                Flow::ImportJump(import) if !engine.noreturn_imports.contains(&import) => return true,
                _ => {}
            }
            successors(engine, at, insn, callee_returns, |target, _| work.push(target));
        }
        false
    }

    /// Instructions with a successor that is neither a block start of their
    /// own function nor a function entry: paths that ended in a decode error.
    pub fn dangling(&self, engine: &Engine) -> Vec<u32> {
        let mut out = Vec::new();
        for function in &self.functions {
            let starts: HashSet<u32> = function.blocks.iter().map(|b| b.start).collect();
            for block in &function.blocks {
                let Some((&at, insn)) = engine.insns.range(block.start..block.end).next_back() else { continue };
                successors(engine, at, insn, |callee| !engine.noreturn.contains(&callee), |target, _| {
                    if !starts.contains(&target) && !engine.entries.contains_key(&target) {
                        out.push(at);
                    }
                });
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Calls and jumps through a register that holds an IAT slot loaded in the
    /// same function, mapped to the import index.
    pub fn register_imports(&self, engine: &Engine) -> HashMap<u32, usize> {
        let mut found = HashMap::new();
        let mut factory = InstructionInfoFactory::new();
        for function in &self.functions {
            if function_loads_iat(engine, function) {
                track_function(engine, function, &mut factory, &mut found);
            }
        }
        found
    }
}

type RegState = [Option<usize>; 8];

fn iat_load(engine: &Engine, insn: &Insn) -> Option<(usize, usize)> {
    let ins = &insn.ins;
    if ins.mnemonic() != iced_x86::Mnemonic::Mov || ins.op0_kind() != OpKind::Register || !ins.op0_register().is_gpr32() {
        return None;
    }
    if ins.op1_kind() != OpKind::Memory || ins.memory_base() != Register::None || ins.memory_index() != Register::None {
        return None;
    }
    let slot = ins.memory_displacement32().wrapping_sub(engine.image.base);
    let import = *engine.iat.get(&slot)?;
    Some((ins.op0_register().number(), import))
}

fn function_loads_iat(engine: &Engine, function: &Function) -> bool {
    function.blocks.iter().any(|block| {
        engine.insns.range(block.start..block.end).any(|(_, insn)| iat_load(engine, insn).is_some())
    })
}

fn track_function(
    engine: &Engine,
    function: &Function,
    factory: &mut InstructionInfoFactory,
    found: &mut HashMap<u32, usize>,
) {
    let starts: HashMap<u32, Block> = function.blocks.iter().map(|b| (b.start, *b)).collect();
    let mut state_in: HashMap<u32, RegState> = HashMap::from([(function.entry, [None; 8])]);
    let mut work = vec![function.entry];
    while let Some(start) = work.pop() {
        let Some(block) = starts.get(&start) else { continue };
        let mut state = state_in[&start];
        let mut last = None;
        for (&at, insn) in engine.insns.range(block.start..block.end) {
            if matches!(insn.flow, Flow::IndirectCall | Flow::IndirectJump) && insn.ins.op0_kind() == OpKind::Register {
                let reg = insn.ins.op0_register();
                if reg.is_gpr32()
                    && let Some(import) = state[reg.number()]
                {
                    found.insert(at, import);
                }
            }
            transfer(engine, insn, factory, &mut state);
            last = Some((at, insn));
        }
        let Some((at, insn)) = last else { continue };
        successors(engine, at, insn, |callee| !engine.noreturn.contains(&callee), |target, _| {
            if !starts.contains_key(&target) {
                return;
            }
            let merged = match state_in.get(&target) {
                None => state,
                Some(old) => std::array::from_fn(|i| if old[i] == state[i] { old[i] } else { None }),
            };
            if state_in.get(&target) != Some(&merged) {
                state_in.insert(target, merged);
                work.push(target);
            }
        });
    }
}

fn transfer(engine: &Engine, insn: &Insn, factory: &mut InstructionInfoFactory, state: &mut RegState) {
    for used in factory.info(&insn.ins).used_registers() {
        let writes = matches!(
            used.access(),
            OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
        );
        let reg = used.register().full_register32();
        if writes && reg.is_gpr32() {
            state[reg.number()] = None;
        }
    }
    if matches!(insn.flow, Flow::Call(_) | Flow::CallNext | Flow::ImportCall(_) | Flow::IndirectCall) {
        // Caller-saved registers under every x86 Win32 calling convention.
        for reg in [Register::EAX, Register::ECX, Register::EDX] {
            state[reg.number()] = None;
        }
    }
    if let Some((reg, import)) = iat_load(engine, insn) {
        state[reg] = Some(import);
    }
}

/// Memory operands of `insn` that are absolute addresses, as RVAs with the
/// accessed size, used to mark data referenced inside code sections.
pub(super) fn absolute_data_refs(engine: &Engine, insn: &Insn) -> Option<(u32, u32)> {
    let ins = &insn.ins;
    let memory = (0..ins.op_count()).any(|i| ins.op_kind(i) == OpKind::Memory);
    if !memory || ins.memory_base() != Register::None || matches!(ins.mnemonic(), iced_x86::Mnemonic::Lea) {
        return None;
    }
    let rva = ins.memory_displacement32().wrapping_sub(engine.image.base);
    let size = if ins.memory_index() == Register::None { ins.memory_size().size().max(1) as u32 } else { 0 };
    Some((rva, size))
}
