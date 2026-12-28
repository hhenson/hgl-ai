//! Apple's compiler for the steps of a Mac (hgl-ai#6124). `/usr/bin/cc` and the other
//! programs of that kind only look for the real one, more than a second at each start, as
//! no step has the directory where they keep the answer. The tester looks once, outside
//! every profile. Copied from `units/builder/src/cache/apple.rs`, until the kit has it.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
                          select one with `sudo xcode-select -s DIRECTORY`, and \
                          restart the tester";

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

/// What `xcode-select -p` prints, nothing where it fails. [`LIMIT`] holds for its output and
/// for its end.
fn selected() -> std::io::Result<Vec<u8>> {
    let mut cmd = Command::new(SELECT);
    cmd.arg("-p").current_dir("/").env_clear();
    if let Some(dir) = std::env::var_os("DEVELOPER_DIR") {
        cmd.env("DEVELOPER_DIR", dir);
    }
    let (status, out) = bounded_output(&mut cmd, 1 << 16)?;
    Ok(if status.success() { out } else { Vec::new() })
}

/// A short helper of the service has one deadline for reading its stdout and for
/// reaping it. Keep the group leader until the pipe closes so its ID stays ours.
pub(crate) fn bounded_output(
    cmd: &mut Command,
    bytes: u64,
) -> std::io::Result<(ExitStatus, Vec<u8>)> {
    use std::os::unix::process::CommandExt;
    let deadline = Instant::now() + LIMIT;
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = super::launch::start_child(cmd.stdout(Stdio::piped()))?;
    collect(&mut child, bytes, deadline)
}

fn collect(
    child: &mut Child,
    bytes: u64,
    deadline: Instant,
) -> std::io::Result<(ExitStatus, Vec<u8>)> {
    use std::io::Read;
    let pipe = child.stdout.take().expect("piped");
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let read = pipe.take(bytes + 1).read_to_end(&mut out);
        let _ = tell.send(read.map(|_| out));
    });
    let out = told.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    loop {
        // It can close its output and stay.
        if out.is_err() || Instant::now() >= deadline {
            // SAFETY: the child leads its own group and is not reaped, so the ID is its own.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            child.wait()?;
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        if let Some(status) = child.try_wait()? {
            let failed = |_| std::io::Error::from(std::io::ErrorKind::TimedOut);
            let out = out.map_err(failed)??;
            if out.len() as u64 > bytes {
                return Err(std::io::Error::other("helper output too large"));
            }
            return Ok((status, out));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

crate::integration_items!("src_exec_apple.rs");

/// What this tester knows of the host's tools.
#[derive(Default)]
pub struct Host {
    found: Mutex<Option<Result<Tools, String>>>,
}

impl Host {
    /// A host whose start had this result, whatever system it is.
    #[cfg(test)]
    pub(crate) fn with(found: Result<Tools, String>) -> Self {
        Self {
            found: Mutex::new(Some(found)),
        }
    }

    /// The tools for a step, `None` where the system is no Mac. A later look only sees that
    /// they are still there, so another choice of `xcode-select` counts from the next start,
    /// and so do tools where there were none.
    pub fn tools(&self) -> Option<Result<Tools, String>> {
        // Only a Mac is asked. A test can have an answer elsewhere.
        let known = || {
            self.found
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
        };
        (cfg!(target_os = "macos") || known()).then(|| self.look(find))
    }

    fn look(&self, find: impl FnOnce() -> Result<Tools, String>) -> Result<Tools, String> {
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        match &*found {
            Some(Ok(tools)) if tools.is_there() => Ok(tools.clone()),
            Some(Err(why)) => Err(why.clone()),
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

const COMPILERS: [&str; 6] = ["cc", "c++", "clang", "clang++", "gcc", "g++"];

/// Whether `tool`, a name or a path, is a compiler that Apple's tools have.
pub(crate) fn is_compiler(tool: &str) -> bool {
    let name = Path::new(tool).file_name();
    COMPILERS.iter().any(|c| name == Some(c.as_ref()))
}

/// Where a Mac has the programs that only look for Apple's own.
const SYSTEM: &str = "/usr/bin";

/// The file that this account runs as `p`, links resolved.
fn real(p: &Path) -> Option<PathBuf> {
    use rustix::fs::{Access, access};
    let runs = p.is_file() && access(p, Access::EXEC_OK).is_ok();
    runs.then(|| p.canonicalize().unwrap_or_else(|_| p.to_owned()))
}

/// Whether a step with this `path` needs the compiler `tool`, a name or a path, and a host
/// without Apple's does not have it. `cwd` is where the step's program starts. Before the
/// pack is there it is `None`, and what is relative to it is not called missing.
pub(crate) fn lacks(tool: &str, path: &OsStr, cwd: Option<&Path>) -> bool {
    is_missing(tool, path, cwd, Path::new(SYSTEM), real)
}

/// [`lacks`]: `path` has none, or has first the one in `system`, which only looks for
/// Apple's, by whatever name. A search skips what is not `real`, as the system's does.
fn is_missing(
    tool: &str,
    path: &OsStr,
    cwd: Option<&Path>,
    system: &Path,
    real: impl Fn(&Path) -> Option<PathBuf>,
) -> bool {
    if !is_compiler(tool) {
        return false;
    }
    let of_system = |p: &Path| {
        p.parent() == Some(system) || real(p).is_some_and(|p| p.parent() == Some(system))
    };
    // No search finds a name with a slash.
    if tool.contains('/') {
        let program = Path::new(tool);
        if program.is_absolute() {
            return of_system(program);
        }
        let there = cwd.map(|cwd| cwd.join(program));
        return there.is_some_and(|p| real(&p).is_none() || of_system(&p));
    }
    for dir in std::env::split_paths(path) {
        let program = match cwd {
            None if dir.is_relative() => return false,
            None => dir.join(tool),
            Some(cwd) => cwd.join(dir).join(tool),
        };
        if real(&program).is_some() {
            return of_system(&program);
        }
    }
    true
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
        // A failure holds until the next start.
        program(&root.join("usr/bin/clang"), 0o755);
        let again = host.look(|| panic!("asked again"));
        assert_eq!(again.unwrap_err(), "no C compiler");
    }

    #[test]
    fn a_compiler_is_missing_where_only_the_systems_own_is_found() {
        let look = |cwd: Option<&str>, path: &str, tool: &str, there: &[&str]| {
            let real = |p: &Path| {
                let there = there.iter().any(|name| p == Path::new(name));
                there.then(|| p.to_owned())
            };
            let system = Path::new("/usr/bin");
            is_missing(tool, path.as_ref(), cwd.map(Path::new), system, real)
        };
        let search = |path: &str, tool: &str, there: &[&str]| look(None, path, tool, there);
        let missing = |tool: &str, there: &[&str]| search("/recipe:/own:/usr/bin", tool, there);
        assert!(missing("clang", &["/usr/bin/clang"]));
        assert!(missing("clang", &[]));
        assert!(!missing("clang", &["/own/clang", "/usr/bin/clang"]));
        assert!(missing("/usr/bin/clang", &["/own/clang", "/usr/bin/clang"]));
        assert!(!missing("/own/clang", &[]));
        // The step's own directories, which are not there yet.
        assert!(!missing("./bin/clang", &["/usr/bin/clang"]));
        assert!(!search("./bin:/usr/bin", "clang", &["/usr/bin/clang"]));
        assert!(search("/usr/bin:./bin", "clang", &["/usr/bin/clang"]));
        // They are, once the pack is.
        for (path, tool) in [("./bin:/usr/bin", "clang"), ("/usr/bin", "./bin/clang")] {
            let there = |there: &[&str]| look(Some("/work"), path, tool, there);
            assert!(there(&["/usr/bin/clang"]), "{tool}");
            assert!(!there(&["/work/bin/clang", "/usr/bin/clang"]), "{tool}");
        }
        // Another tool is no matter of Apple's compiler.
        assert!(!missing("git", &["/usr/bin/git"]));
        assert!(!missing("g++-15", &[]));
    }
    #[test]
    fn the_systems_own_compiler_is_known_by_any_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (work, system) = (root.join("work"), root.join("system"));
        for dir in [&work.join("bin"), &work.join("links"), &system] {
            fs::create_dir_all(dir).unwrap();
        }
        program(&system.join("cc"), 0o755);
        program(&work.join("bin/cc"), 0o755);
        std::os::unix::fs::symlink(&system, work.join("away")).unwrap();
        std::os::unix::fs::symlink(system.join("cc"), work.join("links/cc")).unwrap();
        let missing =
            |tool: &str, path: &str| is_missing(tool, path.as_ref(), Some(&work), &system, real);
        for dir in ["../system", "away", "links"] {
            assert!(missing("cc", &format!("{dir}:bin")), "{dir}");
            assert!(missing(&format!("{dir}/cc"), "bin"), "{dir}");
            let whole = work.join(dir).display().to_string();
            assert!(missing("cc", &format!("{whole}:bin")), "{dir}");
        }
        assert!(!missing("cc", "bin:../system"));
        assert!(!missing("./bin/cc", "../system"));
    }
}
