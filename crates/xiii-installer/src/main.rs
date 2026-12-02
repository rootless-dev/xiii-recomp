//! XIII Recompiler: the graphical installer that turns a Windows copy of
//! XIII into a macOS app.

/// Writes a line to standard output, or to standard error with `err:`.
/// A line that cannot be written (a closed pipe) is dropped: `println!`
/// would panic, and a panic inside an AppKit callback, where most of the
/// installer runs, aborts the process.
macro_rules! say {
    (err: $($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

mod app;
mod launch;
mod model;
mod ui;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match app::parse_options(&args).and_then(app::run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say!(err: "xiii-installer: {error:#}");
            ExitCode::FAILURE
        }
    }
}
