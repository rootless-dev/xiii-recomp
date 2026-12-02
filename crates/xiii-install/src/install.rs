//! Builds, refreshes and removes game bundles.
//!
//! A new bundle is assembled next to its destination under a hidden name
//! (same volume, so the game files are cloned and the final move is a
//! rename), signed, and only then put in place; an earlier bundle there is
//! replaced only once the new one is complete. Recompiling reuses the game
//! files already in a bundle and rewrites everything else in place.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use xiii_game::layout;

use crate::bundle;
use crate::copy::{self, CopyStats};
use crate::icon;
use crate::sign;
use crate::validate::{self, GameFolder, Problem};

/// Where an install or a recompile is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Validating,
    Copying { done: u64, total: u64 },
    WritingBundle,
    Signing,
    Done,
}

impl Stage {
    /// What the stage is doing, for display.
    pub fn label(&self) -> &'static str {
        match self {
            Stage::Validating => "Checking the game files…",
            Stage::Copying { .. } => "Copying the game files…",
            Stage::WritingBundle => "Writing the app…",
            Stage::Signing => "Signing the app…",
            Stage::Done => "Done.",
        }
    }

    /// Overall progress from 0 to 1. Copying is most of the work.
    pub fn fraction(&self) -> f32 {
        match *self {
            Stage::Validating => 0.0,
            Stage::Copying { done, total } => 0.02 + 0.78 * if total == 0 { 1.0 } else { done as f32 / total as f32 },
            Stage::WritingBundle => 0.8,
            Stage::Signing => 0.85,
            Stage::Done => 1.0,
        }
    }
}

/// Why an install or a recompile failed.
#[derive(Debug)]
pub enum InstallError {
    /// The game folder cannot be used.
    Invalid(Problem),
    /// The bundle has no usable game files: a game folder is needed.
    NeedsGameFolder(Problem),
    /// Something else is in the way at the destination.
    Occupied(PathBuf),
    /// The runtime executable to put into the bundle is not there.
    MissingRuntime(PathBuf),
    Failed(anyhow::Error),
}

impl InstallError {
    pub fn summary(&self) -> String {
        match self {
            InstallError::Invalid(problem) => problem.summary(),
            InstallError::NeedsGameFolder(_) => "The game files inside the installed app are missing or damaged.".into(),
            InstallError::Occupied(path) => format!("There is already a different app at {}.", path.display()),
            InstallError::MissingRuntime(path) => {
                format!("The installer is incomplete: the game runtime {} is missing.", path.display())
            }
            InstallError::Failed(error) => format!("The app could not be written: {error:#}."),
        }
    }

    pub fn advice(&self) -> String {
        match self {
            InstallError::Invalid(problem) => problem.advice(),
            InstallError::NeedsGameFolder(_) => "Choose the game folder again to rebuild the app.".into(),
            InstallError::Occupied(_) => "Move it elsewhere, or choose another location for the game.".into(),
            InstallError::MissingRuntime(_) => "Get a complete copy of the XIII Recompiler app and try again.".into(),
            InstallError::Failed(_) => {
                "Check that the destination folder is writable and has enough free space, then try again.".into()
            }
        }
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.summary(), self.advice())
    }
}

impl std::error::Error for InstallError {}

impl From<anyhow::Error> for InstallError {
    fn from(error: anyhow::Error) -> Self {
        InstallError::Failed(error)
    }
}

/// The result of a finished install or recompile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub bundle: PathBuf,
    pub copy: CopyStats,
    /// Whether the icon is the game's own (or the generated placeholder).
    pub own_icon: bool,
}

/// Builds the game bundle at `destination` (a path ending in `.app`) from
/// the game folder `source`, with the runtime executable `runtime`.
pub fn install(
    source: &Path,
    destination: &Path,
    runtime: &Path,
    progress: &mut dyn FnMut(Stage),
) -> Result<Outcome, InstallError> {
    progress(Stage::Validating);
    let game = validate::inspect(source).map_err(InstallError::Invalid)?;
    install_validated(&game, destination, runtime, progress)
}

/// Like [`install`], with a folder that already passed validation.
pub fn install_validated(
    game: &GameFolder,
    destination: &Path,
    runtime: &Path,
    progress: &mut dyn FnMut(Stage),
) -> Result<Outcome, InstallError> {
    if !runtime.is_file() {
        return Err(InstallError::MissingRuntime(runtime.to_path_buf()));
    }
    if destination.exists() && !bundle::is_game_bundle(destination) {
        return Err(InstallError::Occupied(destination.to_path_buf()));
    }
    // A bundle cannot be built from its own game files in place.
    if game.root.starts_with(destination) {
        return Err(anyhow!("the game folder is inside the app being replaced").into());
    }
    let parent = destination.parent().context("the destination has no parent folder")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let staging = bundle::hidden_sibling(destination, "installing");
    remove_if_present(&staging)?;
    let result = build(game, &staging, runtime, progress);
    let (copy, own_icon) = match result {
        Ok(done) => done,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error.into());
        }
    };
    replace(&staging, destination)?;
    progress(Stage::Done);
    Ok(Outcome { bundle: destination.to_path_buf(), copy, own_icon })
}

fn build(game: &GameFolder, staging: &Path, runtime: &Path, progress: &mut dyn FnMut(Stage)) -> Result<(CopyStats, bool)> {
    let total = game.size();
    progress(Stage::Copying { done: 0, total });
    let copy = copy::copy_plan(&game.plan, &game.root, &layout::game_dir(staging), &mut |done| {
        progress(Stage::Copying { done, total })
    })
    .context("copying the game files")?;
    progress(Stage::WritingBundle);
    let own_icon = write_parts(staging, runtime)?;
    progress(Stage::Signing);
    sign::sign(staging)?;
    Ok((copy, own_icon))
}

/// Writes everything but the game files, taking the icon and the edition
/// from the bundle's game files. Returns whether the icon is the game's.
fn write_parts(bundle: &Path, runtime: &Path) -> Result<bool> {
    let game_dir = layout::game_dir(bundle);
    let (root, system, exe) = validate::locate(&game_dir).map_err(|p| anyhow!("{p}"))?;
    let (icns, own_icon) = icon::game_icns(&root, &exe)?;
    let edition = validate::edition(&root, &system);
    bundle::write_app(bundle, &bundle::game_info(&edition), runtime, &icns)?;
    Ok(own_icon)
}

/// Puts the finished bundle `staging` at `destination`, replacing the game
/// bundle there.
fn replace(staging: &Path, destination: &Path) -> Result<()> {
    let old = bundle::hidden_sibling(destination, "old");
    remove_if_present(&old)?;
    let had_old = destination.exists();
    if had_old {
        std::fs::rename(destination, &old).with_context(|| format!("moving {} aside", destination.display()))?;
    }
    if let Err(error) = std::fs::rename(staging, destination) {
        if had_old {
            let _ = std::fs::rename(&old, destination);
        }
        return Err(error).with_context(|| format!("moving the new app to {}", destination.display()));
    }
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Rebuilds the bundle around the game files it already has: a new
/// runtime, `Info.plist` and icon, signed again. Fails with
/// [`InstallError::NeedsGameFolder`] when its game files are unusable.
pub fn recompile(bundle_path: &Path, runtime: &Path, progress: &mut dyn FnMut(Stage)) -> Result<Outcome, InstallError> {
    progress(Stage::Validating);
    if !bundle::is_game_bundle(bundle_path) {
        return Err(anyhow!("{} is not a game app made by this installer", bundle_path.display()).into());
    }
    if !runtime.is_file() {
        return Err(InstallError::MissingRuntime(runtime.to_path_buf()));
    }
    let installed = crate::places::describe(bundle_path);
    if let Err(problem) = installed.game {
        return Err(InstallError::NeedsGameFolder(problem));
    }
    progress(Stage::WritingBundle);
    let own_icon = write_parts(bundle_path, runtime)?;
    progress(Stage::Signing);
    sign::sign(bundle_path)?;
    progress(Stage::Done);
    Ok(Outcome { bundle: bundle_path.to_path_buf(), copy: CopyStats::default(), own_icon })
}

/// Moves a game bundle to the Trash. Saves are in the data directory and
/// stay where they are.
pub fn move_to_trash(bundle_path: &Path) -> Result<PathBuf> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    if !bundle::is_game_bundle(bundle_path) {
        bail!("{} is not a game app made by this installer", bundle_path.display());
    }
    let path = NSString::from_str(&bundle_path.to_string_lossy());
    let url = NSURL::fileURLWithPath(&path);
    let mut trashed = None;
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, Some(&mut trashed))
        .map_err(|e| anyhow!("{}", e.localizedDescription()))?;
    let trashed = trashed.and_then(|u| u.path()).map(|p| PathBuf::from(p.to_string()));
    Ok(trashed.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate::tests::{Fixture, fake_game, protected_exe, scratch};

    fn setup(name: &str) -> (Fixture, PathBuf, PathBuf, PathBuf) {
        let dir = scratch(name);
        let source = dir.join("XIII Game");
        fake_game(&source, "System", None);
        // The runtime must be a Mach-O executable for codesign to sign it.
        let runtime = dir.join("xiii-recomp");
        std::fs::copy("/usr/bin/true", &runtime).unwrap();
        let destination = dir.join("Applications/XIII.app");
        (Fixture { root: dir }, source, runtime, destination)
    }

    #[test]
    fn install_builds_a_signed_self_contained_bundle() {
        let (_f, source, runtime, destination) = setup("install");
        let mut stages = Vec::new();
        let outcome = install(&source, &destination, &runtime, &mut |s| stages.push(s)).unwrap();
        assert_eq!(outcome.bundle, destination);
        assert!(!outcome.own_icon, "the fake game has no icon");
        assert_eq!(outcome.copy.copied, 0, "same volume: every file is cloned");
        assert!(outcome.copy.cloned > 0);

        assert_eq!(stages.first(), Some(&Stage::Validating));
        assert_eq!(stages.last(), Some(&Stage::Done));
        let order: Vec<u8> = stages
            .iter()
            .map(|s| match s {
                Stage::Validating => 0,
                Stage::Copying { .. } => 1,
                Stage::WritingBundle => 2,
                Stage::Signing => 3,
                Stage::Done => 4,
            })
            .collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]), "{stages:?}");
        let fractions: Vec<f32> = stages.iter().map(Stage::fraction).collect();
        assert!(fractions.windows(2).all(|w| w[0] <= w[1]), "{fractions:?}");

        let game = layout::game_dir(&destination);
        assert!(game.join("System/XIII.exe").is_file());
        assert!(game.join("Save").is_dir());
        assert!(!game.join("unins000.exe").exists());
        assert!(layout::executable(&destination).is_file());
        assert!(layout::icon(&destination).is_file());
        assert!(bundle::is_game_bundle(&destination));
        sign::verify(&destination).unwrap();
        assert!(!bundle::hidden_sibling(&destination, "installing").exists());
        // The source is left as it was.
        assert!(source.join("unins000.exe").is_file());
        assert!(source.join("System/XIII.exe").is_file());
    }

    #[test]
    fn reinstalling_replaces_the_old_bundle() {
        let (_f, source, runtime, destination) = setup("reinstall");
        install(&source, &destination, &runtime, &mut |_| {}).unwrap();
        std::fs::write(layout::game_dir(&destination).join("stale"), b"x").unwrap();
        install(&source, &destination, &runtime, &mut |_| {}).unwrap();
        assert!(!layout::game_dir(&destination).join("stale").exists());
        assert!(!bundle::hidden_sibling(&destination, "old").exists());
        sign::verify(&destination).unwrap();
    }

    #[test]
    fn another_app_at_the_destination_is_left_alone() {
        let (_f, source, runtime, destination) = setup("occupied");
        std::fs::create_dir_all(destination.join("Contents")).unwrap();
        let error = install(&source, &destination, &runtime, &mut |_| {}).unwrap_err();
        assert!(matches!(error, InstallError::Occupied(_)), "{error}");
        assert!(destination.join("Contents").is_dir());
    }

    #[test]
    fn protected_game_is_not_installed() {
        let (f, _, runtime, destination) = setup("install-protected");
        let source = f.root.join("Retail");
        fake_game(&source, "system", Some(protected_exe()));
        let error = install(&source, &destination, &runtime, &mut |_| {}).unwrap_err();
        assert!(matches!(error, InstallError::Invalid(Problem::CopyProtected)));
        assert!(!destination.exists());
        assert!(!bundle::hidden_sibling(&destination, "installing").exists());
    }

    #[test]
    fn missing_runtime_is_an_error() {
        let (f, source, _, destination) = setup("noruntime");
        let error = install(&source, &destination, &f.root.join("nothing"), &mut |_| {}).unwrap_err();
        assert!(matches!(error, InstallError::MissingRuntime(_)));
        assert!(!destination.exists());
    }

    #[test]
    fn recompile_reuses_the_bundled_game_files() {
        let (_f, source, runtime, destination) = setup("recompile");
        install(&source, &destination, &runtime, &mut |_| {}).unwrap();
        // The source may be gone by now.
        std::fs::remove_dir_all(&source).unwrap();
        let game_file = layout::game_dir(&destination).join("System/XIII.exe");
        let before = std::fs::metadata(&game_file).unwrap().modified().unwrap();
        std::fs::write(layout::executable(&destination), b"old runtime").unwrap();
        std::fs::remove_file(layout::icon(&destination)).unwrap();

        let mut stages = Vec::new();
        let outcome = recompile(&destination, &runtime, &mut |s| stages.push(s)).unwrap();
        assert_eq!(outcome.copy, CopyStats::default());
        assert!(!stages.iter().any(|s| matches!(s, Stage::Copying { .. })));
        // The runtime is back (signing rewrites its signature, so it is not
        // byte for byte the source).
        let executable = std::fs::read(layout::executable(&destination)).unwrap();
        assert!(executable.len() > 1000 && executable[..4] == std::fs::read(&runtime).unwrap()[..4]);
        assert!(layout::icon(&destination).is_file());
        assert_eq!(std::fs::metadata(&game_file).unwrap().modified().unwrap(), before);
        sign::verify(&destination).unwrap();
    }

    #[test]
    fn recompile_without_game_files_asks_for_the_folder() {
        let (_f, source, runtime, destination) = setup("recompile-missing");
        install(&source, &destination, &runtime, &mut |_| {}).unwrap();
        std::fs::remove_dir_all(layout::game_dir(&destination).join("System")).unwrap();
        let error = recompile(&destination, &runtime, &mut |_| {}).unwrap_err();
        assert!(matches!(error, InstallError::NeedsGameFolder(_)), "{error}");
        // Installing again from the folder repairs it.
        install(&source, &destination, &runtime, &mut |_| {}).unwrap();
        assert!(recompile(&destination, &runtime, &mut |_| {}).is_ok());
    }

    #[test]
    fn a_bundle_is_not_rebuilt_from_itself() {
        let (_f, source, runtime, destination) = setup("self-source");
        install(&source, &destination, &runtime, &mut |_| {}).unwrap();
        let error = install(&destination, &destination, &runtime, &mut |_| {}).unwrap_err();
        assert!(matches!(error, InstallError::Failed(_)));
        assert!(layout::game_dir(&destination).join("System/XIII.exe").is_file());
    }

    #[test]
    fn stage_fraction_follows_the_copy() {
        assert!((Stage::Copying { done: 0, total: 0 }.fraction() - 0.8).abs() < 1e-6);
        assert!(Stage::Copying { done: 50, total: 100 }.fraction() > Stage::Copying { done: 10, total: 100 }.fraction());
        assert_eq!(Stage::Done.fraction(), 1.0);
    }
}
