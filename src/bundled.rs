//! Starting the game from its macOS app bundle.
//!
//! Inside `XIII.app/Contents/MacOS`, the runtime started without a command
//! (by the Finder, the Dock or `open`) runs the game in the bundle's
//! `Contents/Resources/game`; any arguments it gets are `run` options.
//! Such a start has no terminal, so all output goes to a log file in
//! `~/Library/Logs/xiii-recomp` (`XIII_LOG_DIR` in the environment
//! overrides the folder), and an error that ends the game is shown in an
//! alert naming the log. The alert comes from a second copy of the
//! executable started with [`ALERT_COMMAND`], so that it appears whatever
//! state the failing process is in (`XIII_NO_ALERT` in the environment
//! leaves it out and only logs the error).

use std::io::IsTerminal;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use xiii_game::{layout, logs};

/// The hidden command that shows the fatal-error alert: `fatal-alert <log> <message>`.
pub const ALERT_COMMAND: &str = "fatal-alert";

/// Name of the log files.
const LOG_STEM: &str = "XIII";

/// Longest error text the alert shows; the log has all of it.
const ALERT_MESSAGE_LIMIT: usize = 700;

/// The game bundle this executable belongs to, if it runs from one that
/// holds game files.
pub fn current_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let bundle = layout::bundle_of_executable(&exe)?;
    layout::game_dir(&bundle).is_dir().then_some(bundle)
}

/// The `run` options of a start from the bundle, or `None` when `args`
/// name a command instead. Process serial number arguments (`-psn_...`),
/// which older systems pass to apps started by the Finder, are dropped.
pub fn launch_options(args: &[String]) -> Option<Vec<String>> {
    let args: Vec<String> = args.iter().filter(|a| !a.starts_with("-psn_")).cloned().collect();
    args.first().is_none_or(|a| a.starts_with('-')).then_some(args)
}

/// The folder for the log files.
fn log_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XIII_LOG_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    layout::home().map_or_else(|| std::env::temp_dir().join("xiii-recomp"), |home| layout::log_dir(&home))
}

/// Sends all further output to a new log file, arranges for a fatal error
/// to be shown, and returns the game folder of `bundle`.
pub fn start(bundle: &Path) -> Result<PathBuf> {
    let (log, file) = logs::start_log(&log_dir(), LOG_STEM, logs::KEPT_LOGS).context("creating the log file")?;
    if std::io::stderr().is_terminal() {
        eprintln!("xiii-recomp: writing the game's output to {}", log.display());
    }
    // SAFETY: `file` is open; descriptors 1 and 2 are replaced by copies of
    // it, and nothing else holds them.
    unsafe {
        libc::dup2(file.as_raw_fd(), libc::STDOUT_FILENO);
        libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO);
    }
    drop(file);
    println!("xiii-recomp {} starting {}", env!("CARGO_PKG_VERSION"), bundle.display());

    let alert_log = log.clone();
    crate::fatal::set_reporter(move |message| {
        eprintln!("xiii-recomp: the game stopped on an error: {message}");
        if std::env::var_os("XIII_NO_ALERT").is_some() {
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            let shown = Command::new(exe).arg(ALERT_COMMAND).arg(&alert_log).arg(message).stdin(Stdio::null()).spawn();
            if let Err(error) = shown {
                eprintln!("xiii-recomp: showing the error failed: {error}");
            }
        }
    });
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        crate::fatal::report(&format!("Internal error: {info}"));
    }));
    Ok(layout::game_dir(bundle))
}

/// The alert's text: the error, shortened if need be, and where the log is.
pub fn alert_text(message: &str, log: &Path) -> String {
    let message = message.trim();
    let shown = match message.char_indices().nth(ALERT_MESSAGE_LIMIT) {
        Some((cut, _)) => format!("{}…", &message[..cut]),
        None => message.to_string(),
    };
    format!("{shown}\n\nThe log of this session is at:\n{}", log.display())
}

/// Shows the fatal-error alert and waits for the player to dismiss it;
/// "Show Log" reveals the log in the Finder.
pub fn show_alert(log: &Path, message: &str) -> Result<()> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAlert, NSAlertSecondButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSString, NSURL};

    let mtm = MainThreadMarker::new().context("the alert must be shown from the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    // `activate` needs macOS 14; the bundle runs on 13.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Critical);
    alert.setMessageText(&NSString::from_str("XIII stopped because of an error"));
    alert.setInformativeText(&NSString::from_str(&alert_text(message, log)));
    alert.addButtonWithTitle(&NSString::from_str("OK"));
    alert.addButtonWithTitle(&NSString::from_str("Show Log"));
    let response = alert.runModal();
    eprintln!("xiii-recomp: error alert closed (response {response})");
    if response == NSAlertSecondButtonReturn {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&log.to_string_lossy()));
        NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_start_without_a_command_runs_the_bundled_game() {
        assert_eq!(launch_options(&[]), Some(vec![]));
        assert_eq!(launch_options(&strings(&["-psn_0_12345"])), Some(vec![]));
        assert_eq!(
            launch_options(&strings(&["--exit-after", "20", "--data", "/tmp/d"])),
            Some(strings(&["--exit-after", "20", "--data", "/tmp/d"]))
        );
    }

    #[test]
    fn a_command_is_not_a_bundled_start() {
        assert_eq!(launch_options(&strings(&["run", "/games/xiii"])), None);
        assert_eq!(launch_options(&strings(&[ALERT_COMMAND, "/tmp/x.log", "boom"])), None);
    }

    #[test]
    fn alert_text_is_short_and_names_the_log() {
        let log = Path::new("/Users/someone/Library/Logs/xiii-recomp/XIII.log");
        let text = alert_text("  Failed to load Core.dll\n", log);
        assert_eq!(
            text,
            "Failed to load Core.dll\n\nThe log of this session is at:\n/Users/someone/Library/Logs/xiii-recomp/XIII.log"
        );
        let long = "é".repeat(2000);
        let text = alert_text(&long, log);
        assert!(text.starts_with(&"é".repeat(ALERT_MESSAGE_LIMIT)));
        assert!(text.contains("…\n\nThe log"));
    }
}
