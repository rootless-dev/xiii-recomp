//! Where the game bundle goes, and where an existing one is found.
//!
//! A new bundle goes to `/Applications` when the user may write there, and
//! to `~/Applications` otherwise. An existing bundle is looked for in both
//! and at the location of the last install, which the installer remembers
//! in `installer.json` in the runtime's data directory.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use xiii_game::layout;

use crate::bundle;
use crate::validate::{self, GameFolder, Problem};

/// The directories the installer works with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Places {
    pub home: PathBuf,
    /// `/Applications`.
    pub system_applications: PathBuf,
    /// Where the installer keeps `installer.json`.
    pub config_dir: PathBuf,
}

/// What the installer remembers between runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// The bundle written by the last install.
    pub last_install: Option<PathBuf>,
}

/// A game bundle found on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub bundle: PathBuf,
    pub version: Option<String>,
    pub edition: Option<String>,
    /// The bundle's own copy of the game, checked.
    pub game: Result<GameFolder, Problem>,
}

impl Places {
    /// The places of the user running the installer.
    pub fn of_user() -> Option<Places> {
        let home = layout::home()?;
        Some(Places {
            config_dir: layout::data_dir(&home),
            system_applications: PathBuf::from("/Applications"),
            home,
        })
    }

    pub fn user_applications(&self) -> PathBuf {
        self.home.join("Applications")
    }

    /// The folder a new bundle goes to.
    pub fn default_install_dir(&self) -> PathBuf {
        if is_writable(&self.system_applications) {
            self.system_applications.clone()
        } else {
            self.user_applications()
        }
    }

    fn config_path(&self) -> PathBuf {
        self.config_dir.join("installer.json")
    }

    pub fn load_config(&self) -> Config {
        std::fs::read(self.config_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save_config(&self, config: &Config) -> Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        let path = self.config_path();
        std::fs::write(&path, serde_json::to_vec_pretty(config)?)
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Remembers `bundle` as the last install.
    pub fn remember(&self, bundle: &Path) -> Result<()> {
        self.save_config(&Config { last_install: Some(bundle.to_path_buf()) })
    }

    /// Where a game bundle may be, most likely first, without duplicates.
    pub fn candidates(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let last = self.load_config().last_install;
        for path in last.into_iter().chain([
            self.system_applications.join(layout::BUNDLE_NAME),
            self.user_applications().join(layout::BUNDLE_NAME),
        ]) {
            if !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }

    /// The first game bundle written by this installer among the candidates.
    pub fn find_installed(&self) -> Option<Installed> {
        self.candidates().into_iter().find(|b| bundle::is_game_bundle(b)).map(|b| describe(&b))
    }
}

/// Reads what an installed bundle says about itself and checks its game files.
pub fn describe(bundle: &Path) -> Installed {
    Installed {
        bundle: bundle.to_path_buf(),
        version: bundle::info_string(bundle, "CFBundleShortVersionString"),
        edition: bundle::info_string(bundle, bundle::EDITION_KEY),
        game: validate::inspect(&layout::game_dir(bundle)).and_then(|game| {
            // `inspect` accepts parents and children of a game folder; the
            // bundle's copy must be exactly where the runtime looks.
            if game.root == layout::game_dir(bundle) { Ok(game) } else { Err(Problem::NotAGameFolder) }
        }),
    }
}

/// Whether the current user may create entries in `dir`.
pub fn is_writable(dir: &Path) -> bool {
    let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else { return false };
    // SAFETY: `path` is a NUL-terminated string.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate::tests::{Fixture, fake_game, scratch};

    fn places(root: &Path) -> Places {
        let places = Places {
            home: root.join("home"),
            system_applications: root.join("Applications"),
            config_dir: root.join("home/Library/Application Support/xiii-recomp"),
        };
        std::fs::create_dir_all(&places.home).unwrap();
        places
    }

    fn game_bundle(at: &Path) {
        let binary = at.parent().unwrap().join("runtime-binary");
        std::fs::write(&binary, b"bin").unwrap();
        bundle::write_app(at, &bundle::game_info("GOG edition"), &binary, b"").unwrap();
        fake_game(&layout::game_dir(at), "system", None);
    }

    #[test]
    fn writable_applications_folder_is_preferred() {
        let root = scratch("places-writable");
        let _f = Fixture { root: root.clone() };
        let p = places(&root);
        std::fs::create_dir_all(&p.system_applications).unwrap();
        assert_eq!(p.default_install_dir(), p.system_applications);
        let mut perms = std::fs::metadata(&p.system_applications).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
        std::fs::set_permissions(&p.system_applications, perms).unwrap();
        assert_eq!(p.default_install_dir(), p.home.join("Applications"));
        let mut perms = std::fs::metadata(&p.system_applications).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&p.system_applications, perms).unwrap();
    }

    #[test]
    fn missing_applications_folder_falls_back_to_the_users() {
        let root = scratch("places-missing");
        let _f = Fixture { root: root.clone() };
        let p = places(&root);
        assert_eq!(p.default_install_dir(), p.home.join("Applications"));
    }

    #[test]
    fn config_round_trips_and_tolerates_garbage() {
        let root = scratch("places-config");
        let _f = Fixture { root: root.clone() };
        let p = places(&root);
        assert_eq!(p.load_config(), Config::default());
        p.remember(Path::new("/Games/XIII.app")).unwrap();
        assert_eq!(p.load_config().last_install.as_deref(), Some(Path::new("/Games/XIII.app")));
        std::fs::write(p.config_dir.join("installer.json"), b"{not json").unwrap();
        assert_eq!(p.load_config(), Config::default());
    }

    #[test]
    fn candidates_start_with_the_last_install() {
        let root = scratch("places-candidates");
        let _f = Fixture { root: root.clone() };
        let p = places(&root);
        assert_eq!(
            p.candidates(),
            vec![p.system_applications.join("XIII.app"), p.home.join("Applications/XIII.app")]
        );
        p.remember(&p.home.join("Applications/XIII.app")).unwrap();
        assert_eq!(p.candidates().len(), 2);
        p.remember(&root.join("Games/XIII.app")).unwrap();
        assert_eq!(p.candidates()[0], root.join("Games/XIII.app"));
        assert_eq!(p.candidates().len(), 3);
    }

    #[test]
    fn existing_install_is_found_only_when_it_is_ours() {
        let root = scratch("places-find");
        let _f = Fixture { root: root.clone() };
        let p = places(&root);
        assert_eq!(p.find_installed(), None);

        // Something else called XIII.app in /Applications is ignored.
        std::fs::create_dir_all(p.system_applications.join("XIII.app/Contents")).unwrap();
        assert_eq!(p.find_installed(), None);

        let elsewhere = root.join("Games/XIII.app");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        game_bundle(&elsewhere);
        assert_eq!(p.find_installed(), None, "not in a standard place and not remembered");
        p.remember(&elsewhere).unwrap();
        let found = p.find_installed().unwrap();
        assert_eq!(found.bundle, elsewhere);
        assert_eq!(found.edition.as_deref(), Some("GOG edition"));
        assert_eq!(found.version.as_deref(), Some(bundle::VERSION));
        assert!(found.game.is_ok());

        let user = p.home.join("Applications/XIII.app");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        game_bundle(&user);
        std::fs::remove_dir_all(&elsewhere).unwrap();
        assert_eq!(p.find_installed().unwrap().bundle, user);
    }

    #[test]
    fn bundle_without_its_game_files_is_reported() {
        let root = scratch("places-nogame");
        let _f = Fixture { root: root.clone() };
        let bundle_path = root.join("XIII.app");
        game_bundle(&bundle_path);
        std::fs::remove_dir_all(layout::game_dir(&bundle_path).join("Maps")).unwrap();
        assert_eq!(describe(&bundle_path).game, Err(Problem::MissingContent(vec!["Maps".into()])));
        std::fs::remove_dir_all(layout::game_dir(&bundle_path)).unwrap();
        assert!(describe(&bundle_path).game.is_err());
    }
}
