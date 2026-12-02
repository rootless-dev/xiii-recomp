# xiii-recomp

Runs the 2003 Windows game **XIII** natively on Apple Silicon Macs, from your
own copy of the game.

The game was only released for 32-bit x86 Windows and Direct3D 8. This project
reads the game's executable and libraries, recompiles their x86 code to arm64,
and provides the Windows and Direct3D services the game expects on top of
macOS and Metal. No Windows, Wine or virtual machine is involved.

**This repository contains no game files.** You need a copy of XIII that you
own. Nothing from the game is distributed here, and nothing should be added.

## Status

Playable but young. The intro movies, menus, mouse, keyboard and sound work,
and the first level has been played from start to finish. Known gaps:

- Later levels and save/load have had little testing.
- Multiplayer is untested.
- The first beach scene has a strong orange tint.

## Requirements

- An Apple Silicon Mac.
- A recent Rust toolchain (the workspace uses the 2024 edition).
- A DRM-free installation of XIII for Windows, such as a digital edition
  installed on a PC and copied over.

The original retail discs are not supported: their executable depends on a
disc-based copy protection, and this project does not circumvent it. The
installer detects that executable and refuses it.

## Installing the game

Build the installer and open it:

```
cargo run -p xtask -- bundle
open "target/bundle/XIII Recompiler.app"
```

Choose the folder that holds your XIII installation. The installer checks it
and builds a self-contained `XIII.app`, which you open like any other Mac
application. Opening the installer again later offers to open, rebuild or
remove the game.

To build the game app without the interface:

```
cargo run -p xtask -- game-bundle <game-folder> <path/to/XIII.app>
```

## Running from a terminal

```
cargo build --release
./target/release/xiii-recomp run <game-folder>
```

Running `xiii-recomp` with no arguments lists the other commands, which are
mostly diagnostics (`pe`, `analyze`, `imports`, `disasm`, `lift` and others).

## Where things are kept

| What | Where |
| --- | --- |
| Saves and settings | `~/Library/Application Support/xiii-recomp` |
| Logs | `~/Library/Logs/xiii-recomp/XIII.log` |

## How it works

- **Analysis.** The PE images are parsed and their functions and control flow
  are recovered with `iced-x86`.
- **Recompilation.** x86 code is translated to Cranelift IR and compiled to
  arm64. Code the game generates at run time is translated when it first runs.
- **Windows layer.** The parts of KERNEL32, USER32, GDI32, DirectInput,
  DirectSound, WinMM and COM that the game uses are implemented natively.
- **Graphics.** Direct3D 8 is implemented on Metal, including the fixed
  function pipeline and vertex shader translation.
- **Sound.** A software mixer plays through `cpal`.

## Layout

| Path | Contents |
| --- | --- |
| `src/` | Recompiler, runtime, Windows layer, Direct3D 8 on Metal, audio |
| `crates/xiii-game` | Game folder layout and PE helpers shared by the tools |
| `crates/xiii-install` | Validation of a game folder and building of `XIII.app` |
| `crates/xiii-installer` | The installer's interface, built with GPUI |
| `xtask` | Build tasks that assemble the app bundles |

## Tests

```
cargo test --workspace
```

Some tests need real game files and skip themselves otherwise. Point
`XIII_GAME_DIR` (and, for the installer checks, `XIII_DRM_FREE_GAME_DIR`) at a
game folder to run them.

## Legal

XIII is a trademark of its respective owners. This project is not affiliated
with or endorsed by the game's publisher or developer. It is an independent
compatibility tool and requires a legitimately obtained copy of the game.

## License

The code in this repository is released under the [MIT License](LICENSE).
