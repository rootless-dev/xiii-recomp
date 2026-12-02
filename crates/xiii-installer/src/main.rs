//! XIII Recompiler: the graphical installer that turns a Windows copy of
//! XIII into a macOS app.

mod app;
mod model;
mod ui;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match app::parse_options(&args).and_then(app::run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xiii-installer: {error:#}");
            ExitCode::FAILURE
        }
    }
}
