//! Recognises a game folder and checks that the runtime can play it.
//!
//! The user may pick the game folder itself, its `system` folder, a folder
//! with exactly one game in it, or an installed game bundle. The folder
//! must hold every module the runtime loads, the game's content folders,
//! and an `XIII.exe` that is a 32-bit Windows executable without the
//! retail release's disc copy protection.
//!
//! The protected executable is told apart by its imports: it talks to a
//! kernel driver (`DeviceIoControl`), raises its own privileges
//! (`AdjustTokenPrivileges`) and can shut Windows down (`ExitWindowsEx`),
//! none of which the game itself needs and none of which the DRM-free
//! executable imports.

use std::fmt;
use std::path::{Path, PathBuf};

use xiii_game::pe::Image;
use xiii_game::{GAME_MODULES, find_dir_nocase, find_file_nocase, layout};

use crate::selection::{self, CopyPlan};

/// Content folders the game cannot start without.
pub const CONTENT_DIRS: &[&str] = &["Maps", "Sounds", "StaticMeshes", "TexturesPC"];

/// Imports that only the copy-protected executable has.
const PROTECTION_IMPORTS: &[(&str, &str)] =
    &[("kernel32", "DeviceIoControl"), ("advapi32", "AdjustTokenPrivileges"), ("user32", "ExitWindowsEx")];

/// A game folder that passed every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameFolder {
    /// The folder that holds `system/`.
    pub root: PathBuf,
    pub system: PathBuf,
    pub exe: PathBuf,
    /// The store edition and engine build, for display.
    pub edition: String,
    /// What the bundle gets from the folder.
    pub plan: CopyPlan,
}

impl GameFolder {
    /// Bytes copied into the bundle.
    pub fn size(&self) -> u64 {
        self.plan.bytes
    }
}

/// Why a folder cannot be installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    NotAGameFolder,
    SeveralGames(Vec<PathBuf>),
    MissingModules(Vec<String>),
    MissingContent(Vec<String>),
    BadExecutable(String),
    CopyProtected,
    Unreadable(String),
}

impl Problem {
    /// What is wrong, in one sentence.
    pub fn summary(&self) -> String {
        match self {
            Problem::NotAGameFolder => "This folder does not contain XIII.".into(),
            Problem::SeveralGames(_) => "This folder contains more than one copy of XIII.".into(),
            Problem::MissingModules(names) => format!("Some of the game's files are missing: {}.", names.join(", ")),
            Problem::MissingContent(names) => {
                format!("The game folder is incomplete: the {} folders are missing.", names.join(", "))
            }
            Problem::BadExecutable(_) => "XIII.exe is damaged or is not the Windows version of the game.".into(),
            Problem::CopyProtected => {
                "This copy of XIII uses a disc copy protection that this tool does not support.".into()
            }
            Problem::Unreadable(error) => format!("The folder could not be read ({error})."),
        }
    }

    /// What the user can do about it.
    pub fn advice(&self) -> String {
        match self {
            Problem::NotAGameFolder => {
                "Choose the folder XIII is installed in: it holds a System folder with XIII.exe in it.".into()
            }
            Problem::SeveralGames(roots) => {
                let names: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
                format!("Choose one of them: {}.", names.join("; "))
            }
            Problem::MissingModules(_) | Problem::MissingContent(_) => {
                "Copy the complete game folder from a Windows installation or from your store, then choose it again."
                    .into()
            }
            Problem::BadExecutable(_) => "Choose a complete copy of the PC version of XIII.".into(),
            Problem::CopyProtected => "Use a DRM-free edition of the game.".into(),
            Problem::Unreadable(_) => {
                "Check that the folder is still there and that you are allowed to read it.".into()
            }
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.summary(), self.advice())
    }
}

impl std::error::Error for Problem {}

/// The game folder of `selected` and its `system` folder and `XIII.exe`,
/// if `selected` is a game folder.
fn game_at(selected: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
    let system = find_dir_nocase(selected, "system")?;
    let exe = find_file_nocase(&system, "XIII.exe").filter(|p| p.is_file())?;
    Some((selected.to_path_buf(), system, exe))
}

/// Finds the game folder the user meant by `selected`.
pub fn locate(selected: &Path) -> Result<(PathBuf, PathBuf, PathBuf), Problem> {
    let selected = if selected.is_file() { selected.parent().unwrap_or(selected) } else { selected };
    if !selected.is_dir() {
        return Err(Problem::Unreadable(format!("{} is not a folder", selected.display())));
    }
    if let Some(found) = game_at(selected) {
        return Ok(found);
    }
    let picked_system = selected.file_name().is_some_and(|n| n.eq_ignore_ascii_case("system"));
    if picked_system
        && let Some(parent) = selected.parent()
        && let Some(found) = game_at(parent)
    {
        return Ok(found);
    }
    if let Some(found) = game_at(&layout::game_dir(selected)) {
        return Ok(found);
    }
    let entries = std::fs::read_dir(selected).map_err(|e| Problem::Unreadable(e.to_string()))?;
    let mut children: Vec<(PathBuf, PathBuf, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| game_at(&e.path()))
        .collect();
    children.sort();
    match children.len() {
        0 => Err(Problem::NotAGameFolder),
        1 => Ok(children.remove(0)),
        _ => Err(Problem::SeveralGames(children.into_iter().map(|c| c.0).collect())),
    }
}

/// Checks the folder the user picked and lists what would be copied.
pub fn inspect(selected: &Path) -> Result<GameFolder, Problem> {
    let (root, system, exe) = locate(selected)?;
    let bytes = std::fs::read(&exe).map_err(|e| Problem::Unreadable(e.to_string()))?;
    let image = Image::parse("XIII.exe", &bytes).map_err(|e| Problem::BadExecutable(format!("{e:#}")))?;
    if image.is_dll {
        return Err(Problem::BadExecutable("XIII.exe is a DLL".into()));
    }
    if is_copy_protected(&image) {
        return Err(Problem::CopyProtected);
    }
    let missing: Vec<String> = GAME_MODULES
        .iter()
        .filter(|name| !find_file_nocase(&system, name).is_some_and(|p| p.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)))
        .map(|name| name.to_string())
        .collect();
    if !missing.is_empty() {
        return Err(Problem::MissingModules(missing));
    }
    let missing: Vec<String> =
        CONTENT_DIRS.iter().filter(|name| find_dir_nocase(&root, name).is_none()).map(|n| n.to_string()).collect();
    if !missing.is_empty() {
        return Err(Problem::MissingContent(missing));
    }
    let plan = selection::plan(&root).map_err(|e| Problem::Unreadable(e.to_string()))?;
    let edition = edition(&root, &system);
    Ok(GameFolder { root, system, exe, edition, plan })
}

/// Whether `exe` is the retail executable with the disc copy protection.
pub fn is_copy_protected(exe: &Image) -> bool {
    PROTECTION_IMPORTS.iter().any(|(dll, symbol)| exe.imports_symbol(dll, symbol))
}

/// The store edition (from the store's metadata next to the game) and the
/// engine's build date (from `Core.dll`), for display.
pub fn edition(root: &Path, system: &Path) -> String {
    let gog = std::fs::read_dir(root).into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        name.starts_with("goggame-") && name.ends_with(".info")
    });
    let built = find_file_nocase(system, "Core.dll").and_then(|p| std::fs::read(p).ok()).and_then(|b| build_date(&b));
    match (gog, built) {
        (true, Some(date)) => format!("GOG edition, engine built {date}"),
        (true, None) => "GOG edition".into(),
        (false, Some(date)) => format!("Engine built {date}"),
        (false, None) => "Unknown edition".into(),
    }
}

/// The first compiler build date (`__DATE__`, "Oct 27 2004") stored as a
/// string of its own in `bytes`.
pub fn build_date(bytes: &[u8]) -> Option<String> {
    const MONTHS: &[&[u8]] =
        &[b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov", b"Dec"];
    bytes.windows(13).find_map(|w| {
        let (date, ends) = (&w[1..12], w[0] == 0 && w[12] == 0);
        let shape = MONTHS.contains(&&date[..3])
            && date[3] == b' '
            && (date[4] == b' ' || date[4].is_ascii_digit())
            && date[5].is_ascii_digit()
            && date[6] == b' '
            && date[7..].iter().all(u8::is_ascii_digit);
        (ends && shape).then(|| String::from_utf8_lossy(date).replace("  ", " "))
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use xiii_game::pe_builder::PeBuilder;

    pub(crate) struct Fixture {
        pub root: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xiii-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A game folder with every module (a DRM-free `XIII.exe` unless
    /// `exe` says otherwise) and content folder.
    pub(crate) fn fake_game(root: &Path, system_name: &str, exe: Option<Vec<u8>>) {
        let system = root.join(system_name);
        std::fs::create_dir_all(&system).unwrap();
        for module in GAME_MODULES {
            std::fs::write(system.join(module), b"module").unwrap();
        }
        let exe = exe.unwrap_or_else(|| PeBuilder::new().import("KERNEL32.dll", &["CreateFileA"]).build());
        std::fs::write(system.join("XIII.exe"), exe).unwrap();
        let mut core = b"module\0".to_vec();
        core.extend_from_slice(b"Oct 27 2004\0");
        std::fs::write(system.join("Core.dll"), core).unwrap();
        for dir in CONTENT_DIRS {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("content.bin"), [1u8; 100]).unwrap();
        }
        std::fs::create_dir_all(root.join("Save")).unwrap();
        std::fs::write(root.join("unins000.exe"), b"uninstaller").unwrap();
    }

    pub(crate) fn protected_exe() -> Vec<u8> {
        PeBuilder::new()
            .import("KERNEL32.dll", &["CreateFileA", "DeviceIoControl", "CreateFileMappingA"])
            .import("ADVAPI32.dll", &["AdjustTokenPrivileges"])
            .build()
    }

    #[test]
    fn good_folder_is_accepted() {
        let root = scratch("good");
        let _f = Fixture { root: root.clone() };
        fake_game(&root, "system", None);
        let game = inspect(&root).unwrap();
        assert_eq!(game.root, root);
        assert_eq!(game.system, root.join("system"));
        assert_eq!(game.edition, "Engine built Oct 27 2004");
        // Content plus modules, without the uninstaller.
        assert!(game.plan.files.iter().all(|(f, _)| !f.ends_with("unins000.exe")));
        assert!(game.size() >= 400);
    }

    #[test]
    fn system_folder_spelled_in_any_case_is_found() {
        for name in ["System", "SYSTEM", "system"] {
            let root = scratch(&format!("case-{name}"));
            let _f = Fixture { root: root.clone() };
            fake_game(&root, name, None);
            let game = inspect(&root).unwrap();
            assert_eq!(game.system.file_name().unwrap(), name);
        }
    }

    #[test]
    fn picking_the_system_folder_or_a_parent_finds_the_game() {
        let parent = scratch("parent");
        let _f = Fixture { root: parent.clone() };
        let root = parent.join("XIII");
        fake_game(&root, "System", None);
        std::fs::create_dir_all(parent.join("Other Game")).unwrap();
        assert_eq!(inspect(&root.join("System")).unwrap().root, root);
        assert_eq!(inspect(&parent).unwrap().root, root);
        assert_eq!(inspect(&root.join("System/XIII.exe")).unwrap().root, root);
    }

    #[test]
    fn an_installed_bundle_is_a_game_folder() {
        let dir = scratch("bundle-source");
        let _f = Fixture { root: dir.clone() };
        let bundle = dir.join("XIII.app");
        fake_game(&layout::game_dir(&bundle), "system", None);
        assert_eq!(inspect(&bundle).unwrap().root, layout::game_dir(&bundle));
    }

    #[test]
    fn two_games_below_the_folder_are_ambiguous() {
        let parent = scratch("two");
        let _f = Fixture { root: parent.clone() };
        fake_game(&parent.join("A"), "system", None);
        fake_game(&parent.join("B"), "system", None);
        assert_eq!(inspect(&parent), Err(Problem::SeveralGames(vec![parent.join("A"), parent.join("B")])));
    }

    #[test]
    fn wrong_folder_is_rejected() {
        let root = scratch("wrong");
        let _f = Fixture { root: root.clone() };
        std::fs::create_dir_all(root.join("Documents")).unwrap();
        assert_eq!(inspect(&root), Err(Problem::NotAGameFolder));
        assert!(matches!(inspect(&root.join("missing")), Err(Problem::Unreadable(_))));
    }

    #[test]
    fn protected_executable_is_refused() {
        let root = scratch("protected");
        let _f = Fixture { root: root.clone() };
        fake_game(&root, "system", Some(protected_exe()));
        let problem = inspect(&root).unwrap_err();
        assert_eq!(problem, Problem::CopyProtected);
        assert_eq!(
            problem.to_string(),
            "This copy of XIII uses a disc copy protection that this tool does not support. \
             Use a DRM-free edition of the game."
        );
    }

    #[test]
    fn any_one_protection_import_marks_the_executable() {
        for (dll, symbol) in PROTECTION_IMPORTS {
            let exe = PeBuilder::new().import(&format!("{}.dll", dll.to_uppercase()), &[symbol]).build();
            assert!(is_copy_protected(&Image::parse("XIII.exe", &exe).unwrap()), "{symbol}");
        }
        let clean = PeBuilder::new().import("KERNEL32.dll", &["CreateFileA", "ReadFile"]).build();
        assert!(!is_copy_protected(&Image::parse("XIII.exe", &clean).unwrap()));
    }

    #[test]
    fn missing_modules_are_named() {
        let root = scratch("modules");
        let _f = Fixture { root: root.clone() };
        fake_game(&root, "system", None);
        std::fs::remove_file(root.join("system/Engine.dll")).unwrap();
        std::fs::write(root.join("system/binkw32.dll"), b"").unwrap();
        assert_eq!(
            inspect(&root),
            Err(Problem::MissingModules(vec!["Engine.dll".into(), "binkw32.dll".into()]))
        );
    }

    #[test]
    fn missing_content_is_named() {
        let root = scratch("content");
        let _f = Fixture { root: root.clone() };
        fake_game(&root, "system", None);
        std::fs::remove_dir_all(root.join("Maps")).unwrap();
        assert_eq!(inspect(&root), Err(Problem::MissingContent(vec!["Maps".into()])));
    }

    #[test]
    fn non_executable_is_refused() {
        let root = scratch("badexe");
        let _f = Fixture { root: root.clone() };
        fake_game(&root, "system", Some(b"MZ not really".to_vec()));
        assert!(matches!(inspect(&root), Err(Problem::BadExecutable(_))));
        fake_game(&root, "system", Some(PeBuilder::new().dll().build()));
        assert!(matches!(inspect(&root), Err(Problem::BadExecutable(_))));
    }

    #[test]
    fn gog_metadata_names_the_edition() {
        let root = scratch("gog");
        let _f = Fixture { root: root.clone() };
        fake_game(&root, "system", None);
        std::fs::write(root.join("goggame-1207658920.info"), "{}").unwrap();
        assert_eq!(inspect(&root).unwrap().edition, "GOG edition, engine built Oct 27 2004");
    }

    #[test]
    fn build_dates_are_found_between_nul_bytes() {
        assert_eq!(build_date(b"xx\0Oct 21 2003\0yy").as_deref(), Some("Oct 21 2003"));
        assert_eq!(build_date(b"\0Jan  5 2004\0").as_deref(), Some("Jan 5 2004"));
        assert_eq!(build_date(b"\0Foo 21 2003\0"), None);
        assert_eq!(build_date(b"Oct 21 2003"), None);
    }

    #[test]
    fn every_problem_says_what_to_do() {
        let problems = [
            Problem::NotAGameFolder,
            Problem::SeveralGames(vec![PathBuf::from("/a"), PathBuf::from("/b")]),
            Problem::MissingModules(vec!["Core.dll".into()]),
            Problem::MissingContent(vec!["Maps".into()]),
            Problem::BadExecutable("x".into()),
            Problem::CopyProtected,
            Problem::Unreadable("denied".into()),
        ];
        for problem in problems {
            assert!(problem.summary().ends_with('.'), "{problem:?}");
            assert!(problem.advice().ends_with('.'), "{problem:?}");
        }
    }

    /// The real executables: `XIII_GAME_DIR` (the retail disc's copy, with
    /// the protection) and `XIII_DRM_FREE_GAME_DIR` (a DRM-free edition).
    #[test]
    fn real_game_folders() {
        if let Some(dir) = std::env::var_os("XIII_GAME_DIR") {
            let exe = locate(Path::new(&dir)).unwrap().2;
            let image = Image::parse("XIII.exe", &std::fs::read(exe).unwrap()).unwrap();
            eprintln!("XIII_GAME_DIR: copy-protected executable: {}", is_copy_protected(&image));
            if is_copy_protected(&image) {
                assert_eq!(inspect(Path::new(&dir)), Err(Problem::CopyProtected));
            }
        } else {
            eprintln!("XIII_GAME_DIR not set, skipping");
        }
        if let Some(dir) = std::env::var_os("XIII_DRM_FREE_GAME_DIR") {
            let game = inspect(Path::new(&dir)).unwrap();
            assert!(game.size() > 1 << 30, "the whole game is copied: {} bytes", game.size());
            assert!(game.plan.files.iter().any(|(f, _)| f.ends_with("XIII.exe")));
        } else {
            eprintln!("XIII_DRM_FREE_GAME_DIR not set, skipping");
        }
    }
}
