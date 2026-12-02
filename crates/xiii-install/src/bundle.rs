//! Writes the parts of an app bundle other than the game files: the
//! executable, `Info.plist`, `PkgInfo` and the icon.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use plist::{Dictionary, Value};

/// What `Info.plist` says about an app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfo {
    pub identifier: String,
    /// Name shown by the Finder and the Dock.
    pub name: String,
    /// File name in `Contents/MacOS`.
    pub executable: String,
    /// File name in `Contents/Resources`.
    pub icon_file: String,
    pub version: String,
    /// Extra string entries.
    pub extra: Vec<(String, String)>,
}

/// Key under which a game bundle records the edition of its game files.
pub const EDITION_KEY: &str = "XIIIRecompEdition";

/// The version of the installer, given to the bundles it writes.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The `Info.plist` of the game bundle.
pub fn game_info(edition: &str) -> AppInfo {
    use xiii_game::layout;
    AppInfo {
        identifier: layout::BUNDLE_IDENTIFIER.into(),
        name: layout::DISPLAY_NAME.into(),
        executable: layout::EXECUTABLE.into(),
        icon_file: layout::ICON_FILE.into(),
        version: VERSION.into(),
        extra: vec![
            (EDITION_KEY.into(), edition.into()),
            ("LSApplicationCategoryType".into(), "public.app-category.action-games".into()),
        ],
    }
}

/// The property list of an app.
pub fn info_plist(info: &AppInfo) -> Dictionary {
    let mut d = Dictionary::new();
    let mut set = |key: &str, value: Value| {
        d.insert(key.into(), value);
    };
    set("CFBundleDevelopmentRegion", "en".into());
    set("CFBundleIdentifier", info.identifier.clone().into());
    set("CFBundleName", info.name.clone().into());
    set("CFBundleDisplayName", info.name.clone().into());
    set("CFBundleExecutable", info.executable.clone().into());
    set("CFBundleIconFile", info.icon_file.clone().into());
    set("CFBundleInfoDictionaryVersion", "6.0".into());
    set("CFBundlePackageType", "APPL".into());
    set("CFBundleShortVersionString", info.version.clone().into());
    set("CFBundleVersion", info.version.clone().into());
    set("LSMinimumSystemVersion", "13.0".into());
    set("LSArchitecturePriority", Value::Array(vec!["arm64".into()]));
    set("NSHighResolutionCapable", true.into());
    set("NSPrincipalClass", "NSApplication".into());
    for (key, value) in &info.extra {
        set(key, value.clone().into());
    }
    d
}

/// Writes `Info.plist`, `PkgInfo`, the executable (copied from `binary`)
/// and the icon into `bundle`, replacing what is there.
pub fn write_app(bundle: &Path, info: &AppInfo, binary: &Path, icns: &[u8]) -> Result<()> {
    let contents = bundle.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    std::fs::create_dir_all(&macos).with_context(|| format!("creating {}", macos.display()))?;
    std::fs::create_dir_all(&resources)?;
    plist::to_file_xml(contents.join("Info.plist"), &Value::Dictionary(info_plist(info)))
        .context("writing Info.plist")?;
    std::fs::write(contents.join("PkgInfo"), b"APPL????")?;
    install_executable(binary, &macos.join(&info.executable))?;
    std::fs::write(resources.join(&info.icon_file), icns).context("writing the icon")?;
    Ok(())
}

/// Copies an executable into place: written next to its destination first,
/// then renamed over it, so a running copy keeps its file.
pub fn install_executable(binary: &Path, to: &Path) -> Result<()> {
    let partial = to.with_extension("partial");
    std::fs::copy(binary, &partial).with_context(|| format!("copying {}", binary.display()))?;
    std::fs::rename(&partial, to)?;
    Ok(())
}

/// Reads a bundle's `Info.plist`.
pub fn read_info(bundle: &Path) -> Option<Dictionary> {
    plist::from_file::<_, Value>(bundle.join("Contents/Info.plist")).ok()?.into_dictionary()
}

/// A string entry of a bundle's `Info.plist`.
pub fn info_string(bundle: &Path, key: &str) -> Option<String> {
    read_info(bundle)?.get(key)?.as_string().map(str::to_string)
}

/// Whether `bundle` is a game bundle written by this installer.
pub fn is_game_bundle(bundle: &Path) -> bool {
    info_string(bundle, "CFBundleIdentifier").as_deref() == Some(xiii_game::layout::BUNDLE_IDENTIFIER)
}

/// A sibling of `path` with `suffix` appended to its file name, hidden.
pub fn hidden_sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate::tests::{Fixture, scratch};
    use xiii_game::layout;

    #[test]
    fn game_plist_names_the_bundle_parts() {
        let d = info_plist(&game_info("GOG edition"));
        let get = |k: &str| d.get(k).and_then(Value::as_string).unwrap_or_default().to_string();
        assert_eq!(get("CFBundleIdentifier"), "dev.xiii-recomp.game");
        assert_eq!(get("CFBundleExecutable"), "XIII");
        assert_eq!(get("CFBundleIconFile"), "XIII.icns");
        assert_eq!(get("CFBundlePackageType"), "APPL");
        assert_eq!(get("CFBundleName"), "XIII");
        assert_eq!(get(EDITION_KEY), "GOG edition");
        assert_eq!(get("CFBundleShortVersionString"), VERSION);
        assert_eq!(d.get("NSHighResolutionCapable").and_then(Value::as_boolean), Some(true));
    }

    #[test]
    fn written_bundle_has_the_layout_the_runtime_expects() {
        let dir = scratch("bundle");
        let _f = Fixture { root: dir.clone() };
        let binary = dir.join("runtime");
        std::fs::write(&binary, b"#!runtime").unwrap();
        let bundle = dir.join("XIII.app");
        write_app(&bundle, &game_info("Engine built Oct 27 2004"), &binary, b"icns").unwrap();
        assert_eq!(std::fs::read(layout::executable(&bundle)).unwrap(), b"#!runtime");
        assert_eq!(std::fs::read(layout::icon(&bundle)).unwrap(), b"icns");
        assert_eq!(std::fs::read(bundle.join("Contents/PkgInfo")).unwrap(), b"APPL????");
        assert!(is_game_bundle(&bundle));
        assert_eq!(info_string(&bundle, EDITION_KEY).as_deref(), Some("Engine built Oct 27 2004"));
        assert!(!layout::executable(&bundle).with_extension("partial").exists());
        // Writing again replaces the parts.
        std::fs::write(&binary, b"#!runtime v2").unwrap();
        write_app(&bundle, &game_info("x"), &binary, b"icns2").unwrap();
        assert_eq!(std::fs::read(layout::executable(&bundle)).unwrap(), b"#!runtime v2");
    }

    #[test]
    fn other_apps_are_not_game_bundles() {
        let dir = scratch("other-app");
        let _f = Fixture { root: dir.clone() };
        let bundle = dir.join("XIII.app");
        let mut info = game_info("x");
        info.identifier = "com.example.other".into();
        std::fs::write(dir.join("bin"), b"").unwrap();
        write_app(&bundle, &info, &dir.join("bin"), b"").unwrap();
        assert!(!is_game_bundle(&bundle));
        assert!(!is_game_bundle(&dir.join("Missing.app")));
    }

    #[test]
    fn hidden_siblings_sit_next_to_the_path() {
        assert_eq!(
            hidden_sibling(Path::new("/Applications/XIII.app"), "installing"),
            Path::new("/Applications/.XIII.app.installing")
        );
    }
}
