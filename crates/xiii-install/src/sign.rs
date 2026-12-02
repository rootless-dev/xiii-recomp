//! Ad-hoc code signing of the bundles.
//!
//! Every executable on Apple silicon must carry a signature; an ad-hoc one
//! (no identity) is enough to run on the machine that made it. The bundle
//! is signed as a whole so that its `Info.plist` and resources are sealed
//! too and the Finder treats it as one app. The signature does not enable
//! the hardened runtime, under which the runtime's just-in-time compiler
//! would need the `com.apple.security.cs.allow-jit` entitlement; without
//! it, `MAP_JIT` memory is available as it is to any unsigned build.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

const CODESIGN: &str = "/usr/bin/codesign";

/// Signs `bundle` (or a single executable) ad hoc, replacing any signature.
pub fn sign(path: &Path) -> Result<()> {
    run(Command::new(CODESIGN).args(["--force", "--deep", "--sign", "-"]).arg(path))
        .with_context(|| format!("signing {}", path.display()))
}

/// Checks the signature of `bundle` and everything it seals.
pub fn verify(path: &Path) -> Result<()> {
    run(Command::new(CODESIGN).args(["--verify", "--deep", "--strict"]).arg(path))
        .with_context(|| format!("verifying the signature of {}", path.display()))
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.output().context("running codesign")?;
    if !output.status.success() {
        bail!("codesign failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle;
    use crate::validate::tests::{Fixture, scratch};

    #[test]
    fn signed_bundle_verifies_and_a_changed_one_does_not() {
        let dir = scratch("sign");
        let _f = Fixture { root: dir.clone() };
        let app = dir.join("Test.app");
        // Any Mach-O executable will do; this one is always there.
        let mut info = bundle::game_info("test");
        info.identifier = "dev.xiii-recomp.test".into();
        bundle::write_app(&app, &info, Path::new("/usr/bin/true"), b"icon").unwrap();
        std::fs::create_dir_all(app.join("Contents/Resources/game/system")).unwrap();
        std::fs::write(app.join("Contents/Resources/game/system/Core.dll"), b"data").unwrap();
        sign(&app).unwrap();
        verify(&app).unwrap();
        std::fs::write(app.join("Contents/Resources/game/system/Core.dll"), b"changed").unwrap();
        assert!(verify(&app).is_err());
    }
}
