//! Apple's compiler for the steps of a Mac (hgl-ai#4609). `/usr/bin/cc` and the other
//! programs of that kind only look for the real one. They keep what they found in the
//! account's own temporary directory, which no step has, so each start looks again for
//! about two seconds. The real compiler with an SDK named to it needs that directory for
//! nothing. The builder looks once, outside every profile and not in the checkout.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const SELECT: &str = "/usr/bin/xcode-select";
const LIMIT: Duration = Duration::from_secs(30);

/// Where Xcode and the Command Line Tools keep the compiler, the other tools and the SDK,
/// below the directory that `xcode-select -p` names.
const LAYOUTS: [(&[&str], &str); 2] = [
    (
        &["Toolchains/XcodeDefault.xctoolchain/usr/bin", "usr/bin"],
        "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
    ),
    (&["usr/bin"], "SDKs/MacOSX.sdk"),
];

/// What the operator does where there is no compiler.
pub const REPAIR: &str = "install Xcode or the Command Line Tools (`xcode-select --install`), \
                          and select one with `sudo xcode-select -s DIRECTORY`";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tools {
    /// The developer directory, links resolved: the profile grants no link's target.
    pub root: PathBuf,
    /// The directories of the tools. The first has the compiler.
    bins: Vec<PathBuf>,
    pub sdk: PathBuf,
}

/// The tools that this host has selected.
pub fn find() -> Result<Tools, String> {
    let failed = |why: &str| format!("no C compiler for the steps: `xcode-select -p` {why}");
    let mut cmd = super::fetch_env::command(Path::new(SELECT), Path::new("/"), &[]);
    cmd.arg("-p").stdin(Stdio::null()).stderr(Stdio::null());
    let (outcome, out) = super::fetch_env::bounded_output(&mut cmd, LIMIT)
        .map_err(|e| failed(&format!("did not start: {e}")))?;
    let dir = String::from_utf8_lossy(&out).trim().to_owned();
    if outcome != super::fetch_env::Outcome::Passed || !dir.starts_with('/') {
        return Err(failed("names no developer directory"));
    }
    at(Path::new(&dir)).map_err(|why| failed(&format!("names {dir}, {why}")))
}

/// The tools below `dir`, or what is wrong with it.
pub(crate) fn at(dir: &Path) -> Result<Tools, &'static str> {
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

impl Tools {
    pub fn is_there(&self) -> bool {
        use rustix::fs::{Access, access};
        let cc = |name| {
            let program = self.bins[0].join(name);
            program.is_file() && access(&program, Access::EXEC_OK).is_ok()
        };
        cc("cc") && cc("clang") && self.sdk.is_dir()
    }

    /// `path` with the real tools right before `/usr/bin`: what the operator put before the
    /// system's own programs stays before them.
    pub fn path(&self, path: &OsStr) -> Result<OsString, std::env::JoinPathsError> {
        let mut dirs: Vec<_> = std::env::split_paths(path).collect();
        let at = dirs.iter().position(|d| d == Path::new("/usr/bin"));
        let at = at.unwrap_or(dirs.len());
        dirs.splice(at..at, self.bins.iter().cloned());
        std::env::join_paths(dirs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn program(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, "").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn xcode_and_the_command_line_tools_each_give_their_compiler_and_sdk() {
        let temp = tempfile::tempdir().unwrap();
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
}
