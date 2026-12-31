//! Apple's real compiler for a seat (hgl-ai#7300). `/usr/bin/cc` and Apple's other
//! starters keep a cache in the account's Darwin temporary directory and set `TMPDIR` to
//! it. No profile grants that directory, as all runs of the account share it.
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use hgl_ai_kit::apple::{self, Tools};

use super::Launch;

/// The link that `xcode-select -s` makes. Without it Apple's default counts.
pub const SELECTED: &str = "/var/db/xcode_select_link";

/// The tools of `named`, the caller's `DEVELOPER_DIR`, else of `link`, else of the first of
/// `readable` that has some. Tools whose resolved directory is in none of `readable` are of
/// no use, and neither a named nor a selected choice is replaced by another.
fn select(named: Option<&OsStr>, link: &Path, readable: &[PathBuf; 2]) -> Option<Tools> {
    let usable = |dir: &Path| {
        let tools = apple::at(dir).ok()?;
        let inside = readable.iter().any(|root| tools.root.starts_with(root));
        inside.then_some(tools)
    };
    if let Some(dir) = named.filter(|dir| !dir.is_empty()) {
        return usable(Path::new(dir));
    }
    if link.is_symlink() {
        return usable(link);
    }
    let [xcode, developer] = readable;
    usable(xcode).or_else(|| usable(&developer.join("CommandLineTools")))
}

impl Launch {
    /// Where `common.sb` lets every run read Apple's tools: Xcode, and the directory that
    /// has the Command Line Tools.
    fn developer_roots(&self) -> Option<[PathBuf; 2]> {
        let (_, library) = self.params.iter().find(|(k, _)| k == "SYSTEM_LIBRARY")?;
        let developer = Path::new(library).join("Developer");
        Some(["/Applications/Xcode.app".into(), developer])
    }

    /// The tools that this host has selected, if the profile lets the run read them. No
    /// process is started, and a run that needs no compiler starts without them too.
    pub fn compiler(&self, named: Option<&OsStr>, link: &Path) -> Option<Tools> {
        select(named, link, &self.developer_roots()?)
    }

    /// Return `path` with `tools` right before `/usr/bin`. It grants nothing: the profile has
    /// them. `sdkroot` is the caller's own `SDKROOT`, which wins.
    pub fn use_compiler(
        &mut self,
        tools: &Tools,
        path: &OsStr,
        sdkroot: Option<&OsStr>,
    ) -> io::Result<OsString> {
        let path = tools.path(path).map_err(io::Error::other)?;
        if sdkroot.is_none_or(OsStr::is_empty) {
            self.set_env("SDKROOT", &tools.sdk);
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Mode, Network, Role};
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn developer(dir: PathBuf) -> PathBuf {
        let bin = dir.join("usr/bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["cc", "clang"] {
            fs::write(bin.join(name), []).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::create_dir_all(dir.join("SDKs/MacOSX.sdk")).unwrap();
        dir
    }

    #[test]
    fn the_named_then_the_selected_then_the_default_directory_gives_the_tools() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let readable = [root.join("Xcode.app"), root.join("Developer")];
        let default = developer(readable[1].join("CommandLineTools"));
        let [named, selected] = ["named", "selected"].map(|n| developer(readable[1].join(n)));
        let (missing, link) = (root.join("missing"), root.join("link"));
        let found = |name: Option<&Path>| {
            select(name.map(Path::as_os_str), &link, &readable).map(|tools| tools.root)
        };
        assert_eq!(found(None), Some(default));
        let xcode = developer(readable[0].join("Contents/Developer"));
        assert_eq!(found(None), Some(xcode));
        symlink(&selected, &link).unwrap();
        assert_eq!(found(None), Some(selected));
        assert_eq!(found(Some(Path::new(""))), found(None));
        assert_eq!(found(Some(&named)), Some(named));
        // A choice that is of no use is not replaced by another compiler.
        assert_eq!(found(Some(&missing)), None);
        fs::remove_file(&link).unwrap();
        symlink(&missing, &link).unwrap();
        assert_eq!(found(None), None);
    }

    #[test]
    fn tools_outside_the_directories_of_the_profile_are_not_used() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let readable = [root.join("Xcode.app"), root.join("Developer")];
        fs::create_dir(&readable[1]).unwrap();
        // Another turn's directory with all that a tool chain has, also behind a link that is
        // inside, and one whose name only begins as an allowed one does.
        let other = developer(root.join("other"));
        let inside = readable[1].join("CommandLineTools");
        symlink(&other, &inside).unwrap();
        let near = developer(root.join("Developer-2"));
        let up = readable[1].join("../other");
        let link = root.join("link");
        for dir in [&other, &inside, &near, &up] {
            assert!(apple::at(dir).is_ok(), "{dir:?}");
            assert_eq!(select(Some(dir.as_os_str()), &link, &readable), None);
        }
        assert_eq!(select(None, &link, &readable), None);
        symlink(&other, &link).unwrap();
        assert_eq!(select(None, &link, &readable), None);
    }

    #[test]
    fn a_seat_gets_the_real_tools_and_no_new_grant() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let tools = apple::at(&developer(root.join("tools"))).unwrap();
        let work = root.join("work");
        fs::create_dir(&work).unwrap();
        let run = |sdkroot: Option<&str>| {
            let network = Network::LoopbackSeat(443);
            let mode = Mode::MultiUser;
            let mut run =
                Launch::prepare(Role::Seat, network, mode, &work, &work, &work, None).unwrap();
            // The two directories are those that the profile names.
            for rule in [
                r#"(subpath "/Applications/Xcode.app")"#,
                r#"(subpath (string-append (param "SYSTEM_LIBRARY") "/Developer"))"#,
            ] {
                assert!(run.profile.contains(rule), "{rule}");
            }
            let [xcode, developer] = run.developer_roots().unwrap();
            assert_eq!(xcode, Path::new("/Applications/Xcode.app"));
            assert_eq!(developer, Path::new("/Library").join("Developer"));
            // Tools of another place are not found.
            assert_eq!(run.compiler(Some(tools.root.as_os_str()), &work), None);

            let before = (
                run.params.clone(),
                run.profile.clone(),
                run.final_rules.clone(),
            );
            let path = OsStr::new("/v3/bin:/usr/bin:/bin");
            let path = run.use_compiler(&tools, path, sdkroot.map(OsStr::new));
            let bin = tools.root.join("usr/bin");
            let want = format!("/v3/bin:{}:/usr/bin:/bin", bin.display());
            assert_eq!(path.unwrap(), OsString::from(want));
            assert_eq!((run.params, run.profile, run.final_rules), before);
            let sdk = run.env.iter().find(|(k, _)| k == "SDKROOT");
            sdk.map(|(_, v)| v.clone())
        };
        assert_eq!(run(None), Some(tools.sdk.clone().into()));
        assert_eq!(run(Some("")), Some(tools.sdk.clone().into()));
        assert_eq!(run(Some("/own.sdk")), None);
    }
}
