//! The installer window: draws the [`Model`]'s screen and carries out its
//! effects (dialogs, background work, opening the game).

use std::path::{Path, PathBuf};

use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use gpui::{
    AnyElement, ClickEvent, Context, ExternalPaths, FontWeight, Hsla, PathPromptOptions, PromptLevel, Rgba,
    SharedString, Stateful, Subscription, Window, WindowAppearance, div, prelude::*, px, relative, rgb,
};
use xiii_install::install::{self, InstallError, Stage};
use xiii_install::places::{self, Installed, Places};
use xiii_install::validate;

use crate::launch;
use crate::model::{Effect, Event, Job, Model, Notice, Screen, format_size};

/// Colours for one appearance.
#[derive(Clone, Copy)]
struct Theme {
    background: Rgba,
    surface: Rgba,
    text: Rgba,
    muted: Rgba,
    border: Rgba,
    accent: Rgba,
    accent_hover: Rgba,
    on_accent: Rgba,
    button: Rgba,
    button_hover: Rgba,
    warning_bg: Rgba,
    warning_border: Rgba,
    error_bg: Rgba,
    error_border: Rgba,
    success: Rgba,
    drop_highlight: Rgba,
}

impl Theme {
    fn for_appearance(appearance: WindowAppearance) -> Theme {
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Theme {
                background: rgb(0x1e1e20),
                surface: rgb(0x2a2a2d),
                text: rgb(0xf2f2f4),
                muted: rgb(0xa4a4aa),
                border: rgb(0x3d3d42),
                accent: rgb(0xc8392f),
                accent_hover: rgb(0xd94b41),
                on_accent: rgb(0xffffff),
                button: rgb(0x3a3a3f),
                button_hover: rgb(0x47474d),
                warning_bg: rgb(0x3a2f1b),
                warning_border: rgb(0x8a6a2e),
                error_bg: rgb(0x3d2020),
                error_border: rgb(0x9a4040),
                success: rgb(0x5cc46b),
                drop_highlight: rgb(0x33333a),
            },
            WindowAppearance::Light | WindowAppearance::VibrantLight => Theme {
                background: rgb(0xf4f4f6),
                surface: rgb(0xffffff),
                text: rgb(0x1d1d1f),
                muted: rgb(0x6b6b72),
                border: rgb(0xd4d4da),
                accent: rgb(0xb02a22),
                accent_hover: rgb(0x9a231c),
                on_accent: rgb(0xffffff),
                button: rgb(0xe6e6ea),
                button_hover: rgb(0xd9d9df),
                warning_bg: rgb(0xfff5e3),
                warning_border: rgb(0xe8b45a),
                error_bg: rgb(0xfdecea),
                error_border: rgb(0xe08080),
                success: rgb(0x1e8e3e),
                drop_highlight: rgb(0xeaeaf0),
            },
        }
    }
}

pub struct InstallerView {
    model: Model,
    places: Places,
    /// The runtime to put into game bundles, if the installer has one.
    runtime: Option<PathBuf>,
    /// The window is the key window of the active application.
    in_front: bool,
    /// The game was opened: quit as soon as the installer is not in front.
    quit_when_in_background: bool,
    _appearance: Subscription,
    _activation: Subscription,
}

impl InstallerView {
    pub fn new(places: Places, runtime: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let installed = places.find_installed();
        let model = Model::new(installed, places.default_install_dir());
        let appearance = cx.observe_window_appearance(window, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.in_front = window.is_window_active();
            if !this.in_front && this.quit_when_in_background {
                say!("xiii-installer: the game is in front; quitting");
                cx.quit();
            }
        });
        InstallerView {
            model,
            places,
            runtime,
            in_front: window.is_window_active(),
            quit_when_in_background: false,
            _appearance: appearance,
            _activation: activation,
        }
    }

    fn dispatch(&mut self, event: Event, cx: &mut Context<Self>) {
        let before = self.model.screen.name();
        for effect in self.model.update(event) {
            self.carry_out(effect, cx);
        }
        let after = self.model.screen.name();
        if after != before {
            say!("xiii-installer: {after} screen");
        }
        cx.notify();
    }

    /// Takes `folder` as if the user had chosen it.
    pub fn choose_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.dispatch(Event::FolderChosen(folder), cx);
    }

    /// Opens a game bundle the way "Open Game" does.
    pub fn open_game(&mut self, bundle: PathBuf, cx: &mut Context<Self>) {
        self.carry_out(Effect::Open(bundle), cx);
    }

    /// A click handler that dispatches `event`.
    fn on(
        &self,
        event: impl Fn() -> Event + 'static,
        cx: &mut Context<Self>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
        cx.listener(move |this, _: &ClickEvent, _, cx| this.dispatch(event(), cx))
    }

    fn carry_out(&mut self, effect: Effect, cx: &mut Context<Self>) {
        match effect {
            Effect::PickFolder => self.pick_directory("Choose", Event::FolderChosen, cx),
            Effect::PickLocation => self.pick_directory("Install Here", Event::LocationChosen, cx),
            Effect::Inspect(folder) => {
                let check = folder.clone();
                let task = cx.background_executor().spawn(async move { validate::inspect(&check) });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |view, cx| view.dispatch(Event::Inspected { folder, result }, cx)).ok();
                })
                .detach();
            }
            Effect::Install { game, destination } => {
                let runtime = self.runtime.clone();
                self.run_job(cx, move |progress| {
                    let runtime = runtime.ok_or_else(|| InstallError::MissingRuntime(expected_runtime()))?;
                    install::install_validated(&game, &destination, &runtime, progress)
                });
            }
            Effect::Recompile(bundle) => {
                let runtime = self.runtime.clone();
                self.run_job(cx, move |progress| {
                    let runtime = runtime.ok_or_else(|| InstallError::MissingRuntime(expected_runtime()))?;
                    install::recompile(&bundle, &runtime, progress)
                });
            }
            Effect::Open(bundle) => {
                say!("xiii-installer: opening {}", bundle.display());
                let (sender, answer) = oneshot::channel();
                launch::open_app(&bundle, move |result| {
                    let _ = sender.send(result);
                });
                cx.spawn(async move |this, cx| {
                    let result = answer.await.unwrap_or_else(|_| Err("no answer from the system".into()));
                    if let Err(reason) = &result {
                        say!(err: "xiii-installer: opening the game failed: {reason}");
                    }
                    this.update(cx, |view, cx| view.dispatch(Event::GameOpened(result), cx)).ok();
                })
                .detach();
            }
            Effect::QuitWhenInBackground => {
                if self.in_front {
                    say!("xiii-installer: the game is open; quitting once it is in front");
                    self.quit_when_in_background = true;
                } else {
                    say!("xiii-installer: the game is open and in front; quitting");
                    cx.quit();
                }
            }
            Effect::Reveal(bundle) => cx.reveal_path(&bundle),
            Effect::Trash(bundle) => {
                let task = cx.background_executor().spawn(async move {
                    install::move_to_trash(&bundle).map(|_| ()).map_err(|e| format!("{e:#}"))
                });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |view, cx| view.dispatch(Event::Uninstalled(result), cx)).ok();
                })
                .detach();
            }
        }
    }

    fn pick_directory(&self, prompt: &'static str, event: fn(PathBuf) -> Event, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |view, cx| view.dispatch(event(path), cx)).ok();
            }
        })
        .detach();
    }

    /// Runs an install or recompile on its own thread, feeding its progress
    /// and result back as events.
    fn run_job(
        &self,
        cx: &mut Context<Self>,
        job: impl FnOnce(&mut dyn FnMut(Stage)) -> Result<install::Outcome, InstallError> + Send + 'static,
    ) {
        let (sender, mut events) = mpsc::unbounded::<Event>();
        let places = self.places.clone();
        std::thread::Builder::new()
            .name("install".into())
            .spawn(move || {
                let progress = sender.clone();
                let result = job(&mut |stage| {
                    let _ = progress.unbounded_send(Event::Progress(stage));
                });
                let result = result.map(|outcome| {
                    if let Err(error) = places.remember(&outcome.bundle) {
                        say!(err: "xiii-installer: remembering the install location: {error:#}");
                    }
                    places::describe(&outcome.bundle)
                });
                let _ = sender.unbounded_send(Event::JobFinished(result));
            })
            .expect("starting the install thread");
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |view, cx| view.dispatch(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn confirm_uninstall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "Move XIII to the Trash?",
            Some("Your saved games are kept. You can install the game again at any time."),
            &["Move to Trash", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |view, cx| view.dispatch(Event::Uninstall, cx)).ok();
            }
        })
        .detach();
    }
}

/// Where the runtime should have been.
fn expected_runtime() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(xiii_install::RUNTIME_NAME)))
        .unwrap_or_else(|| PathBuf::from(xiii_install::RUNTIME_NAME))
}

/// A path for display: the home folder as `~`, and the middle left out
/// when it is very long.
fn display_path(path: &Path) -> String {
    const LIMIT: usize = 64;
    let mut text = path.display().to_string();
    if let Some(home) = xiii_game::layout::home()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        text = format!("~/{}", rest.display());
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= LIMIT {
        return text;
    }
    let head: String = chars[..LIMIT / 2 - 1].iter().collect();
    let tail: String = chars[chars.len() - LIMIT / 2..].iter().collect();
    format!("{head}…{tail}")
}

fn button(id: &'static str, label: &'static str, primary: bool, theme: Theme) -> Stateful<gpui::Div> {
    let (bg, hover, fg) = if primary {
        (theme.accent, theme.accent_hover, theme.on_accent)
    } else {
        (theme.button, theme.button_hover, theme.text)
    };
    div()
        .id(id)
        .px_4()
        .py(px(7.))
        .rounded_md()
        .bg(bg)
        .text_color(fg)
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label)
}

fn link(id: &'static str, label: &'static str, theme: Theme) -> Stateful<gpui::Div> {
    div().id(id).text_sm().text_color(theme.accent).cursor_pointer().hover(|style| style.underline()).child(label)
}

fn notice_box(notice: &Notice, error: bool, theme: Theme) -> gpui::Div {
    let (bg, border) = if error { (theme.error_bg, theme.error_border) } else { (theme.warning_bg, theme.warning_border) };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(bg)
        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(notice.title.clone()))
        .child(div().text_sm().child(notice.detail.clone()))
}

fn detail_row(label: &'static str, value: String, theme: Theme) -> gpui::Div {
    div()
        .flex()
        .gap_3()
        .text_sm()
        .child(div().w(px(90.)).flex_shrink_0().text_color(theme.muted).child(label))
        .child(div().flex_1().min_w_0().child(value))
}

fn paragraph(text: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    div().text_sm().text_color(theme.muted).line_height(relative(1.4)).child(text.into())
}

fn heading(text: impl Into<SharedString>) -> gpui::Div {
    div().text_lg().font_weight(FontWeight::SEMIBOLD).child(text.into())
}

impl InstallerView {
    fn location_line(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let destination = display_path(&self.model.destination());
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_sm()
            .child(div().text_color(theme.muted).child("Installs to"))
            .child(div().min_w_0().child(destination))
            .when(self.model.can_change_location(), |row| {
                row.child(link("change-location", "Change…", theme).on_click(self.on(|| Event::ChangeLocation, cx)))
            })
    }

    fn welcome(&self, notice: Option<&Notice>, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let intro = if self.model.rebuild.is_some() {
            "Choose the folder the game is installed in, to put its files back into the app."
        } else {
            "This makes a Mac app out of your copy of XIII for Windows. Choose the folder the game \
             is installed in: the one with the System folder inside. The folder is left as it is, \
             and you can delete it once the app is made."
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading("Install XIII"))
            .child(paragraph(intro, theme))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .py_6()
                    .rounded_lg()
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .bg(theme.surface)
                    .child(button("choose-folder", "Choose Game Folder…", true, theme).on_click(self.on(|| Event::ChooseFolder, cx)))
                    .child(div().text_xs().text_color(theme.muted).child("or drop the game folder on this window")),
            )
            .children(notice.map(|n| notice_box(n, false, theme)))
            .child(self.location_line(theme, cx))
            .into_any_element()
    }

    fn ready(&self, game: &validate::GameFolder, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading("XIII is ready to install"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .child(detail_row("Folder", display_path(&game.root), theme))
                    .child(detail_row("Edition", game.edition.clone(), theme))
                    .child(detail_row("Size", format_size(game.size()), theme))
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .text_sm()
                            .child(div().w(px(90.)).flex_shrink_0().text_color(theme.muted).child("Check"))
                            .child(div().text_color(theme.success).child("✓ All the files the game needs are there")),
                    ),
            )
            .child(self.location_line(theme, cx))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(button("install", "Install", true, theme).on_click(self.on(|| Event::Install, cx)))
                    .child(button("other-folder", "Choose Another Folder…", false, theme).on_click(self.on(|| Event::ChooseFolder, cx))),
            )
            .into_any_element()
    }

    fn working(job: Job, stage: Stage, theme: Theme) -> AnyElement {
        let title = match job {
            Job::Install => "Installing XIII",
            Job::Recompile => "Recompiling XIII",
        };
        let steps: &[(&str, u8)] = &[
            ("Check the game files", 0),
            ("Copy the game files", 1),
            ("Write the app", 2),
            ("Sign the app", 3),
        ];
        let current = match stage {
            Stage::Validating => 0,
            Stage::Copying { .. } => 1,
            Stage::WritingBundle => 2,
            Stage::Signing => 3,
            Stage::Done => 4,
        };
        let detail = match stage {
            Stage::Copying { done, total } => format!("{} of {}", format_size(done), format_size(total)),
            _ => stage.label().to_string(),
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading(title))
            .child(
                div()
                    .w_full()
                    .h(px(8.))
                    .rounded_full()
                    .bg(theme.button)
                    .child(div().h_full().rounded_full().bg(theme.accent).w(relative(stage.fraction().clamp(0.0, 1.0)))),
            )
            .child(paragraph(detail, theme))
            .child(div().flex().flex_col().gap_1().children(steps.iter().filter(|(_, i)| job == Job::Install || *i != 1).map(
                |(label, index)| {
                    let (mark, color): (&str, Hsla) = if *index < current {
                        ("✓", theme.success.into())
                    } else if *index == current {
                        ("›", theme.text.into())
                    } else {
                        ("·", theme.muted.into())
                    };
                    div()
                        .flex()
                        .gap_2()
                        .text_sm()
                        .text_color(color)
                        .child(div().w(px(14.)).child(mark))
                        .child(*label)
                },
            )))
            .into_any_element()
    }

    fn finished(&self, bundle: &Path, job: Job, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let title = match job {
            Job::Install => "XIII is installed",
            Job::Recompile => "XIII was recompiled",
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading(title))
            .child(paragraph(
                format!(
                    "The game is at {}. Open it from there like any other app; your saved games are kept in \
                     ~/Library/Application Support/xiii-recomp.",
                    display_path(bundle)
                ),
                theme,
            ))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(button("open-game", "Open Game", true, theme).on_click(self.on(|| Event::OpenGame, cx)))
                    .child(button("show-in-finder", "Show in Finder", false, theme).on_click(self.on(|| Event::ShowInFinder, cx))),
            )
            .into_any_element()
    }

    fn installed(&self, app: &Installed, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let damaged = app.game.as_ref().err().map(|problem| {
            Notice::new(
                format!("The game files inside the app have a problem: {}", problem.summary()),
                "Recompile Game will ask for the game folder to put them back.",
            )
        });
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading("XIII is installed"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .child(detail_row("Location", display_path(&app.bundle), theme))
                    .children(app.edition.clone().map(|e| detail_row("Edition", e, theme)))
                    .children(app.version.clone().map(|v| detail_row("Made with", format!("XIII Recompiler {v}"), theme))),
            )
            .children(damaged.as_ref().map(|n| notice_box(n, false, theme)))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(button("open-game", "Open Game", true, theme).on_click(self.on(|| Event::OpenGame, cx)))
                    .child(button("recompile", "Recompile Game", false, theme).on_click(self.on(|| Event::Recompile, cx))),
            )
            .child(paragraph(
                "Recompile Game rebuilds the app with this version of the recompiler and keeps the game \
                 files it already holds.",
                theme,
            ))
            .child(
                div().flex().child(
                    link("uninstall", "Move to Trash…", theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.confirm_uninstall(window, cx))),
                ),
            )
            .into_any_element()
    }

    fn failed(&self, notice: &Notice, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading("Something went wrong"))
            .child(notice_box(notice, true, theme))
            .child(div().flex().child(button("back", "Back", false, theme).on_click(self.on(|| Event::Back, cx))))
            .into_any_element()
    }
}

impl Render for InstallerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::for_appearance(window.appearance());
        let body = match &self.model.screen {
            Screen::Welcome { notice } => self.welcome(notice.as_ref(), theme, cx),
            Screen::Checking { folder } => div()
                .flex()
                .flex_col()
                .gap_4()
                .child(heading("Checking the folder…"))
                .child(paragraph(display_path(folder), theme))
                .into_any_element(),
            Screen::Ready { game } => self.ready(game, theme, cx),
            Screen::Working { job, stage } => Self::working(*job, *stage, theme),
            Screen::Finished { bundle, job } => self.finished(bundle, *job, theme, cx),
            Screen::Installed { app } => self.installed(app, theme, cx),
            Screen::Failed { notice } => self.failed(notice, theme, cx),
        };
        div()
            .id("root")
            .size_full()
            .flex()
            .flex_col()
            .gap_5()
            .px_8()
            .py_6()
            .bg(theme.background)
            .text_color(theme.text)
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(theme.drop_highlight))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if this.model.accepts_folders()
                    && let Some(path) = paths.paths().first()
                {
                    this.dispatch(Event::FolderChosen(path.clone()), cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_2xl().font_weight(FontWeight::BOLD).child("XIII Recompiler"))
                    .child(div().text_sm().text_color(theme.muted).child("Play XIII natively on this Mac.")),
            )
            .child(div().h(px(1.)).w_full().bg(theme.border))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_paths_lose_their_middle() {
        let short = Path::new("/Applications/XIII.app");
        assert_eq!(display_path(short), "/Applications/XIII.app");
        let long = PathBuf::from(format!("/Volumes/Games/{}/XIII.app", "very-long-folder-name/".repeat(5)));
        let shown = display_path(&long);
        assert_eq!(shown.chars().count(), 64);
        assert!(shown.starts_with("/Volumes/Games/") && shown.ends_with("/XIII.app") && shown.contains('…'));
    }
}
