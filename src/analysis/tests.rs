//! End-to-end tests of [`analyze`] on hand-encoded code.

use super::testing::{ImageBuilder, RDATA, TEXT, rel32, va};
use super::*;

/// Assembles a `.text` image from pieces placed at fixed offsets from
/// `TEXT`, filling the holes with `int3`.
fn text(pieces: &[(u32, &[u8])]) -> Vec<u8> {
    let end = pieces.iter().map(|(at, bytes)| *at as usize + bytes.len()).max().unwrap_or(0);
    let mut out = vec![0xcc; end];
    for (at, bytes) in pieces {
        out[*at as usize..*at as usize + bytes.len()].copy_from_slice(bytes);
    }
    out
}

fn function(analysis: &Analysis, entry: u32) -> &Function {
    analysis.functions.iter().find(|f| f.entry == entry).unwrap_or_else(|| panic!("no function at {entry:#x}"))
}

fn coverage(analysis: &Analysis) -> &Coverage {
    &analysis.coverage[0]
}

#[test]
fn single_function() {
    // push ebp; mov ebp, esp; xor eax, eax; pop ebp; ret
    let image = ImageBuilder::new(&[0x55, 0x8b, 0xec, 0x33, 0xc0, 0x5d, 0xc3]).build();
    let analysis = analyze(&image).unwrap();
    assert_eq!(analysis.functions.len(), 1);
    assert_eq!(analysis.functions[0].blocks, vec![Block { start: TEXT, end: TEXT + 7 }]);
    assert_eq!(analysis.entry_kinds[&TEXT], EntryKind::ImageEntry);
    assert_eq!(coverage(&analysis).unexplained, 0);
}

#[test]
fn call_targets_and_branches_split_blocks() {
    let call = [&[0xe8][..], &rel32(TEXT, 5, TEXT + 0x20)].concat();
    let bytes = text(&[
        // 0x00: call 0x20; test eax, eax; je 0x0b; inc eax; ret
        (0x00, &call),
        (0x05, &[0x85, 0xc0, 0x74, 0x02, 0x40, 0xc3]),
        // 0x0b: ret
        (0x0b, &[0xc3]),
        // 0x20: mov eax, 1; ret
        (0x20, &[0xb8, 1, 0, 0, 0, 0xc3]),
    ]);
    let analysis = analyze(&ImageBuilder::new(&bytes).build()).unwrap();
    assert_eq!(analysis.functions.len(), 2);
    let main = function(&analysis, TEXT);
    assert_eq!(
        main.blocks,
        vec![
            Block { start: TEXT, end: TEXT + 9 },
            Block { start: TEXT + 9, end: TEXT + 0x0b },
            Block { start: TEXT + 0x0b, end: TEXT + 0x0c },
        ]
    );
    assert_eq!(analysis.entry_kinds[&(TEXT + 0x20)], EntryKind::CallTarget);
    assert_eq!(analysis.calls, vec![CallSite { site: TEXT, kind: CallKind::Direct(TEXT + 0x20) }]);
    let cov = coverage(&analysis);
    assert_eq!(cov.unexplained, 0);
    assert_eq!(cov.padding, cov.size - cov.code);
}

#[test]
fn tail_call_and_shared_tail() {
    // 0x00: export A: test ecx, ecx; je 0x10 (shared tail); jmp 0x20 (B)
    // 0x10: xor eax, eax; ret
    // 0x20: export B: mov eax, ecx; jmp 0x10
    let a = [&[0x85, 0xc9, 0x74, 0x0c, 0xe9][..], &rel32(TEXT + 4, 5, TEXT + 0x20)].concat();
    let b = [&[0x8b, 0xc1, 0xe9][..], &rel32(TEXT + 0x22, 5, TEXT + 0x10)].concat();
    let bytes = text(&[(0x00, &a), (0x10, &[0x33, 0xc0, 0xc3]), (0x20, &b)]);
    let image = ImageBuilder::new(&bytes).export(TEXT).export(TEXT + 0x20).build();
    let analysis = analyze(&image).unwrap();
    assert_eq!(analysis.functions.len(), 2);
    let a = function(&analysis, TEXT);
    // The jump to B is a tail call; the shared tail is copied into both.
    assert_eq!(
        a.blocks,
        vec![
            Block { start: TEXT, end: TEXT + 4 },
            Block { start: TEXT + 4, end: TEXT + 9 },
            Block { start: TEXT + 0x10, end: TEXT + 0x13 }
        ]
    );
    let b = function(&analysis, TEXT + 0x20);
    assert_eq!(b.blocks, vec![Block { start: TEXT + 0x10, end: TEXT + 0x13 }, Block { start: TEXT + 0x20, end: TEXT + 0x27 }]);
}

#[test]
fn no_return_calls_stop_decoding() {
    // 0x00: push 1; call [ExitProcess]; (garbage follows)
    // 0x20: call 0x30; (garbage); 0x30: wrapper around ExitProcess
    let iat = va(RDATA);
    let exit = [&[0x6a, 0x01, 0xff, 0x15][..], &iat].concat();
    let call = [&[0xe8][..], &rel32(TEXT + 0x20, 5, TEXT + 0x30)].concat();
    let wrapper = [&[0x6a, 0x00, 0xff, 0x15][..], &iat].concat();
    let bytes = text(&[
        (0x00, &exit),
        (0x08, &[0x00, 0x00, 0x63, 0xc0]),
        (0x20, &call),
        (0x25, &[0x00, 0x00, 0x27]),
        (0x30, &wrapper),
        (0x38, &[0xff, 0xff]),
    ]);
    let image = ImageBuilder::new(&bytes).import("ExitProcess").export(TEXT + 0x20).build();
    let analysis = analyze(&image).unwrap();
    assert!(analysis.diagnostics.issues.is_empty(), "{:?}", analysis.diagnostics.issues);
    assert_eq!(function(&analysis, TEXT).blocks, vec![Block { start: TEXT, end: TEXT + 8 }]);
    assert_eq!(function(&analysis, TEXT + 0x20).blocks, vec![Block { start: TEXT + 0x20, end: TEXT + 0x25 }]);
    assert_eq!(analysis.noreturn, vec![TEXT, TEXT + 0x20, TEXT + 0x30]);
    assert!(analysis.calls.contains(&CallSite { site: TEXT + 2, kind: CallKind::Import(0) }));
}

#[test]
fn jump_table_with_compare_bound() {
    // 0x00: mov eax, [esp+4]; cmp eax, 2; ja 0x20; jmp [eax*4 + table]
    // 0x18..0x1b: three ret cases; 0x20: default ret; table at 0x40.
    let table_va = va(TEXT + 0x40);
    let dispatch = [&[0x8b, 0x44, 0x24, 0x04, 0x83, 0xf8, 0x02, 0x77, 0x17, 0xff, 0x24, 0x85][..], &table_va].concat();
    let mut table = Vec::new();
    for case in [0x18, 0x19, 0x1a, 0x00] {
        table.extend_from_slice(&va(TEXT + case));
    }
    let bytes = text(&[(0x00, &dispatch), (0x18, &[0xc3, 0xc3, 0xc3]), (0x20, &[0xc3]), (0x40, &table)]);
    // All four dwords are relocated, but the compare admits keys 0..=2 only.
    let image = ImageBuilder::new(&bytes)
        .reloc(TEXT + 0x0c)
        .reloc(TEXT + 0x40)
        .reloc(TEXT + 0x44)
        .reloc(TEXT + 0x48)
        .reloc(TEXT + 0x4c)
        .build();
    let analysis = analyze(&image).unwrap();
    assert_eq!(analysis.jump_tables.len(), 1);
    let table = &analysis.jump_tables[0];
    assert_eq!((table.site, table.table, table.first_key), (TEXT + 9, TEXT + 0x40, 0));
    assert_eq!(table.targets, vec![TEXT + 0x18, TEXT + 0x19, TEXT + 0x1a]);
    let main = function(&analysis, TEXT);
    let starts: Vec<u32> = main.blocks.iter().map(|b| b.start - TEXT).collect();
    assert_eq!(starts, vec![0x00, 0x09, 0x18, 0x19, 0x1a, 0x20]);
    // The unused fourth dword is still a relocated pointer: data, not code.
    let cov = coverage(&analysis);
    assert_eq!(cov.data, 16);
    assert_eq!(cov.unexplained, 0);
}

#[test]
fn jump_table_bound_through_a_jae_guard() {
    // shr ecx, 2; cmp ecx, 8; jae 0x0e; jmp [ecx*4 + table]; 0x0e: ret
    let dispatch = [&[0xc1, 0xe9, 0x02, 0x83, 0xf9, 0x08, 0x73, 0x07, 0xff, 0x24, 0x8d][..], &va(TEXT + 0x40)].concat();
    let mut table = Vec::new();
    for i in 0..12u32 {
        table.extend_from_slice(&va(TEXT + 0x20 + i));
    }
    let bytes = text(&[(0x00, &dispatch), (0x13, &[0xc3]), (0x20, &[0xc3; 12]), (0x40, &table)]);
    let mut image = ImageBuilder::new(&bytes).reloc(TEXT + 0x0b);
    for i in 0..12u32 {
        image = image.reloc(TEXT + 0x40 + 4 * i);
    }
    let analysis = analyze(&image.build()).unwrap();
    let table = &analysis.jump_tables[0];
    assert_eq!(table.targets.len(), 8, "jae admits keys 0..8");
}

#[test]
fn jump_table_guard_in_a_predecessor_block() {
    // 0x00: cmp eax, 2; ja 0x30; jmp 0x10
    // 0x10: jmp [eax*4 + table] (only reached by the jmp at 0x05)
    // Five relocated entries follow; the guard admits three.
    let head = [0x83, 0xf8, 0x02, 0x77, 0x2b, 0xeb, 0x09];
    let dispatch = [&[0xff, 0x24, 0x85][..], &va(TEXT + 0x40)].concat();
    let mut table = Vec::new();
    for case in 0..5u32 {
        table.extend_from_slice(&va(TEXT + 0x20 + case));
    }
    let bytes = text(&[(0x00, &head), (0x10, &dispatch), (0x20, &[0xc3; 5]), (0x30, &[0xc3]), (0x40, &table)]);
    let mut image = ImageBuilder::new(&bytes).reloc(TEXT + 0x13);
    for i in 0..5u32 {
        image = image.reloc(TEXT + 0x40 + 4 * i);
    }
    let analysis = analyze(&image.build()).unwrap();
    let table = &analysis.jump_tables[0];
    assert!(table.guarded);
    assert_eq!(table.targets, vec![TEXT + 0x20, TEXT + 0x21, TEXT + 0x22]);
    // The two entries the guard excludes stay address-taken code.
    assert_eq!(analysis.entry_kinds.get(&(TEXT + 0x23)), Some(&EntryKind::CodePointer));
    assert!(analysis.diagnostics.dangling.is_empty());
}

#[test]
fn two_level_jump_table() {
    // cmp eax, 3; ja 0x20; movzx eax, byte ptr [eax + bytes]; jmp [eax*4 + table]
    let mut dispatch = vec![0x83, 0xf8, 0x03, 0x77, 0x1b, 0x0f, 0xb6, 0x80];
    dispatch.extend_from_slice(&va(TEXT + 0x48));
    dispatch.extend_from_slice(&[0xff, 0x24, 0x85]);
    dispatch.extend_from_slice(&va(TEXT + 0x40));
    let table = [va(TEXT + 0x18), va(TEXT + 0x19)].concat();
    let bytes = text(&[
        (0x00, &dispatch),
        (0x18, &[0xc3, 0xc3]),
        (0x20, &[0xc3]),
        (0x40, &table),
        (0x48, &[1, 0, 0, 1]),
    ]);
    let image = ImageBuilder::new(&bytes)
        .reloc(TEXT + 0x08)
        .reloc(TEXT + 0x0f)
        .reloc(TEXT + 0x40)
        .reloc(TEXT + 0x44)
        .build();
    let analysis = analyze(&image).unwrap();
    let table = &analysis.jump_tables[0];
    assert_eq!(table.index_table, Some(TEXT + 0x48));
    assert_eq!(table.indices, vec![1, 0, 0, 1]);
    assert_eq!(table.targets, vec![TEXT + 0x18, TEXT + 0x19]);
    assert_eq!(coverage(&analysis).unexplained, 0);
    assert_eq!(coverage(&analysis).data, 12);
}

#[test]
fn crt_lead_up_table_skips_key_zero() {
    // and eax, 3; jmp [eax*4 + table]; the first slot holds code bytes, so
    // the table really starts at table + 4 (keys 1..=3).
    let dispatch = [&[0x83, 0xe0, 0x03, 0xff, 0x24, 0x85][..], &va(TEXT + 0x0a)].concat();
    let table = [va(TEXT + 0x20), va(TEXT + 0x21), va(TEXT + 0x22)].concat();
    let bytes = text(&[(0x00, &dispatch), (0x0a, &[0x90, 0x90, 0x90, 0x90]), (0x0e, &table), (0x20, &[0xc3; 3])]);
    let image = ImageBuilder::new(&bytes).reloc(TEXT + 6).reloc(TEXT + 0x0e).reloc(TEXT + 0x12).reloc(TEXT + 0x16).build();
    let analysis = analyze(&image).unwrap();
    let table = &analysis.jump_tables[0];
    assert_eq!(table.first_key, 1);
    assert_eq!(table.targets, vec![TEXT + 0x20, TEXT + 0x21, TEXT + 0x22]);
}

#[test]
fn vtable_pointers_seed_functions_and_bad_ones_are_rejected() {
    // 0x10: ret 4 (virtual function); 0x20: data that a pointer targets;
    // 0x30: bytes nothing references.
    let bytes = text(&[
        (0x00, &[0xc3]),
        (0x10, &[0xc2, 0x04, 0x00]),
        (0x20, &[0x00, 0x00, 0x63, 0xc0, 0x00, 0x01]),
        (0x30, &[0x63, 0xc0]),
    ]);
    let image = ImageBuilder::new(&bytes).data_pointer(TEXT + 0x10).data_pointer(TEXT + 0x20).build();
    let analysis = analyze(&image).unwrap();
    assert_eq!(analysis.entry_kinds.get(&(TEXT + 0x10)), Some(&EntryKind::DataPointer));
    assert!(!analysis.entry_kinds.contains_key(&(TEXT + 0x20)));
    assert!(analysis.diagnostics.rejected_candidates >= 1);
    // The referenced object is data up to the padding that follows it.
    let cov = coverage(&analysis);
    assert_eq!((cov.data, cov.unexplained), (6, 2));
    assert_eq!(analysis.unexplained, vec![Range { start: TEXT + 0x30, end: TEXT + 0x32 }]);
}

#[test]
fn import_thunks_and_register_calls() {
    // 0x00: mov esi, [iat]; push 0; call esi; call thunk; ret
    // 0x20: thunk: jmp [iat]
    let iat = va(RDATA);
    let mut main = vec![0x8b, 0x35];
    main.extend_from_slice(&iat);
    main.extend_from_slice(&[0x6a, 0x00, 0xff, 0xd6, 0xe8]);
    main.extend_from_slice(&rel32(TEXT + 0x0a, 5, TEXT + 0x20));
    main.push(0xc3);
    let thunk = [&[0xff, 0x25][..], &iat].concat();
    let bytes = text(&[(0x00, &main), (0x20, &thunk)]);
    let image = ImageBuilder::new(&bytes).import("Sleep").build();
    let analysis = analyze(&image).unwrap();
    assert_eq!(
        analysis.calls,
        vec![
            CallSite { site: TEXT + 8, kind: CallKind::ImportRegister(0) },
            CallSite { site: TEXT + 0x0a, kind: CallKind::ImportThunk(0) },
        ]
    );
    assert_eq!(analysis.import_jumps, vec![(TEXT + 0x20, 0)]);
}

#[test]
fn gap_sweep_finds_unreferenced_functions_but_not_data() {
    // 0x00: ret; padding; 0x10: push ebp; mov ebp, esp; pop ebp; ret
    // 0x20: ASCII text that happens to decode; 0x40: bytes that are neither
    // (arpl, daa, salc).
    let bytes = text(&[
        (0x00, &[0xc3]),
        (0x10, &[0x55, 0x8b, 0xec, 0x5d, 0xc3]),
        (0x20, b"\x00\x00Hello, world\x00\x00"),
        (0x40, &[0x63, 0xc0, 0x27, 0xd6]),
    ]);
    let analysis = analyze(&ImageBuilder::new(&bytes).build()).unwrap();
    assert_eq!(analysis.entry_kinds.get(&(TEXT + 0x10)), Some(&EntryKind::Unreferenced));
    assert_eq!(analysis.functions.len(), 2);
    let cov = coverage(&analysis);
    assert_eq!((cov.data, cov.unexplained), (14, 4));
    assert_eq!(analysis.unexplained, vec![Range { start: TEXT + 0x40, end: TEXT + 0x44 }]);
}

#[test]
fn padding_after_lea_nops_is_a_boundary() {
    // ret; lea esp,[esp+0]; mov edi, edi; then an unreferenced function.
    let bytes = text(&[(0x00, &[0xc3, 0x8d, 0x64, 0x24, 0x00, 0x8b, 0xff]), (0x07, &[0x33, 0xc0, 0xc3])]);
    let analysis = analyze(&ImageBuilder::new(&bytes).build()).unwrap();
    assert_eq!(analysis.entry_kinds.get(&(TEXT + 7)), Some(&EntryKind::Unreferenced));
    let cov = coverage(&analysis);
    assert_eq!((cov.code, cov.padding, cov.unexplained), (4, 6, 0));
}

#[test]
fn faulting_instructions_end_paths_in_certain_functions() {
    // An exported port-I/O routine: mov dx, [esp+4]; in al, dx; ret
    let bytes = [0x66, 0x8b, 0x54, 0x24, 0x04, 0xec, 0xc3];
    let analysis = analyze(&ImageBuilder::new(&bytes).export(TEXT).build()).unwrap();
    assert_eq!(function(&analysis, TEXT).blocks, vec![Block { start: TEXT, end: TEXT + 6 }]);
    assert_eq!(analysis.diagnostics.faulting, vec![TEXT + 5]);
}

#[test]
fn game_modules() {
    let Ok(dir) = std::env::var("XIII_GAME_DIR") else { return };
    let mut dir = std::path::PathBuf::from(dir);
    if dir.join("system").is_dir() {
        dir.push("system");
    }
    let modules = [
        "XIII.exe", "Core.dll", "Engine.dll", "D3DDrv.dll", "WinDrv.dll", "Window.dll", "GUI.dll", "HXAudio.dll",
        "IpDrv.dll", "Xiii.dll", "XIDPawn.dll", "XIDCine.dll", "XIIIMP.dll", "UWeb.dll", "binkw32.dll",
        "msvcr70.dll", "msvci70.dll", "MSVCRT.dll",
    ];
    for name in modules {
        let image = crate::pe::Image::parse(name, &std::fs::read(dir.join(name)).unwrap()).unwrap();
        let analysis = analyze(&image).unwrap();
        for cov in &analysis.coverage {
            let explained = f64::from(cov.explained()) / f64::from(cov.non_padding());
            assert!(explained > 0.99, "{name} {}: {explained}", cov.section);
        }
        let diagnostics = &analysis.diagnostics;
        assert!(diagnostics.issues.is_empty(), "{name}: {:?}", diagnostics.issues);
        assert!(diagnostics.dangling.is_empty(), "{name}: {:?}", diagnostics.dangling);
        for function in &analysis.functions {
            assert!(function.blocks.windows(2).all(|w| w[0].end <= w[1].start), "{name} {:#x}", function.entry);
            assert!(function.blocks.iter().any(|b| b.start == function.entry), "{name} {:#x}", function.entry);
        }
    }
}
