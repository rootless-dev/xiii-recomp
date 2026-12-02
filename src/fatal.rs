//! Hands the error that ends the process to whoever installed a reporter.
//!
//! Every path that ends the game on an error reports it here before the
//! process exits. From a terminal nobody listens (the error is on stderr
//! already); a game started from its app bundle installs a reporter that
//! shows the error to the player.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

type Reporter = Box<dyn Fn(&str) + Send + Sync>;

static REPORTER: OnceLock<Reporter> = OnceLock::new();
static REPORTED: AtomicBool = AtomicBool::new(false);

/// Installs the reporter; only the first one counts.
pub fn set_reporter(reporter: impl Fn(&str) + Send + Sync + 'static) {
    let _ = REPORTER.set(Box::new(reporter));
}

/// Reports the error that ends the process. Only the first report reaches
/// the reporter: whatever fails after it is a consequence.
pub fn report(message: &str) {
    if let Some(reporter) = REPORTER.get()
        && !REPORTED.swap(true, Ordering::SeqCst)
    {
        reporter(message);
    }
}
