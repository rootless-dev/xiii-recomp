//! The `run` command: recompiles the game and runs it as a macOS
//! application.
//!
//! This is where the independent parts meet. The runtime (`runtime`) runs
//! guest code on guest threads; the AppKit backend (`host`) owns the
//! process main thread; the Direct3D 8 implementation (`d3d8`) finds the
//! `CAMetalLayer` of its device window through a layer source installed
//! here and hears about layer resizes from the host. Unattended runs are
//! bounded by `--exit-after` and can save what the game presents.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

use crate::runtime::runner::{self, RunOptions};
use crate::win32::Process;
use crate::{d3d8, host};

/// Saves the back buffer of presented frames as PNG files.
#[derive(Clone, Debug)]
pub struct Screenshot {
    /// Output file; a `{n}` in the name makes the capture periodic, with
    /// `{n}` replaced by 1, 2, 3...
    pub path: PathBuf,
    /// Time after the start of the game of the (first) capture, and the
    /// period of a periodic capture.
    pub after: Duration,
    /// Exit after a single capture was saved.
    pub exit: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub run: RunOptions,
    pub screenshot: Option<Screenshot>,
    /// Ends the process this long after the start of the game.
    pub exit_after: Option<Duration>,
    /// Holds back `--trace` output for this long after the start.
    pub trace_after: Option<Duration>,
    /// Scripted key presses and clicks.
    pub input: Vec<host::script::Step>,
    /// Give the game the engine's own `-nosound` switch, so that it does
    /// not start its audio subsystem.
    pub no_sound: bool,
}

/// The engine's command-line switch that skips the audio subsystem.
const NO_SOUND: &str = "-nosound";

/// Recompiles and runs the game; never returns once the game started.
pub fn run(game: &Path, mut options: Options) -> Result<()> {
    if options.no_sound && !options.run.args.iter().any(|a| a.eq_ignore_ascii_case(NO_SOUND)) {
        options.run.args.push(NO_SOUND.to_string());
    }
    if let Some(delay) = options.trace_after {
        crate::runtime::trace::hold_for(delay).context("starting the trace timer")?;
    }
    let runtime = runner::prepare(game, &options.run)?;
    connect_renderer();
    if let Some(shot) = options.screenshot {
        capture(runtime.process.clone(), shot);
    }
    if let Some(limit) = options.exit_after {
        watchdog(runtime.process.clone(), limit)?;
    }
    if !options.input.is_empty() {
        host::script::start(options.input)?;
    }
    host::run(move || {
        let code = match runner::run_main(&runtime) {
            Ok(code) => {
                println!("xiii-recomp: the game's main thread returned {code:#x}");
                code
            }
            Err(error) => {
                eprintln!("error: {error:#}");
                crate::fatal::report(&format!("{error:#}"));
                1
            }
        };
        runtime.process.exit(code as u32)
    })
}

/// Lets Direct3D devices present into the Metal layer of their window and
/// follow the window's size.
fn connect_renderer() {
    d3d8::set_layer_source(Box::new(host::surface::metal_layer));
    host::surface::on_resize(|hwnd, _, _| d3d8::window_resized(hwnd));
}

/// Ends the process after `limit`, whatever the game is doing.
fn watchdog(process: Arc<Process>, limit: Duration) -> Result<()> {
    std::thread::Builder::new()
        .name("exit-after".into())
        .spawn(move || {
            std::thread::sleep(limit);
            println!("xiii-recomp: exiting after {:.1} s (--exit-after)", limit.as_secs_f64());
            exit_now(&process, 0);
        })
        .context("starting the exit timer")?;
    Ok(())
}

/// Exits through `Process::exit` (saves the registry, closes the windows),
/// or at once if that does not finish quickly: a guest thread may hold a
/// lock it needs.
fn exit_now(process: &Arc<Process>, code: u32) -> ! {
    let process = process.clone();
    let _ = std::thread::Builder::new().name("exit".into()).spawn(move || process.exit(code));
    std::thread::sleep(Duration::from_secs(3));
    eprintln!("xiii-recomp: orderly exit did not finish, ending the process");
    // SAFETY: ends the process without running anything else.
    unsafe { libc::_exit(code as i32) }
}

fn capture(process: Arc<Process>, shot: Screenshot) {
    let start = Instant::now();
    let periodic = shot.path.to_string_lossy().contains("{n}");
    // Index of the next capture, or `None` once a single capture is done.
    let next = Mutex::new(Some(1u32));
    d3d8::on_present(Box::new(move |device| {
        let mut next = next.lock().unwrap();
        let Some(n) = *next else { return };
        if start.elapsed() < shot.after * n {
            return;
        }
        *next = if periodic { Some(n + 1) } else { None };
        let back = device.back_buffer();
        let pixels = device.read_surface(&d3d8::resources::SurfaceRef::whole(back.clone()));
        let path = if periodic {
            PathBuf::from(shot.path.to_string_lossy().replace("{n}", &n.to_string()))
        } else {
            shot.path.clone()
        };
        let (frames, draws) = device.stats();
        match write_png(&path, back.width, back.height, &pixels) {
            Ok(()) => println!(
                "xiii-recomp: saved frame {frames} ({}x{}, {draws} draws so far) to {}",
                back.width,
                back.height,
                path.display()
            ),
            Err(error) => eprintln!("xiii-recomp: saving {}: {error:#}", path.display()),
        }
        if shot.exit && !periodic {
            drop(next);
            exit_now(&process, 0);
        }
    }));
}

/// Writes `0xAARRGGBB` pixels, top row first, as an RGB PNG.
fn write_png(path: &Path, width: u32, height: u32, pixels: &[u32]) -> Result<()> {
    anyhow::ensure!(pixels.len() == (width * height) as usize, "read back {} pixels", pixels.len());
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let rgb: Vec<u8> = pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    writer.write_image_data(&rgb)?;
    writer.finish()?;
    Ok(())
}
