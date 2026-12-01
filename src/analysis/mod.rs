//! Function discovery and control-flow recovery for PE32 x86 images.
//!
//! [`analyze`] finds every function of an image by recursive descent from the
//! entry point, the exports and every address-taken code location, recovers
//! MSVC switch jump tables, infers functions that never return, and finally
//! sweeps the bytes nobody reached so that whatever is left unexplained is
//! reported rather than guessed.
//!
//! # Contract for consumers
//!
//! * Every [`Function`] is closed: each branch or jump-table target, and each
//!   fall-through successor, is either the start of one of its own blocks or
//!   the entry of another function (a tail call). Blocks may be shared by
//!   several functions; each function lists its own copy.
//! * A direct `call` whose callee is in [`Analysis::noreturn`] has no
//!   successor; its block ends after the call.
//! * Indirect jumps that are not in [`Analysis::jump_tables`] and are not
//!   import jumps are unresolved and need a runtime lookup.

mod cfg;
mod decode;
mod discover;
mod jumptable;
mod report;

use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::pe::Image;

pub use report::{Features, format_features, format_summary};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Block {
    /// RVA of the first instruction.
    pub start: u32,
    /// RVA just past the last instruction.
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Function {
    pub entry: u32,
    /// Sorted by `start`; the entry block is the one starting at `entry`.
    pub blocks: Vec<Block>,
}

/// Why an address is a function entry, strongest reason first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum EntryKind {
    /// The image entry point.
    ImageEntry,
    /// A non-forwarded export.
    Export,
    /// Target of a direct `call`.
    CallTarget,
    /// Pointed to from a data section (vtables, callback and EH tables).
    DataPointer,
    /// Address taken by an instruction operand or by an unrecognised table in
    /// a code section (`push offset`, `mov eax, offset` of EH continuations).
    /// Jumps to these from other functions are not tail calls.
    CodePointer,
    /// Found by the gap sweep, referenced by nothing that was decoded.
    Unreferenced,
}

impl EntryKind {
    /// Whether a jump to this entry from another function is a tail call.
    fn is_call_like(self) -> bool {
        self != EntryKind::CodePointer
    }
}

/// An MSVC `switch` dispatch: `jmp dword ptr [table + index*4]`, optionally
/// preceded by `movzx index, byte ptr [index_table + key]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JumpTable {
    /// RVA of the indirect `jmp`.
    pub site: u32,
    /// RVA the dispatch indexes from: the target of key `k` is read at
    /// `table + 4*k`.
    pub table: u32,
    /// Smallest key the code lets through to the dispatch. Hand-written CRT
    /// code indexes from `table - 4` with keys `1..=3`; compiled code always
    /// has 0 here.
    pub first_key: u32,
    /// Case targets (RVAs) of keys `first_key..first_key + targets.len()`.
    pub targets: Vec<u32>,
    /// RVA of the byte table mapping the key to a `targets` index.
    pub index_table: Option<u32>,
    /// Contents of the byte table (empty when there is none).
    pub indices: Vec<u8>,
    /// Whether the key range came from a guarding `cmp`/`and` rather than
    /// only from the run of relocated entries (which may include entries the
    /// code can never select).
    pub guarded: bool,
}

impl JumpTable {
    /// RVA range of the dword entries actually used.
    pub fn entries(&self) -> Range {
        let start = self.table + 4 * self.first_key;
        Range { start, end: start + 4 * self.targets.len() as u32 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum CallKind {
    /// Direct call to a function of this image.
    Direct(u32),
    /// `call dword ptr [iat_slot]`, with the index into `Image::imports`.
    Import(usize),
    /// Direct call to a `jmp dword ptr [iat_slot]` thunk of this image.
    ImportThunk(usize),
    /// `call reg` where the register was loaded from an IAT slot.
    ImportRegister(usize),
    /// Any other indirect call (virtual calls, function pointers).
    Indirect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CallSite {
    pub site: u32,
    pub kind: CallKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Range {
    pub start: u32,
    pub end: u32,
}

impl Range {
    pub fn len(&self) -> u32 {
        self.end - self.start
    }
}

/// Byte accounting for one code section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub section: String,
    pub start: u32,
    pub size: u32,
    /// Instructions of some function.
    pub code: u32,
    /// Jump tables, index tables, operands' data and pointer tables.
    pub data: u32,
    /// Valid code only reachable after a call that never returns.
    pub dead: u32,
    /// `int3`, `nop`-equivalents and zero fill between functions.
    pub padding: u32,
    pub unexplained: u32,
}

impl Coverage {
    pub fn explained(&self) -> u32 {
        self.code + self.data + self.dead
    }

    pub fn non_padding(&self) -> u32 {
        self.size - self.padding
    }
}

/// An inconsistency found while decoding a function that was kept anyway
/// because its entry is certain (entry point, export or call target).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DecodeIssue {
    pub function: u32,
    pub at: u32,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Diagnostics {
    /// Recursive-descent passes run until the set of no-return functions
    /// stopped growing.
    pub passes: usize,
    /// Candidate entries (pointers, gap-sweep starts) rejected because they
    /// did not decode as sane code.
    pub rejected_candidates: usize,
    /// Pointers into code that land inside an instruction or a table.
    pub misaligned_pointers: usize,
    /// Sites of indirect jumps that look like a switch but whose table could
    /// not be bounded.
    pub unbounded_tables: Vec<u32>,
    /// Sites of jump tables where the compare bound exceeds the run of
    /// relocated entries (the shorter run is used).
    pub table_bound_mismatches: Vec<u32>,
    /// Sites of tables bounded by their relocation run that were shortened
    /// because another switch's table starts inside them.
    pub truncated_tables: Vec<u32>,
    /// `call $+5` sequences (push of the instruction pointer).
    pub call_next: usize,
    /// Privileged instructions and `int n` inside certain functions, kept as
    /// instructions that end their block with a fault.
    pub faulting: Vec<u32>,
    /// Block-ending instructions with a successor that is neither a block of
    /// their function nor a function entry (paths cut by a decode issue).
    pub dangling: Vec<u32>,
    pub issues: Vec<DecodeIssue>,
    /// First error of each rejected candidate.
    pub rejections: Vec<DecodeIssue>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Analysis {
    pub functions: Vec<Function>,
    /// Why each function entry was found.
    pub entry_kinds: BTreeMap<u32, EntryKind>,
    /// Entries of functions that never return to their caller.
    pub noreturn: Vec<u32>,
    /// Indices into `Image::imports` of imports that never return; calls to
    /// them have no successor either.
    pub noreturn_imports: Vec<usize>,
    pub jump_tables: Vec<JumpTable>,
    /// Every call instruction in function code, sorted by site.
    pub calls: Vec<CallSite>,
    /// `jmp dword ptr [iat_slot]` sites (thunks and import tail calls), with
    /// the import index.
    pub import_jumps: Vec<(u32, usize)>,
    /// Indirect jumps left unresolved (not tables, not imports).
    pub indirect_jumps: Vec<u32>,
    /// Every distinct code address whose address is taken somewhere.
    pub code_pointers: Vec<u32>,
    /// Number of distinct instructions in function code.
    pub instructions: usize,
    pub coverage: Vec<Coverage>,
    pub unexplained: Vec<Range>,
    pub dead_code: Vec<Range>,
    pub features: Features,
    pub diagnostics: Diagnostics,
}

/// Imports that never return to their caller.
const NORETURN_IMPORTS: &[&str] = &[
    "ExitProcess",
    "ExitThread",
    "FreeLibraryAndExitThread",
    "_exit",
    "exit",
    "_c_exit",
    "abort",
    "_CxxThrowException",
    "_amsg_exit",
    "longjmp",
    "?terminate@@YAXXZ",
    "?_inconsistency@@YAXXZ",
];

const MAX_PASSES: usize = 16;

/// Finds every function of `image` and its basic blocks.
pub fn analyze(image: &Image) -> Result<Analysis> {
    let noreturn_imports: HashSet<usize> = image
        .imports
        .iter()
        .enumerate()
        .filter(|(_, import)| match &import.symbol {
            crate::pe::ImportSymbol::Name(name) => NORETURN_IMPORTS.contains(&name.as_str()),
            crate::pe::ImportSymbol::Ordinal(_) => false,
        })
        .map(|(index, _)| index)
        .collect();

    let mut noreturn = HashSet::new();
    for pass in 1..=MAX_PASSES {
        let mut engine = discover::Engine::new(image, noreturn_imports.clone(), noreturn.clone());
        engine.run();
        let graph = cfg::Graph::build(&engine);
        let found = graph.noreturn(&engine);
        if found.is_subset(&noreturn) {
            return Ok(report::finish(&engine, &graph, pass));
        }
        noreturn.extend(found);
    }
    bail!("{}: no-return inference did not converge", image.name)
}

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod tests;
