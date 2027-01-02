//! Locate Apple's compiler and macOS SDK below a caller-supplied developer directory.

use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Where Xcode and the Command Line Tools keep the compiler, the other tools and the SDK,
/// below the directory that `xcode-select -p` names.
const LAYOUTS: [(&[&str], &str); 2] = [
    (
        &["Toolchains/XcodeDefault.xctoolchain/usr/bin", "usr/bin"],
        "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
    ),
    (&["usr/bin"], "SDKs/MacOSX.sdk"),
];

/// A developer directory with compiler tools and a macOS SDK.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tools {
    /// The canonical developer directory.
    pub root: PathBuf,
    /// The directories of the tools. The first has the compiler.
    bins: Vec<PathBuf>,
    /// The macOS SDK directory.
    pub sdk: PathBuf,
}

/// The tools below `dir`, or what is wrong with it.
pub fn at(dir: &Path) -> Result<Tools, &'static str> {
    // `DEVELOPER_DIR` may name the application.
    let root = [dir.join("Contents/Developer"), dir.to_owned()]
        .into_iter()
        .find_map(|p| p.canonicalize().ok())
        .ok_or("which is not there")?;
    if root.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err("which has a colon in its path, so no PATH can hold it");
    }
    let found = LAYOUTS.iter().find_map(|(bins, sdk)| {
        let tools = Tools {
            bins: bins.iter().map(|b| root.join(b)).collect(),
            sdk: root.join(sdk),
            root: root.clone(),
        };
        tools.is_there().then_some(tools)
    });
    found.ok_or(
        "which has no cc and clang that this account can run, with a macOS SDK, of Xcode or \
         of the Command Line Tools",
    )
}

/// The link that `xcode-select -s` makes. Without it Apple's default counts.
pub const SELECTED: &str = "/var/db/xcode_select_link";

/// The tools of `named`, the caller's `DEVELOPER_DIR`, else of `link`, else of the first of
/// `readable` that has some. Tools whose resolved directory is in none of `readable` are of
/// no use, and neither a named nor a selected choice is replaced by another.
// new-copy: exception: moved to kit for hgl-ai#8771; cap copy removed in hgl-ai#8775
pub fn select(named: Option<&OsStr>, link: &Path, readable: &[PathBuf; 2]) -> Option<Tools> {
    let usable = |dir: &Path| {
        let tools = at(dir).ok()?;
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

impl Tools {
    /// Whether both compiler drivers are still executable and the SDK still exists.
    pub fn is_there(&self) -> bool {
        let cc = |name| {
            let program = self.bins[0].join(name);
            program.is_file()
                && CString::new(program.as_os_str().as_bytes()).is_ok_and(|path| {
                    // SAFETY: path is a live, NUL-terminated string.
                    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
                })
        };
        cc("cc") && cc("clang") && self.sdk.is_dir()
    }

    /// `path` with any missing real tool directories right before `/usr/bin`, or at the end
    /// when `/usr/bin` is absent: what the operator put before the system's own programs stays
    /// before them, and directories already on `path` are not added again.
    pub fn path(&self, path: &OsStr) -> Result<OsString, std::env::JoinPathsError> {
        let mut dirs: Vec<_> = std::env::split_paths(path).collect();
        let at = dirs.iter().position(|d| d == Path::new("/usr/bin"));
        let at = at.unwrap_or(dirs.len());
        let missing: Vec<_> = self
            .bins
            .iter()
            .filter(|bin| !dirs.contains(bin))
            .cloned()
            .collect();
        dirs.splice(at..at, missing);
        std::env::join_paths(dirs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;
    use std::fs;

    fn program(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, "").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn xcode_and_the_command_line_tools_each_give_their_compiler_and_sdk() {
        let temp = OwnedDir::new("kit-apple").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let make = |bin: &str, sdk: &str| {
            fs::create_dir_all(root.join(bin)).unwrap();
            for name in ["cc", "clang"] {
                program(&root.join(bin).join(name), 0o755);
            }
            fs::create_dir_all(root.join(sdk)).unwrap();
        };
        make("clt/usr/bin", "clt/SDKs/MacOSX.sdk");
        let xcode = root.join("Xcode 27.app/Contents/Developer");
        let bin = "Xcode 27.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin";
        make(
            bin,
            "Xcode 27.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
        );
        let path = OsStr::new("/opt/bin:/usr/bin:/bin:/usr/bin");

        let clt = at(&root.join("clt")).unwrap();
        assert_eq!(clt.sdk, root.join("clt/SDKs/MacOSX.sdk"));
        let there = root.join("clt/usr/bin").display().to_string();
        let want = format!("/opt/bin:{there}:/usr/bin:/bin:/usr/bin");
        assert_eq!(clt.path(path).unwrap(), OsString::from(want));

        // The application by a link, as `DEVELOPER_DIR` may have it.
        std::os::unix::fs::symlink(root.join("Xcode 27.app"), root.join("Xcode.app")).unwrap();
        let found = at(&root.join("Xcode.app")).unwrap();
        assert_eq!(found, at(&xcode).unwrap());
        assert_eq!(found.root, xcode);
        let (first, second) = (root.join(bin), xcode.join("usr/bin"));
        let want = format!("/bin:{}:{}", first.display(), second.display());
        assert_eq!(
            found.path(OsStr::new("/bin")).unwrap(),
            OsString::from(want)
        );

        // Neither a compiler that cannot run nor one without its SDK is of use, and a
        // PATH cannot name every directory.
        for name in ["cc", "clang"] {
            program(&clt.bins[0].join(name), 0o644);
            assert!(!clt.is_there(), "{name}");
            let why = at(&root.join("clt")).unwrap_err();
            assert!(why.contains("can run"), "{why}");
            program(&clt.bins[0].join(name), 0o755);
        }
        assert!(clt.is_there());
        fs::rename(root.join("clt"), root.join("c:lt")).unwrap();
        let why = at(&root.join("c:lt")).unwrap_err();
        assert!(why.contains("a colon in its path"), "{why}");
        fs::rename(root.join("c:lt"), root.join("clt")).unwrap();
        fs::remove_dir(&clt.sdk).unwrap();
        assert!(!clt.is_there());
        assert!(at(&root.join("clt")).unwrap_err().contains("SDK"));
        assert_eq!(at(&root.join("missing")), Err("which is not there"));
    }

    fn developer(dir: PathBuf) -> PathBuf {
        let bin = dir.join("usr/bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["cc", "clang"] {
            program(&bin.join(name), 0o755);
        }
        fs::create_dir_all(dir.join("SDKs/MacOSX.sdk")).unwrap();
        dir
    }

    // new-copy: exception: moved to kit for hgl-ai#8771; cap copy removed in hgl-ai#8775
    #[test]
    fn select_prefers_named_then_selected_then_default_within_readable() {
        let temp = OwnedDir::new("kit-apple-select").unwrap();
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
        std::os::unix::fs::symlink(&selected, &link).unwrap();
        assert_eq!(found(None), Some(selected));
        assert_eq!(found(Some(Path::new(""))), found(None));
        assert_eq!(found(Some(&named)), Some(named));
        // A choice that is of no use is not replaced by another compiler.
        assert_eq!(found(Some(&missing)), None);
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        assert_eq!(found(None), None);
    }

    // new-copy: exception: moved to kit for hgl-ai#8771; cap copy removed in hgl-ai#8775
    #[test]
    fn select_refuses_tools_outside_readable_roots() {
        let temp = OwnedDir::new("kit-apple-outside").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let readable = [root.join("Xcode.app"), root.join("Developer")];
        fs::create_dir(&readable[1]).unwrap();
        let other = developer(root.join("other"));
        let inside = readable[1].join("CommandLineTools");
        std::os::unix::fs::symlink(&other, &inside).unwrap();
        let near = developer(root.join("Developer-2"));
        let up = readable[1].join("../other");
        let link = root.join("link");
        for dir in [&other, &inside, &near, &up] {
            assert!(at(dir).is_ok(), "{dir:?}");
            assert_eq!(select(Some(dir.as_os_str()), &link, &readable), None);
        }
        assert_eq!(select(None, &link, &readable), None);
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert_eq!(select(None, &link, &readable), None);
    }

    #[test]
    fn tools_path_skips_bins_already_present_with_and_without_usr_bin() {
        let temp = OwnedDir::new("kit-apple-path").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let xcode = root.join("Xcode.app/Contents/Developer");
        let first = xcode.join("Toolchains/XcodeDefault.xctoolchain/usr/bin");
        let second = xcode.join("usr/bin");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        for name in ["cc", "clang"] {
            program(&first.join(name), 0o755);
        }
        fs::create_dir_all(xcode.join("Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"))
            .unwrap();
        let tools = at(&xcode).unwrap();
        let wrappers = PathBuf::from("/turn/programs");

        // With /usr/bin: repeating path() adds nothing, and partial presence inserts only missing bins.
        let initial = tools.path(OsStr::new("/opt/bin:/usr/bin:/bin")).unwrap();
        let with_wrappers = std::env::join_paths(
            std::env::split_paths(&initial).chain(std::iter::once(wrappers.clone())),
        )
        .unwrap();
        assert_eq!(tools.path(&with_wrappers).unwrap(), with_wrappers);

        let partial = std::env::join_paths([
            PathBuf::from("/opt/bin"),
            second.clone(),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .unwrap();
        assert_eq!(
            std::env::split_paths(&tools.path(&partial).unwrap()).collect::<Vec<_>>(),
            [
                PathBuf::from("/opt/bin"),
                second.clone(),
                first.clone(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );

        // Without /usr/bin: applying Tools::path before appending wrappers leaves wrappers last
        // on a subsequent Tools::path call.
        let no_usr_bin = tools.path(OsStr::new("/opt/bin:/bin")).unwrap();
        assert_eq!(
            std::env::split_paths(&no_usr_bin).collect::<Vec<_>>(),
            [
                PathBuf::from("/opt/bin"),
                PathBuf::from("/bin"),
                first.clone(),
                second.clone(),
            ]
        );
        let with_wrappers = std::env::join_paths(
            std::env::split_paths(&no_usr_bin).chain(std::iter::once(wrappers.clone())),
        )
        .unwrap();
        let after_second = tools.path(&with_wrappers).unwrap();
        assert_eq!(after_second, with_wrappers);
        assert_eq!(
            std::env::split_paths(&after_second).last().as_ref(),
            Some(&wrappers)
        );
    }
}
