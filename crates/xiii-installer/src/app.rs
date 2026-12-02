//! Starts the installer: the application, its menu and its window.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use gpui::{
    App, Application, Bounds, KeyBinding, Menu, MenuItem, SystemMenuType, TitlebarOptions, WindowBounds,
    WindowOptions, actions, prelude::*, px, size,
};
use xiii_install::places::Places;

use crate::ui::InstallerView;

actions!(xiii_installer, [Quit]);

const USAGE: &str = "usage: xiii-installer [<game folder>] [--open <XIII.app>] [--exit-after <seconds>]";

/// Command-line options.
#[derive(Debug, Default, PartialEq)]
pub struct Options {
    /// A game folder to check at once, as if it had been chosen.
    pub folder: Option<PathBuf>,
    /// A game bundle to open at once, as "Open Game" does.
    pub open: Option<PathBuf>,
    /// Quit this long after the window opened (for unattended checks).
    pub exit_after: Option<Duration>,
}

pub fn parse_options(args: &[String]) -> Result<Options> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--exit-after" => {
                let seconds: f64 = iter.next().context("--exit-after needs a number of seconds")?.parse()?;
                options.exit_after = Some(Duration::try_from_secs_f64(seconds)?);
            }
            "--open" => options.open = Some(PathBuf::from(iter.next().context("--open needs a game bundle")?)),
            // Process serial numbers that older systems pass to apps.
            psn if psn.starts_with("-psn_") => {}
            other if other.starts_with('-') => bail!("unknown option {other}\n{USAGE}"),
            folder if options.folder.is_none() => options.folder = Some(PathBuf::from(folder)),
            _ => bail!("{USAGE}"),
        }
    }
    Ok(options)
}

pub fn run(options: Options) -> Result<()> {
    let places = Places::of_user().context("HOME is not set")?;
    let runtime = xiii_install::runtime_binary();
    Application::new().run(move |cx: &mut App| {
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        // The installer has one window: closing it quits, as Quit does.
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None), KeyBinding::new("cmd-w", Quit, None)]);
        cx.set_menus(vec![Menu {
            name: "XIII Recompiler".into(),
            items: vec![
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Quit XIII Recompiler", Quit),
            ],
        }]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(640.), px(520.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions { title: Some("XIII Recompiler".into()), ..Default::default() }),
                window_min_size: Some(size(px(560.), px(460.))),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| InstallerView::new(places, runtime, window, cx)),
        );
        let window = match opened {
            Ok(window) => window,
            Err(error) => {
                say!(err: "xiii-installer: opening the window failed: {error:#}");
                cx.quit();
                return;
            }
        };
        say!("xiii-installer: window open");
        cx.activate(true);
        if let Some(folder) = options.folder {
            window.update(cx, |view, _, cx| view.choose_folder(folder, cx)).ok();
        }
        if let Some(bundle) = options.open {
            window.update(cx, |view, _, cx| view.open_game(bundle, cx)).ok();
        }

        if let Some(delay) = options.exit_after {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(delay).await;
                say!("xiii-installer: quitting after {:.1} s (--exit-after)", delay.as_secs_f64());
                cx.update(|cx| cx.quit()).ok();
            })
            .detach();
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_parse() {
        assert_eq!(parse_options(&[]).unwrap(), Options::default());
        assert_eq!(
            parse_options(&strings(&["--exit-after", "2.5"])).unwrap().exit_after,
            Some(Duration::from_millis(2500))
        );
        assert_eq!(parse_options(&strings(&["-psn_0_42"])).unwrap(), Options::default());
        assert_eq!(parse_options(&strings(&["/Games/XIII"])).unwrap().folder, Some(PathBuf::from("/Games/XIII")));
        assert!(parse_options(&strings(&["--exit-after"])).is_err());
        assert!(parse_options(&strings(&["--bogus"])).is_err());
        assert!(parse_options(&strings(&["/a", "/b"])).is_err());
    }
}
