//! Opens the game the way the Finder and the Dock do: through
//! LaunchServices, asking for the game to become the active application.

use std::path::Path;
use std::sync::Mutex;

use block2::RcBlock;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSError, NSString, NSURL};

/// Asks LaunchServices to open the app bundle at `bundle` and bring it to
/// the front; `done` runs once it has started (or failed to), on a
/// background thread.
pub fn open_app(bundle: &Path, done: impl FnOnce(Result<(), String>) + Send + 'static) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&bundle.to_string_lossy()));
    let configuration = NSWorkspaceOpenConfiguration::configuration();
    configuration.setActivates(true);
    let done = Mutex::new(Some(done));
    let handler = RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
        let result = if app.is_null() {
            // SAFETY: LaunchServices passes a valid error when it passes no
            // application, or null.
            let reason = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
            Err(reason.unwrap_or_else(|| "the system did not say why".to_string()))
        } else {
            Ok(())
        };
        if let Some(done) = done.lock().unwrap().take() {
            done(result);
        }
    });
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
        &url,
        &configuration,
        Some(&handler),
    );
}
