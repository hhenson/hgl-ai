//! Apple's compiler for the steps of a Mac (hgl-ai#6124). `/usr/bin/cc` and the other
//! programs of that kind only look for the real one, more than a second at each start, as
//! no step has the directory where they keep the answer. The tester looks once, outside
//! every profile. Copied from `units/builder/src/cache/apple.rs`, until the kit has it.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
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

/// The tools that this host has selected. An error is a step's reason, so it names no path
/// of the host: the tester's log has it.
fn find() -> Result<Tools, String> {
    let failed = |why: &str| format!("no C compiler for the steps: `xcode-select -p` {why}");
    let out = selected().map_err(|e| failed(&format!("did not answer: {e}")))?;
    let dir = String::from_utf8_lossy(&out).trim().to_owned();
    if !dir.starts_with('/') {
        return Err(failed("names no developer directory"));
    }
    at(Path::new(&dir)).map_err(|why| {
        tracing::warn!(%dir, %why, "the selected developer directory is of no use");
        failed(&format!("names a directory {why}"))
    })
}

/// What `xcode-select -p` prints, nothing where it fails.
fn selected() -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut cmd = Command::new(SELECT);
    cmd.arg("-p").current_dir("/").env_clear();
    if let Some(dir) = std::env::var_os("DEVELOPER_DIR") {
        cmd.env("DEVELOPER_DIR", dir);
    }
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let pipe = child.stdout.take().expect("piped");
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let read = pipe.take(1 << 16).read_to_end(&mut out);
        let _ = tell.send(read.map(|_| out));
    });
    let out = told.recv_timeout(LIMIT);
    if out.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let out = out.map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    Ok(if status.success() { out } else { Vec::new() })
}

/// What this tester knows of the host's tools.
pub struct Host {
    /// Only a Mac has them.
    wanted: bool,
    found: Mutex<Option<Result<Tools, String>>>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            wanted: cfg!(target_os = "macos"),
            found: Mutex::default(),
        }
    }
}

impl Host {
    /// A host that has `tools`, whatever system it is.
    #[cfg(all(test, feature = "integration"))]
    pub(crate) fn with(tools: Tools) -> Self {
        Self {
            wanted: true,
            found: Mutex::new(Some(Ok(tools))),
        }
    }

    /// The tools for a step, `None` where the system is no Mac. A later look only sees that
    /// they are still there, so another choice of `xcode-select` counts from the next start.
    pub fn tools(&self) -> Option<Result<Tools, String>> {
        self.wanted.then(|| self.look(find))
    }

    fn look(&self, find: impl FnOnce() -> Result<Tools, String>) -> Result<Tools, String> {
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        match &*found {
            Some(Ok(tools)) if tools.is_there() => Ok(tools.clone()),
            _ => found.insert(find()).clone(),
        }
    }

    /// What the last look found, for those who ask the running service.
    pub(crate) fn check(&self) -> Option<hgl_ai_kit::Check> {
        const NAME: &str = "steps' compiler";
        let found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        Some(match found.as_ref()? {
            Ok(_) => hgl_ai_kit::Check::ok(NAME, "Apple's own, with its SDK"),
            Err(why) => hgl_ai_kit::Check::warn(NAME, why.clone(), REPAIR),
        })
    }
}

/// Whether `tool` is a compiler that a search of `path` finds in `system`, `/usr/bin` on a
/// Mac: there it only looks for Apple's own. One of the operator's own comes before it.
pub(crate) fn is_apples(tool: &str, path: &OsStr, system: &Path) -> bool {
    matches!(tool, "cc" | "c++" | "clang" | "clang++" | "gcc" | "g++")
        && std::env::split_paths(path)
            .find(|dir| dir.join(tool).is_file())
            .is_some_and(|dir| dir == system)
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
    #[test]
    fn the_host_is_asked_once_and_again_only_when_the_compiler_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::create_dir_all(root.join("SDKs/MacOSX.sdk")).unwrap();
        for name in ["cc", "clang"] {
            program(&root.join("usr/bin").join(name), 0o755);
        }
        let host = Host::default();
        assert!(host.check().is_none());
        let tools = host.look(|| at(&root).map_err(String::from)).unwrap();
        assert_eq!(host.look(|| panic!("asked again")).unwrap(), tools);
        assert!(host.check().unwrap().line().contains("Apple's own"));

        fs::remove_file(root.join("usr/bin/clang")).unwrap();
        let gone = || Err("no C compiler".to_owned());
        assert_eq!(host.look(gone).unwrap_err(), "no C compiler");
        assert!(host.check().unwrap().line().contains("no C compiler"));
        program(&root.join("usr/bin/clang"), 0o755);
        assert_eq!(host.look(|| Ok(tools.clone())), Ok(tools.clone()));
    }

    #[test]
    fn only_a_compiler_that_the_system_has_first_is_apples() {
        let temp = tempfile::tempdir().unwrap();
        let (own, system) = (temp.path().join("own"), temp.path().join("system"));
        for dir in [&own, &system] {
            fs::create_dir(dir).unwrap();
        }
        for name in ["cc", "clang", "git"] {
            program(&system.join(name), 0o755);
        }
        program(&own.join("clang"), 0o755);
        let path = std::env::join_paths([&own, &system]).unwrap();
        assert!(is_apples("cc", &path, &system));
        for tool in ["clang", "git", "c++"] {
            assert!(!is_apples(tool, &path, &system), "{tool}");
        }
    }
}
