//! Development tasks, run with `cargo run -p xtask -- <task>`.
//!
//! - `bundle`: builds the runtime and the installer in release mode and
//!   assembles `target/bundle/XIII Recompiler.app`, the installer app with
//!   the runtime it puts into game bundles.
//! - `game-bundle <game-folder> <XIII.app>`: builds a game bundle without
//!   the window, with the release runtime.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use xiii_install::bundle::{self, AppInfo};
use xiii_install::icon::{self, Placeholder};
use xiii_install::install::{self, Stage};
use xiii_install::{RUNTIME_NAME, sign};

const USAGE: &str = "usage:
  cargo run -p xtask -- bundle
  cargo run -p xtask -- game-bundle <game-folder> <XIII.app>";

/// File name of the installer app.
const INSTALLER_APP: &str = "XIII Recompiler.app";
const INSTALLER_EXECUTABLE: &str = "xiii-installer";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["bundle"] => bundle_installer(),
        ["game-bundle", game, app] => game_bundle(Path::new(game), Path::new(app)),
        _ => Err(anyhow::anyhow!("{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// The workspace root (the parent of this package).
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask lives in the workspace").to_path_buf()
}

/// Cargo's target directory for the workspace.
fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| workspace_root().join("target"))
}

/// Builds `packages` in release mode with the cargo running this task.
fn cargo_build_release(packages: &[&str]) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.current_dir(workspace_root()).args(["build", "--release"]);
    for package in packages {
        command.args(["-p", package]);
    }
    let status = command.status().context("running cargo build")?;
    if !status.success() {
        bail!("cargo build failed");
    }
    Ok(())
}

fn installer_info() -> AppInfo {
    AppInfo {
        identifier: "dev.xiii-recomp.installer".into(),
        name: "XIII Recompiler".into(),
        executable: INSTALLER_EXECUTABLE.into(),
        icon_file: "AppIcon.icns".into(),
        version: bundle::VERSION.into(),
        extra: vec![("LSApplicationCategoryType".into(), "public.app-category.utilities".into())],
    }
}

fn bundle_installer() -> Result<()> {
    cargo_build_release(&["xiii-recomp", "xiii-installer"])?;
    let release = target_dir().join("release");
    let app = target_dir().join("bundle").join(INSTALLER_APP);
    if app.exists() {
        std::fs::remove_dir_all(&app).with_context(|| format!("removing the old {}", app.display()))?;
    }
    let icns = icon::icns_with(|size| icon::placeholder(Placeholder::Installer, size))?;
    bundle::write_app(&app, &installer_info(), &release.join(INSTALLER_EXECUTABLE), &icns)?;
    bundle::install_executable(&release.join(RUNTIME_NAME), &app.join("Contents/MacOS").join(RUNTIME_NAME))?;
    sign::sign(&app)?;
    sign::verify(&app)?;
    println!("{}", app.display());
    Ok(())
}

fn game_bundle(game: &Path, app: &Path) -> Result<()> {
    cargo_build_release(&["xiii-recomp"])?;
    let runtime = target_dir().join("release").join(RUNTIME_NAME);
    let started = std::time::Instant::now();
    let mut last = None;
    let outcome = install::install(game, app, &runtime, &mut |stage| {
        let label = stage.label();
        if last != Some(label) {
            println!("{label}");
            last = Some(label);
        }
        if stage == Stage::Done {
            println!("({:.1} s)", started.elapsed().as_secs_f64());
        }
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!(
        "{}: {} files cloned, {} copied, {} icon",
        outcome.bundle.display(),
        outcome.copy.cloned,
        outcome.copy.copied,
        if outcome.own_icon { "the game's own" } else { "a generated" }
    );
    Ok(())
}
