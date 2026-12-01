//! Recovery of MSVC `switch` jump tables.
//!
//! MSVC emits two dispatch shapes:
//!
//! ```text
//!     cmp   eax, N            ; or `and eax, M`
//!     ja    default
//!     jmp   dword ptr [table + eax*4]
//!
//!     cmp   eax, N
//!     ja    default
//!     movzx ecx, byte ptr [index_table + eax]   ; or `mov cl, byte ptr [...]`
//!     jmp   dword ptr [table + ecx*4]
//! ```
//!
//! The bound comes from the guarding `cmp`/`and` found by walking back
//! through the instructions that fall into the `jmp`. The relocation table
//! independently bounds the dword table: every entry is a relocated pointer
//! into code, so the run of relocated slots starting at the table caps it.

use iced_x86::{Mnemonic, OpKind, Register};

use super::JumpTable;
use super::decode::Flow;
use super::discover::{BODY, Engine, START, TABLE};

/// Largest switch the recovery accepts.
const MAX_ENTRIES: u32 = 4096;
/// Instructions examined before the dispatch `jmp`.
const LOOKBACK: usize = 16;

/// Recovers the table dispatched by the indirect `jmp` at `site`.
///
/// `Ok(None)` means the jump does not have the shape of a switch;
/// `Err` means it does but the table could not be bounded or read.
pub(super) fn recover(engine: &mut Engine, site: u32) -> Result<Option<JumpTable>, &'static str> {
    let base = engine.image.base;
    let ins = &engine.insns[&site].ins;
    if ins.op0_kind() != OpKind::Memory
        || ins.memory_base() != Register::None
        || ins.memory_index() == Register::None
        || ins.memory_index_scale() != 4
    {
        return Ok(None);
    }
    let table = ins.memory_displacement32().wrapping_sub(base);
    let dispatch = Dispatch::find(engine, site, ins.memory_index().full_register32());

    // Hand-written code (the CRT's memcpy) dispatches through the same table
    // from several sites.
    if let Some(known) = engine.tables.iter().find(|t| t.table == table && t.index_table.is_none()) {
        if dispatch.index_table.is_none() {
            return Ok(Some(JumpTable { site, ..known.clone() }));
        }
    }

    let has_relocs = !engine.relocs.is_empty();
    let (index_table, indices) = match dispatch.index_table {
        Some(index_table) => {
            let count = match dispatch.bound {
                Some(bound) => bound,
                // Key compared against a register: the byte table ends where
                // the next relocated or claimed bytes begin.
                None if has_relocs => index_run(engine, index_table, relocated_run(engine, table)),
                None => 0,
            };
            if count == 0 || count > MAX_ENTRIES {
                return Err("switch index table could not be bounded");
            }
            let bytes = engine.image.bytes(index_table, count as usize).map_err(|_| "index table outside the image")?;
            (Some(index_table), bytes.to_vec())
        }
        None => (None, Vec::new()),
    };
    let wanted = match index_table {
        Some(_) => indices.iter().copied().max().map_or(0, |max| u32::from(max) + 1),
        None => dispatch.bound.unwrap_or(0),
    };
    let (first_key, count) = if !has_relocs {
        (0, wanted)
    } else {
        let run = relocated_run(engine, table);
        if wanted == 0 || run >= wanted {
            (0, if wanted == 0 { run } else { wanted })
        } else if run == 0 && index_table.is_none() {
            // `jmp [table + key*4]` with the leading keys excluded by the
            // code, so the first slots overlap whatever precedes the table.
            let first = (1..wanted).find(|&k| relocated_run(engine, table + 4 * k) >= wanted - k);
            match first {
                Some(first) => (first, wanted - first),
                None => (0, 0),
            }
        } else {
            engine.diag.table_bound_mismatches.push(site);
            (0, run)
        }
    };
    if count == 0 || count > MAX_ENTRIES {
        return Err("switch table could not be bounded");
    }
    let mut targets = Vec::with_capacity(count as usize);
    for key in first_key..first_key + count {
        let value = engine.image.u32(table + 4 * key).map_err(|_| "jump table outside the image")?;
        targets.push(value.wrapping_sub(base));
    }
    Ok(Some(JumpTable { site, table, first_key, targets, index_table, indices }))
}

/// Length of a byte index table whose entries must all be below `limit`,
/// ending at the first relocated slot, claimed byte or out-of-range value.
fn index_run(engine: &Engine, start: u32, limit: u32) -> u32 {
    let mut len = 0;
    while len < 256 {
        let at = start + len;
        let free = engine.kind.get(at as usize).is_some_and(|&k| k != START && k != BODY && k != TABLE);
        let relocated = (at.saturating_sub(3)..=at).any(|slot| engine.has_reloc(slot));
        let value = engine.image.data.get(at as usize).copied().unwrap_or(u8::MAX);
        if !free || relocated || u32::from(value) >= limit {
            break;
        }
        len += 1;
    }
    len
}

/// Number of consecutive relocated dwords at `table` that point into code
/// and do not overlap anything already claimed.
fn relocated_run(engine: &Engine, table: u32) -> u32 {
    let base = engine.image.base;
    let mut count = 0;
    loop {
        let slot = table + 4 * count;
        if count >= MAX_ENTRIES || !engine.has_reloc(slot) {
            return count;
        }
        let claimed = engine
            .kind
            .get(slot as usize..slot as usize + 4)
            .is_none_or(|bytes| bytes.iter().any(|&k| k == START || k == BODY || k == TABLE));
        let target = engine.image.u32(slot).unwrap_or(0).wrapping_sub(base);
        if claimed || !engine.map.contains(target) {
            return count;
        }
        count += 1;
    }
}

/// Base, index, scale and displacement of a memory operand.
type MemorySlot = (Register, Register, u32, u32);

fn memory_slot(ins: &iced_x86::Instruction) -> MemorySlot {
    (ins.memory_base(), ins.memory_index(), ins.memory_index_scale(), ins.memory_displacement32())
}

#[derive(Default)]
struct Dispatch {
    /// Number of valid keys (entries of the index table, or of the dword
    /// table when there is no index table).
    bound: Option<u32>,
    index_table: Option<u32>,
}

impl Dispatch {
    /// Walks back from the dispatch `jmp` through instructions that fall into
    /// it, tracking the registers that hold the switch key.
    fn find(engine: &Engine, site: u32, index: Register) -> Dispatch {
        let base = engine.image.base;
        let mut keys = vec![index];
        let mut found = Dispatch::default();
        let mut guard: Option<Mnemonic> = None;
        // Memory operand the key was loaded from, when it was.
        let mut key_slot: Option<MemorySlot> = None;
        let mut cursor = site;
        for _ in 0..LOOKBACK {
            let Some((&at, prev)) = engine.insns.range(..cursor).next_back() else { break };
            if at + prev.len() != cursor || !matches!(prev.flow, Flow::Next | Flow::Branch(_)) {
                break;
            }
            cursor = at;
            let p = &prev.ins;
            if matches!(prev.flow, Flow::Branch(_)) {
                guard.get_or_insert(p.mnemonic());
                continue;
            }
            // `cmp dword ptr [slot], N` where the key was loaded from `slot`.
            if p.mnemonic() == Mnemonic::Cmp
                && p.op0_kind() == OpKind::Memory
                && key_slot.is_some_and(|slot| slot == memory_slot(p))
                && matches!(p.op1_kind(), OpKind::Immediate8to32 | OpKind::Immediate32)
            {
                let limit = p.immediate(1) as u32;
                let inclusive = !matches!(guard, Some(Mnemonic::Jae));
                found.bound = Some(if inclusive { limit.saturating_add(1) } else { limit });
                break;
            }
            let names_key =
                p.op_count() > 0 && p.op0_kind() == OpKind::Register && keys.contains(&p.op0_register().full_register32());
            if !names_key || matches!(p.mnemonic(), Mnemonic::Test | Mnemonic::Push | Mnemonic::Bt) {
                continue;
            }
            let immediate = (p.op_count() == 2)
                .then(|| p.op1_kind())
                .filter(|kind| matches!(kind, OpKind::Immediate8 | OpKind::Immediate8to32 | OpKind::Immediate32))
                .map(|_| p.immediate(1) as u32);
            match (p.mnemonic(), immediate) {
                (Mnemonic::Cmp, Some(limit)) => {
                    // `jae` excludes the limit itself; `ja` and anything else
                    // admit it.
                    let inclusive = !matches!(guard, Some(Mnemonic::Jae));
                    found.bound = Some(if inclusive { limit.saturating_add(1) } else { limit });
                    break;
                }
                (Mnemonic::And, Some(mask)) => {
                    found.bound = Some(mask.saturating_add(1));
                    break;
                }
                (Mnemonic::Movzx | Mnemonic::Mov, None)
                    if found.index_table.is_none()
                        && p.op1_kind() == OpKind::Memory
                        && p.memory_size() == iced_x86::MemorySize::UInt8
                        && p.memory_base() != Register::None
                        && p.memory_index() == Register::None =>
                {
                    found.index_table = Some(p.memory_displacement32().wrapping_sub(base));
                    keys = vec![p.memory_base().full_register32()];
                    guard = None;
                }
                (Mnemonic::Mov, None) if p.op1_kind() == OpKind::Register => {
                    keys.push(p.op1_register().full_register32());
                }
                (Mnemonic::Mov, None)
                    if p.op1_kind() == OpKind::Memory
                        && p.memory_size() == iced_x86::MemorySize::UInt32
                        && key_slot.is_none() =>
                {
                    key_slot = Some(memory_slot(p));
                    let loaded = p.op0_register().full_register32();
                    keys.retain(|&r| r != loaded);
                }
                // `cmp` against a register, or any other write: unknown.
                _ => break,
            }
        }
        found
    }
}
