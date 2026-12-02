mod analysis;
mod app;
mod audio;
mod audio_test;
mod bundled;
mod cpu;
mod d3d8;
mod disasm;
mod disc;
mod extract;
mod fatal;
mod host;
mod import_names;
mod inventory;
mod ishield;
mod lift;
mod loader;
mod mem;
mod runtime;
mod sector_scan;
mod win32;
mod window_test;

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Result, bail};
use xiii_game::{layout, pe};

const USAGE: &str = "usage:
  xiii-recomp list <discs-dir>               list disc and cabinet contents
  xiii-recomp extract <discs-dir> <out-dir> [English|French|Spanish]
                                             rebuild the installed game tree
  xiii-recomp extract-entry <discs-dir> <out-dir> <index>...
                                             extract cabinet entries by file index,
                                             whatever their file group
  xiii-recomp scan-sectors <image.bin>...    check every raw sector's sync, address,
                                             mode, EDC and ECC; list the anomalies
  xiii-recomp pe <file>                     describe a game executable or DLL
  xiii-recomp analyze <file>... [--json <out>] [--unexplained <n>]
                                             find functions and blocks, report coverage
  xiii-recomp imports <game-dir>             list the system imports the game needs
  xiii-recomp load <game-dir>                map the game modules and show the load map
  xiii-recomp lift <file>                    lift every function of a DLL and report coverage
  xiii-recomp disasm <file> <hex address> [count]
                                             disassemble a module from an address or RVA
  xiii-recomp window-test [seconds]          open a test window and print the input it receives
  xiii-recomp audio-test                     play a short, quiet tone sweep and pan test through
                                             waveOut and DirectSound (XIII_AUDIO=null: no device)
  xiii-recomp run <game-dir> [options] [-- <game arguments>]
                                             recompile the game and run it
      --trace          log host import calls with arguments and results (stderr)
      --trace-after <s>
                       like --trace, but write nothing for the first <s> seconds
      --trace-only <a,b,...>
                       like --trace, but only for imports whose DLL!Symbol
                       or caller (Module.dll+0x...) contains one of these
                       (case-insensitive)
      --trace-calls    also log every guest function entry
      --data <dir>     where the game's file writes go (default:
                       ~/Library/Application Support/xiii-recomp)
      --in-place       write into the game directory instead
      --cd <image|dir> disc image for the CD-ROM drive D:, or a directory
                       with the disc images (the play disc XIII_CD2 is used)
      --exe <path>     load XIII.exe from this path instead of the copy in
                       the game's system directory (everything else still
                       comes from the game directory)
      --threads <n>    lifting threads (default: all cores)
      --fake-import DLL!Symbol=value[:argbytes]
                       debugging aid: make an unimplemented import return
                       `value` and pop `argbytes` (logged on every use)
      --verify         run Cranelift's IR verifier on every function
      --screenshot <file.png>
                       save the back buffer of the first frame presented
                       after --after seconds; a {n} in the name saves one
                       every --after seconds (1, 2, 3...)
      --after <s>      when to take the screenshot (default 0)
      --then-exit      exit once the (single) screenshot is saved
      --exit-after <s> end the process after this many seconds
      --input <s>:<action>,<action>...
                       at <s> seconds, press keys (down, return, escape, a,
                       f1...; w~2 holds w for 2 s), click (click@x;y or
                       rclick@x;y, client coordinates; the pointer moves
                       there) or move the mouse (move@dx;dy, points) in
                       the focused window; repeatable, steps may overlap
      --no-sound       give the game the engine's -nosound switch: no audio
                       subsystem, no output device (--sound, the default,
                       undoes it); XIII_AUDIO=null keeps the audio
                       subsystem but sends its output nowhere
      XIII_RECOMP_DUMP_CODE=<dir> in the environment saves every block of
                       run-time code, as lifted, into <dir>

Inside a game app bundle (XIII.app/Contents/MacOS), started without a
command, it runs the bundled game; any arguments are `run` options.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match bundled::current_bundle().zip(bundled::launch_options(&args)) {
        Some((bundle, options)) => run_bundled(&bundle, &options),
        None => run(&args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            fatal::report(&format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run_bundled(bundle: &Path, options: &[String]) -> Result<()> {
    let game = bundled::start(bundle)?;
    let options: Vec<&str> = options.iter().map(String::as_str).collect();
    run_game(&game, &options)
}

fn run(args: &[String]) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list", discs] => list(Path::new(discs)),
        ["extract", discs, out] | ["extract", discs, out, _] => {
            let language = args.get(3).copied().unwrap_or(extract::LANGUAGES[0]);
            let set = extract::DiscSet::open(Path::new(discs))?;
            let summary = extract::extract(&set, language, Path::new(out))?;
            println!("extracted {} files, {} bytes, all checksums ok", summary.files, summary.bytes);
            Ok(())
        }
        ["extract-entry", discs, out, indices @ ..] if !indices.is_empty() => {
            let set = extract::DiscSet::open(Path::new(discs))?;
            for index in indices {
                let target = extract::extract_entry(&set, index.parse()?, Path::new(out))?;
                println!("{index}: {}", target.display());
            }
            Ok(())
        }
        ["scan-sectors", images @ ..] if !images.is_empty() => {
            images.iter().try_for_each(|image| sector_scan::scan(Path::new(image)))
        }
        ["pe", file] => pe_info(Path::new(file)),
        ["analyze", rest @ ..] if !rest.is_empty() => analyze(rest),
        ["imports", game] => {
            print!("{}", inventory::Inventory::scan(Path::new(game))?.report());
            Ok(())
        }
        ["load", game] => load_map(Path::new(game)),
        ["lift", file] => lift_survey(Path::new(file)),
        ["disasm", file, start] | ["disasm", file, start, _] => {
            let start = u32::from_str_radix(start.trim_start_matches("0x"), 16)?;
            let count = args.get(3).map_or(Ok(40), |n| n.parse())?;
            disasm::print(Path::new(file), start, count)
        }
        ["window-test"] => window_test::run(5),
        ["window-test", seconds] => window_test::run(seconds.parse()?),
        ["audio-test"] => audio_test::run(),
        ["run", game, rest @ ..] => run_game(Path::new(game), rest),
        [bundled::ALERT_COMMAND, log, message] => bundled::show_alert(Path::new(log), message),
        _ => bail!("{USAGE}"),
    }
}

fn seconds(value: Option<&&str>) -> Result<Duration> {
    let value = value.ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
    Ok(Duration::try_from_secs_f64(value.parse()?)?)
}

fn run_game(game: &Path, args: &[&str]) -> Result<()> {
    let mut session = app::Options::default();
    let options = &mut session.run;
    let mut data = layout::home().map(|home| layout::data_dir(&home));
    let mut screenshot = None;
    let mut after = Duration::ZERO;
    let mut screenshot_exit = false;
    let mut iter = args.iter();
    while let Some(&arg) = iter.next() {
        match arg {
            "--screenshot" => screenshot = Some(iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.into()),
            "--after" => after = seconds(iter.next())?,
            "--then-exit" => screenshot_exit = true,
            "--no-sound" => session.no_sound = true,
            "--sound" => session.no_sound = false,
            "--exit-after" => session.exit_after = Some(seconds(iter.next())?),
            "--input" => {
                let spec = iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
                session.input.push(host::script::parse(spec)?);
            }
            "--trace" => options.trace.imports = true,
            "--trace-after" => {
                options.trace.imports = true;
                session.trace_after = Some(seconds(iter.next())?);
            }
            "--trace-only" => {
                options.trace.imports = true;
                let list = iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
                let fragments: Vec<String> = list.split(',').map(str::to_string).collect();
                runtime::trace::set_filter(&fragments);
            }
            "--trace-calls" => {
                options.trace.imports = true;
                options.trace.calls = true;
            }
            "--verify" => options.verify = true,
            "--threads" => options.threads = iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.parse()?,
            "--data" => data = Some(iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.into()),
            "--in-place" => data = None,
            "--cd" => options.cd = Some(iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.into()),
            "--exe" => options.exe = Some(iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.into()),
            "--fake-import" => {
                options.fakes.push(iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.to_string());
            }
            "--" => {
                options.args = iter.map(|s| s.to_string()).collect();
                break;
            }
            other => bail!("unknown option {other}\n{USAGE}"),
        }
    }
    options.data_dir = data;
    session.screenshot = screenshot.map(|path| app::Screenshot { path, after, exit: screenshot_exit });
    app::run(game, session)
}

fn analyze(args: &[&str]) -> Result<()> {
    let mut files = Vec::new();
    let mut json = None;
    let mut limit = 20;
    let mut iter = args.iter();
    while let Some(&arg) = iter.next() {
        match arg {
            "--json" => json = Some(*iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?),
            "--unexplained" => limit = iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.parse()?,
            file => files.push(Path::new(file)),
        }
    }
    if files.is_empty() {
        bail!("{USAGE}");
    }
    let mut total = analysis::Features::default();
    let mut modules = std::collections::BTreeMap::new();
    for file in files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("image");
        let image = pe::Image::parse(name, &std::fs::read(file)?)?;
        let result = analysis::analyze(&image)?;
        print!("{}", analysis::format_summary(&image, &result, limit));
        total.add(&result.features);
        modules.insert(image.name.clone(), result);
    }
    print!("{}", analysis::format_features(&total));
    if let Some(path) = json {
        std::fs::write(path, serde_json::to_vec(&modules)?)?;
    }
    Ok(())
}

fn load_map(game: &Path) -> Result<()> {
    let process = win32::Process::new(win32::ProcessConfig::new(game))?;
    process.load_modules(loader::GAME_MODULES)?;
    let loader = process.loader.read().unwrap();
    let mut modules: Vec<&loader::Module> = loader.modules().iter().collect();
    modules.sort_by_key(|m| m.base);
    for m in modules {
        let note = if m.host {
            "host pseudo-module".to_string()
        } else if m.relocated() {
            format!("relocated from {:#010x}", m.preferred_base)
        } else {
            "preferred base".to_string()
        };
        println!("{:#010x}-{:#010x}  {:<16} {note}", m.base, m.base + m.size, m.name);
    }
    let stubs = loader.stubs();
    let missing = stubs.iter().filter(|s| !s.implemented).count();
    println!("{} host import stubs bound, {missing} of them traps", stubs.len());
    Ok(())
}

fn lift_survey(file: &Path) -> Result<()> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("image");
    let image = pe::Image::parse(name, &std::fs::read(file)?)?;
    let mut jit = lift::JitLifter::new()?;
    let survey = lift::survey::lift_module(&mut jit, &image);
    jit.finalize()?;
    print!("{name}: {}", survey.summary());
    Ok(())
}

fn pe_info(file: &Path) -> Result<()> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("image");
    let image = pe::Image::parse(name, &std::fs::read(file)?)?;
    println!(
        "{} base {:#x} size {:#x} entry {:#x} dll {}",
        image.name, image.base, image.size_of_image, image.entry, image.is_dll
    );
    for s in &image.sections {
        println!(
            "  {:<8} rva {:#08x} vsize {:#08x} code {} writable {}",
            s.name,
            s.rva,
            s.virtual_size,
            s.is_code(),
            s.is_writable()
        );
    }
    println!(
        "  {} imports, {} exports, {} relocations",
        image.imports.len(),
        image.exports.len(),
        image.relocs.len()
    );
    Ok(())
}

fn list(discs: &Path) -> Result<()> {
    let set = extract::DiscSet::open(discs)?;
    for disc in &set.discs {
        println!("{} [{}]: {} files", disc.image().display(), disc.volume, disc.files.len());
    }
    let cabinet = set.cabinet()?;
    println!("InstallShield cabinet v{}", cabinet.major_version);
    for group in &cabinet.groups {
        println!("group {:?}: files {}..={}", group.name, group.first_file, group.last_file);
    }
    for entry in cabinet.files.iter().filter(|e| e.is_valid()) {
        let group = cabinet.group_of(entry).map_or("-", |g| g.name.as_str());
        println!("{:>12} vol{} [{group}] {}", entry.expanded_size, entry.volume, entry.path);
    }
    Ok(())
}
