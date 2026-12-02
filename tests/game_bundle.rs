//! Builds a game bundle from a real DRM-free game folder and starts it.
//!
//! Runs only when `XIII_DRM_FREE_GAME_DIR` names such a folder. The bundle
//! gets the runtime from `XIII_RUNTIME` when set (a release build starts
//! the game much faster) and this package's own build otherwise. The game
//! runs bounded, without an audio device, with a scratch data folder and
//! logs, and without the error alert.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use xiii_game::layout;
use xiii_install::{bundle, install, sign};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime() -> PathBuf {
    std::env::var_os("XIII_RUNTIME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_xiii-recomp")))
}

/// Starts the bundle's executable with `args` and waits for it, killing it
/// after `limit`. Returns whether it ended by itself.
fn run_bundle(bundle: &Path, scratch: &Path, args: &[&str], limit: Duration) -> bool {
    let mut child = Command::new(layout::executable(bundle))
        .args(args)
        .env("XIII_AUDIO", "null")
        .env("XIII_LOG_DIR", scratch.join("logs"))
        .env("XIII_NO_ALERT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("starting the bundle");
    let start = Instant::now();
    while start.elapsed() < limit {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn log(scratch: &Path) -> String {
    std::fs::read_to_string(scratch.join("logs/XIII.log")).unwrap_or_default()
}

#[test]
fn bundle_from_a_drm_free_folder_starts_the_game() {
    let Some(game) = std::env::var_os("XIII_DRM_FREE_GAME_DIR") else {
        eprintln!("XIII_DRM_FREE_GAME_DIR not set, skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("xiii-bundle-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let scratch = Scratch(dir.clone());
    let app = dir.join("XIII.app");

    let outcome = install::install(Path::new(&game), &app, &runtime(), &mut |_| {}).expect("building the bundle");
    assert!(outcome.own_icon, "the game's own icon is used");
    assert_eq!(outcome.copy.copied, 0, "the game files are cloned, not copied");
    assert!(bundle::is_game_bundle(&app));
    assert!(layout::game_dir(&app).join("system/XIII.exe").is_file() || layout::game_dir(&app).join("System/XIII.exe").is_file());
    assert!(layout::icon(&app).is_file());
    sign::verify(&app).expect("the bundle's signature is valid");

    let data = dir.join("data");
    let ended = run_bundle(
        &app,
        &scratch.0,
        &["--exit-after", "40", "--data", data.to_str().unwrap()],
        Duration::from_secs(90),
    );
    let text = log(&scratch.0);
    assert!(ended, "the game ends on --exit-after; log:\n{text}");
    assert!(text.contains("Game engine initialized"), "log:\n{text}");
    // Writes went to the data folder; the bundle's signature still holds.
    assert!(data.join("System").is_dir());
    sign::verify(&app).expect("the game did not write into its bundle");

    // A start that fails reports the error in the log (the alert is off).
    let ended = run_bundle(&app, &scratch.0, &["--exe", "/nonexistent/XIII.exe"], Duration::from_secs(60));
    let text = log(&scratch.0);
    assert!(ended);
    assert!(text.contains("the game stopped on an error"), "log:\n{text}");
    // The earlier log was kept.
    assert!(scratch.0.join("logs/XIII.1.log").is_file());
}
