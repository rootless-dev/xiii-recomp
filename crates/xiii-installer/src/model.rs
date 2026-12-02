//! What the installer window shows and how it reacts, without the window.
//!
//! The view turns clicks, drops and finished background work into
//! [`Event`]s; [`Model::update`] changes the screen and returns the
//! [`Effect`]s the view must carry out (dialogs, background work, opening
//! the game). Everything here runs without a window, so it is tested on
//! its own.

use std::path::PathBuf;

use xiii_game::layout;
use xiii_install::install::{InstallError, Stage};
use xiii_install::places::Installed;
use xiii_install::validate::{GameFolder, Problem};

/// A message for the user: what happened and what to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub detail: String,
}

impl Notice {
    pub fn new(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Notice { title: title.into(), detail: detail.into() }
    }
}

impl From<&Problem> for Notice {
    fn from(problem: &Problem) -> Self {
        Notice::new(problem.summary(), problem.advice())
    }
}

impl From<&InstallError> for Notice {
    fn from(error: &InstallError) -> Self {
        Notice::new(error.summary(), error.advice())
    }
}

/// Background work that builds a bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Install,
    Recompile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screen {
    /// No game installed: explanation and "Choose game folder…", with the
    /// reason the last folder was refused, if any.
    Welcome { notice: Option<Notice> },
    /// A folder is being checked.
    Checking { folder: PathBuf },
    /// A good folder: what was found and "Install".
    Ready { game: GameFolder },
    /// Building or refreshing the bundle.
    Working { job: Job, stage: Stage },
    /// The bundle is ready: "Open game" and "Show in Finder".
    Finished { bundle: PathBuf, job: Job },
    /// A game bundle exists: "Open game" and "Recompile game".
    Installed { app: Installed },
    /// Something failed: what and what to do, and a way back.
    Failed { notice: Notice },
}

impl Screen {
    /// The screen's name, for the log.
    pub fn name(&self) -> &'static str {
        match self {
            Screen::Welcome { .. } => "welcome",
            Screen::Checking { .. } => "checking",
            Screen::Ready { .. } => "ready",
            Screen::Working { .. } => "working",
            Screen::Finished { .. } => "finished",
            Screen::Installed { .. } => "installed",
            Screen::Failed { .. } => "failed",
        }
    }
}

/// What happened.
#[derive(Debug)]
pub enum Event {
    ChooseFolder,
    /// A folder was picked in the dialog or dropped on the window.
    FolderChosen(PathBuf),
    Inspected { folder: PathBuf, result: Result<GameFolder, Problem> },
    ChangeLocation,
    LocationChosen(PathBuf),
    Install,
    Progress(Stage),
    /// A job ended; on success with the bundle as it is now.
    JobFinished(Result<Installed, InstallError>),
    OpenGame,
    /// The system started the game, or says why it could not.
    GameOpened(Result<(), String>),
    ShowInFinder,
    Recompile,
    Uninstall,
    Uninstalled(Result<(), String>),
    Back,
}

/// What the view must do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    PickFolder,
    PickLocation,
    Inspect(PathBuf),
    Install { game: GameFolder, destination: PathBuf },
    Recompile(PathBuf),
    /// Open the game bundle through LaunchServices, bringing it to the
    /// front.
    Open(PathBuf),
    Reveal(PathBuf),
    Trash(PathBuf),
    /// The installer's work is done: quit once the game has taken the
    /// front, so that the installer never comes back in front of it.
    QuitWhenInBackground,
}

pub struct Model {
    pub screen: Screen,
    /// The folder a new bundle goes to.
    pub install_dir: PathBuf,
    /// The game bundle on disk, if any.
    pub installed: Option<Installed>,
    /// Set when the installed bundle lost its game files: the next install
    /// rebuilds it where it is.
    pub rebuild: Option<PathBuf>,
}

impl Model {
    pub fn new(installed: Option<Installed>, install_dir: PathBuf) -> Self {
        let screen = match &installed {
            Some(app) => Screen::Installed { app: app.clone() },
            None => Screen::Welcome { notice: None },
        };
        Model { screen, install_dir, installed, rebuild: None }
    }

    /// Where the next install puts the bundle.
    pub fn destination(&self) -> PathBuf {
        self.rebuild.clone().unwrap_or_else(|| self.install_dir.join(layout::BUNDLE_NAME))
    }

    /// Whether the user may pick another install location now.
    pub fn can_change_location(&self) -> bool {
        self.rebuild.is_none() && matches!(self.screen, Screen::Welcome { .. } | Screen::Ready { .. })
    }

    /// Whether a folder dropped on the window is taken.
    pub fn accepts_folders(&self) -> bool {
        matches!(self.screen, Screen::Welcome { .. } | Screen::Ready { .. })
    }

    /// The screen to return to when nothing is in progress.
    fn home(&self) -> Screen {
        match (&self.installed, &self.rebuild) {
            (Some(app), None) => Screen::Installed { app: app.clone() },
            _ => Screen::Welcome { notice: None },
        }
    }

    pub fn update(&mut self, event: Event) -> Vec<Effect> {
        let working = matches!(self.screen, Screen::Working { .. } | Screen::Checking { .. });
        match event {
            Event::Progress(stage) => {
                if let Screen::Working { stage: current, .. } = &mut self.screen {
                    *current = stage;
                }
                vec![]
            }
            Event::JobFinished(result) => self.finished(result),
            Event::Inspected { folder, result } => {
                if self.screen != (Screen::Checking { folder }) {
                    return vec![];
                }
                self.screen = match result {
                    Ok(game) => Screen::Ready { game },
                    Err(problem) => Screen::Welcome { notice: Some(Notice::from(&problem)) },
                };
                vec![]
            }
            Event::Uninstalled(result) => {
                match result {
                    Ok(()) => {
                        self.installed = None;
                        self.screen = Screen::Welcome {
                            notice: Some(Notice::new(
                                "XIII was moved to the Trash.",
                                "Your saved games are kept. To play again, choose the game folder.",
                            )),
                        };
                    }
                    Err(error) => {
                        self.screen = Screen::Failed {
                            notice: Notice::new(
                                format!("XIII could not be moved to the Trash ({error})."),
                                "Move it to the Trash in the Finder instead.",
                            ),
                        }
                    }
                }
                vec![]
            }
            Event::GameOpened(Ok(())) => vec![Effect::QuitWhenInBackground],
            Event::GameOpened(Err(reason)) => {
                self.screen = Screen::Failed {
                    notice: Notice::new(
                        format!("XIII could not be opened ({}).", reason.trim_end_matches('.')),
                        "Try opening it from the Finder. If it does not open there either, Recompile Game rebuilds it.",
                    ),
                };
                vec![]
            }
            _ if working => vec![],
            Event::ChooseFolder => vec![Effect::PickFolder],
            Event::FolderChosen(folder) if self.accepts_folders() => {
                self.screen = Screen::Checking { folder: folder.clone() };
                vec![Effect::Inspect(folder)]
            }
            Event::FolderChosen(_) => vec![],
            Event::ChangeLocation if self.can_change_location() => vec![Effect::PickLocation],
            Event::LocationChosen(dir) if self.can_change_location() => {
                // Picking the bundle itself means its folder.
                let is_bundle = dir.extension().is_some_and(|e| e.eq_ignore_ascii_case("app"));
                self.install_dir = match (is_bundle, dir.parent()) {
                    (true, Some(parent)) => parent.to_path_buf(),
                    _ => dir,
                };
                vec![]
            }
            Event::ChangeLocation | Event::LocationChosen(_) => vec![],
            Event::Install => match &self.screen {
                Screen::Ready { game } => {
                    let effect = Effect::Install { game: game.clone(), destination: self.destination() };
                    self.screen = Screen::Working { job: Job::Install, stage: Stage::Validating };
                    vec![effect]
                }
                _ => vec![],
            },
            Event::Recompile => match &self.screen {
                Screen::Installed { app } => {
                    let bundle = app.bundle.clone();
                    self.screen = Screen::Working { job: Job::Recompile, stage: Stage::Validating };
                    vec![Effect::Recompile(bundle)]
                }
                _ => vec![],
            },
            Event::OpenGame => self.bundle().map(Effect::Open).into_iter().collect(),
            Event::ShowInFinder => self.bundle().map(Effect::Reveal).into_iter().collect(),
            Event::Uninstall => match &self.screen {
                Screen::Installed { app } => vec![Effect::Trash(app.bundle.clone())],
                _ => vec![],
            },
            Event::Back => {
                self.screen = self.home();
                vec![]
            }
        }
    }

    /// The bundle the current screen is about.
    fn bundle(&self) -> Option<PathBuf> {
        match &self.screen {
            Screen::Finished { bundle, .. } => Some(bundle.clone()),
            Screen::Installed { app } => Some(app.bundle.clone()),
            _ => None,
        }
    }

    fn finished(&mut self, result: Result<Installed, InstallError>) -> Vec<Effect> {
        let Screen::Working { job, .. } = self.screen else { return vec![] };
        match result {
            Ok(app) => {
                self.rebuild = None;
                self.screen = Screen::Finished { bundle: app.bundle.clone(), job };
                self.installed = Some(app);
            }
            Err(InstallError::NeedsGameFolder(problem)) => {
                self.rebuild = self.installed.as_ref().map(|app| app.bundle.clone());
                self.screen = Screen::Welcome {
                    notice: Some(Notice::new(
                        format!(
                            "The game files inside the installed app are missing or damaged ({})",
                            problem.summary().trim_end_matches('.')
                        ) + ".",
                        "Choose the game folder to rebuild the app.",
                    )),
                };
            }
            Err(error) => self.screen = Screen::Failed { notice: Notice::from(&error) },
        }
        vec![]
    }
}

/// "2.4 GB", "512 MB", "12 KB": a size in decimal units, as the Finder shows it.
pub fn format_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} bytes"),
        _ if value < 10.0 => format!("{value:.1} {}", UNITS[unit]),
        _ => format!("{value:.0} {}", UNITS[unit]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use xiii_install::selection::CopyPlan;

    fn game(root: &str) -> GameFolder {
        GameFolder {
            root: PathBuf::from(root),
            system: PathBuf::from(root).join("system"),
            exe: PathBuf::from(root).join("system/XIII.exe"),
            edition: "GOG edition".into(),
            plan: CopyPlan { dirs: vec![], files: vec![], bytes: 2_500_000_000 },
        }
    }

    fn installed(bundle: &str) -> Installed {
        Installed {
            bundle: PathBuf::from(bundle),
            version: Some("0.1.0".into()),
            edition: Some("GOG edition".into()),
            game: Ok(game(&format!("{bundle}/Contents/Resources/game"))),
        }
    }

    fn fresh() -> Model {
        Model::new(None, PathBuf::from("/Applications"))
    }

    #[test]
    fn without_an_install_the_welcome_screen_shows() {
        let model = fresh();
        assert_eq!(model.screen, Screen::Welcome { notice: None });
        assert_eq!(model.destination(), Path::new("/Applications/XIII.app"));
    }

    #[test]
    fn with_an_install_its_screen_shows() {
        let model = Model::new(Some(installed("/Applications/XIII.app")), PathBuf::from("/Applications"));
        assert!(matches!(model.screen, Screen::Installed { .. }));
    }

    #[test]
    fn choosing_a_good_folder_leads_to_install() {
        let mut model = fresh();
        assert_eq!(model.update(Event::ChooseFolder), vec![Effect::PickFolder]);
        let folder = PathBuf::from("/Games/XIII");
        assert_eq!(model.update(Event::FolderChosen(folder.clone())), vec![Effect::Inspect(folder.clone())]);
        assert_eq!(model.screen, Screen::Checking { folder: folder.clone() });
        assert!(!model.accepts_folders(), "no second folder while checking");
        model.update(Event::Inspected { folder, result: Ok(game("/Games/XIII")) });
        assert_eq!(model.screen, Screen::Ready { game: game("/Games/XIII") });

        let effects = model.update(Event::Install);
        assert_eq!(
            effects,
            vec![Effect::Install { game: game("/Games/XIII"), destination: PathBuf::from("/Applications/XIII.app") }]
        );
        assert_eq!(model.screen, Screen::Working { job: Job::Install, stage: Stage::Validating });

        // Nothing else starts while the job runs.
        assert!(model.update(Event::ChooseFolder).is_empty());
        assert!(model.update(Event::Install).is_empty());
        model.update(Event::Progress(Stage::Copying { done: 1, total: 2 }));
        assert_eq!(model.screen, Screen::Working { job: Job::Install, stage: Stage::Copying { done: 1, total: 2 } });

        model.update(Event::JobFinished(Ok(installed("/Applications/XIII.app"))));
        assert_eq!(model.screen, Screen::Finished { bundle: PathBuf::from("/Applications/XIII.app"), job: Job::Install });
        assert_eq!(model.update(Event::OpenGame), vec![Effect::Open(PathBuf::from("/Applications/XIII.app"))]);
        assert_eq!(model.update(Event::ShowInFinder), vec![Effect::Reveal(PathBuf::from("/Applications/XIII.app"))]);
        model.update(Event::Back);
        assert!(matches!(model.screen, Screen::Installed { .. }));
    }

    #[test]
    fn a_refused_folder_explains_why_on_the_welcome_screen() {
        let mut model = fresh();
        let folder = PathBuf::from("/Retail");
        model.update(Event::FolderChosen(folder.clone()));
        model.update(Event::Inspected { folder, result: Err(Problem::CopyProtected) });
        let Screen::Welcome { notice: Some(notice) } = &model.screen else { panic!("{:?}", model.screen) };
        assert_eq!(notice.title, "This copy of XIII uses a disc copy protection that this tool does not support.");
        assert_eq!(notice.detail, "Use a DRM-free edition of the game.");
        // Another folder may be chosen right away.
        assert_eq!(model.update(Event::ChooseFolder), vec![Effect::PickFolder]);
    }

    #[test]
    fn a_stale_inspection_is_ignored() {
        let mut model = fresh();
        model.update(Event::FolderChosen(PathBuf::from("/B")));
        model.update(Event::Inspected { folder: PathBuf::from("/A"), result: Ok(game("/A")) });
        assert_eq!(model.screen, Screen::Checking { folder: PathBuf::from("/B") });
    }

    #[test]
    fn a_folder_dropped_on_the_ready_screen_replaces_the_choice() {
        let mut model = fresh();
        model.update(Event::FolderChosen(PathBuf::from("/A")));
        model.update(Event::Inspected { folder: PathBuf::from("/A"), result: Ok(game("/A")) });
        assert_eq!(model.update(Event::FolderChosen(PathBuf::from("/B"))), vec![Effect::Inspect(PathBuf::from("/B"))]);
    }

    #[test]
    fn the_install_location_can_be_changed_before_installing() {
        let mut model = fresh();
        assert_eq!(model.update(Event::ChangeLocation), vec![Effect::PickLocation]);
        model.update(Event::LocationChosen(PathBuf::from("/Users/me/Games")));
        assert_eq!(model.destination(), Path::new("/Users/me/Games/XIII.app"));
        model.update(Event::LocationChosen(PathBuf::from("/Volumes/Big/XIII.app")));
        assert_eq!(model.destination(), Path::new("/Volumes/Big/XIII.app"));
    }

    #[test]
    fn the_installed_screen_offers_open_recompile_and_uninstall() {
        let bundle = PathBuf::from("/Applications/XIII.app");
        let mut model = Model::new(Some(installed("/Applications/XIII.app")), PathBuf::from("/Applications"));
        assert_eq!(model.update(Event::OpenGame), vec![Effect::Open(bundle.clone())]);
        assert!(model.update(Event::ChangeLocation).is_empty());
        assert_eq!(model.update(Event::Uninstall), vec![Effect::Trash(bundle.clone())]);
        assert_eq!(model.update(Event::Recompile), vec![Effect::Recompile(bundle.clone())]);
        assert_eq!(model.screen, Screen::Working { job: Job::Recompile, stage: Stage::Validating });
        model.update(Event::JobFinished(Ok(installed("/Applications/XIII.app"))));
        assert_eq!(model.screen, Screen::Finished { bundle, job: Job::Recompile });
    }

    #[test]
    fn once_the_game_opens_the_installer_leaves_it_the_front() {
        let bundle = PathBuf::from("/Applications/XIII.app");
        let mut model = Model::new(Some(installed("/Applications/XIII.app")), PathBuf::from("/Applications"));
        assert_eq!(model.update(Event::OpenGame), vec![Effect::Open(bundle)]);
        // The installer stays where it is until the system answers.
        assert!(matches!(model.screen, Screen::Installed { .. }));
        assert_eq!(model.update(Event::GameOpened(Ok(()))), vec![Effect::QuitWhenInBackground]);
    }

    #[test]
    fn a_game_that_does_not_open_says_why_and_the_installer_stays() {
        let mut model = Model::new(Some(installed("/Applications/XIII.app")), PathBuf::from("/Applications"));
        model.update(Event::OpenGame);
        assert!(model.update(Event::GameOpened(Err("The application is damaged.".into()))).is_empty());
        let Screen::Failed { notice } = &model.screen else { panic!("{:?}", model.screen) };
        assert_eq!(notice.title, "XIII could not be opened (The application is damaged).");
        model.update(Event::Back);
        assert!(matches!(model.screen, Screen::Installed { .. }));
    }

    #[test]
    fn recompile_without_game_files_asks_for_the_folder_and_rebuilds_in_place() {
        let mut model = Model::new(Some(installed("/Games/XIII.app")), PathBuf::from("/Applications"));
        model.update(Event::Recompile);
        model.update(Event::JobFinished(Err(InstallError::NeedsGameFolder(Problem::NotAGameFolder))));
        let Screen::Welcome { notice: Some(notice) } = &model.screen else { panic!("{:?}", model.screen) };
        assert!(notice.title.starts_with("The game files inside the installed app are missing"), "{notice:?}");
        assert_eq!(model.destination(), Path::new("/Games/XIII.app"));
        assert!(!model.can_change_location());

        model.update(Event::FolderChosen(PathBuf::from("/G")));
        model.update(Event::Inspected { folder: PathBuf::from("/G"), result: Ok(game("/G")) });
        assert_eq!(
            model.update(Event::Install),
            vec![Effect::Install { game: game("/G"), destination: PathBuf::from("/Games/XIII.app") }]
        );
        model.update(Event::JobFinished(Ok(installed("/Games/XIII.app"))));
        assert_eq!(model.rebuild, None);
    }

    #[test]
    fn a_failed_job_explains_and_goes_back() {
        let mut model = fresh();
        model.update(Event::FolderChosen(PathBuf::from("/A")));
        model.update(Event::Inspected { folder: PathBuf::from("/A"), result: Ok(game("/A")) });
        model.update(Event::Install);
        model.update(Event::JobFinished(Err(InstallError::Occupied(PathBuf::from("/Applications/XIII.app")))));
        let Screen::Failed { notice } = &model.screen else { panic!("{:?}", model.screen) };
        assert_eq!(notice.title, "There is already a different app at /Applications/XIII.app.");
        model.update(Event::Back);
        assert_eq!(model.screen, Screen::Welcome { notice: None });
    }

    #[test]
    fn uninstalling_returns_to_the_welcome_screen() {
        let mut model = Model::new(Some(installed("/Applications/XIII.app")), PathBuf::from("/Applications"));
        model.update(Event::Uninstall);
        model.update(Event::Uninstalled(Ok(())));
        assert!(model.installed.is_none());
        let Screen::Welcome { notice: Some(notice) } = &model.screen else { panic!("{:?}", model.screen) };
        assert!(notice.detail.contains("saved games are kept"));

        let mut model = Model::new(Some(installed("/Applications/XIII.app")), PathBuf::from("/Applications"));
        model.update(Event::Uninstalled(Err("denied".into())));
        assert!(matches!(model.screen, Screen::Failed { .. }));
        assert!(model.installed.is_some());
    }

    #[test]
    fn sizes_read_like_the_finder() {
        assert_eq!(format_size(512), "512 bytes");
        assert_eq!(format_size(12_300), "12 KB");
        assert_eq!(format_size(2_480_000_000), "2.5 GB");
        assert_eq!(format_size(52_000_000), "52 MB");
    }
}
