//! Trusted launcher inside cap. Only this process writes execution evidence
//! on stderr. Named findings reserve the bounded output pipe for the final child.
use std::{
    collections::BTreeMap,
    io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{ffi::OsStrExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus, Stdio},
    rc::Rc,
};

pub const ARG: &str = "--tester-exec-packed";
const FINAL_OUTPUT_ONLY: &str = "--final-output-only";
/// What it says first, before it has a permit.
pub(crate) const THERE: &[u8] = b"R";
/// The program that unpacks a packed step's tests: no search of `PATH` finds it.
pub const TAR: &str = "/usr/bin/tar";
/// Emitted on the private evidence stream after the final spawn succeeds.
pub(super) const FINAL_STARTED: &str = "tester-packed-final-started";
pub(super) const EXIT: &str = "tester-packed-exit=";
/// Why no program ran to its end, on one line.
pub(super) const REFUSED: &str = "tester-packed-refused=";
/// The same, where `run` names what the pack does not have. No host can start it.
pub(super) const ABSENT: &str = "tester-packed-absent=";

/// The path of the workspace that it was refused for, in bytes, and the cause, as JSON,
/// before that line.
pub(super) const UNFIT: &str = "tester-packed-unfit=";

/// The need whose compiler neither this host nor the step has.
pub(super) const BLOCKED: &str = "tester-packed-blocked=";

/// A step's need that is missing here.
#[derive(Debug)]
struct Blocked(String);
impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Blocked {}

/// A path of the workspace, relative to it, that keeps the tests from being unpacked.
#[derive(Debug)]
struct Unfit {
    path: PathBuf,
    cause: String,
}
impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.cause)
    }
}
impl std::error::Error for Unfit {}

/// What `run` names and the pack does not have.
#[derive(Debug)]
struct Absent(String);
impl std::fmt::Display for Absent {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} of `run` is missing", self.0)
    }
}
impl std::error::Error for Absent {}

#[cfg(test)]
fn cargo_binary(exe: &Path, split: Option<(&Path, &Path)>) -> io::Result<PathBuf> {
    // The test harness lives in Cargo's intermediates, either under deps/
    // or deeper in a per-package output directory. Only the target triple
    // (when present) and profile are shared with the final binary.
    let profile = exe
        .ancestors()
        .find(|p| {
            matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("deps" | "build")
            )
        })
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("missing Cargo profile directory"))?;
    let dir = match split {
        Some((build, target)) => {
            target.join(profile.strip_prefix(build).map_err(io::Error::other)?)
        }
        None => profile.to_owned(),
    };
    dir.join("hgl-ai-tester").canonicalize()
}

pub(in crate::exec) fn executable() -> io::Result<PathBuf> {
    #[cfg(test)]
    {
        // Cargo builds the binary alongside the integration targets. In
        // the packed layout it lives in bin/ next to the tests/ directory.
        let installed = Path::new("bin/hgl-ai-tester");
        if installed.is_file() {
            return installed.canonicalize();
        }
        let exe = std::env::current_exe()?.canonicalize()?;
        if let Some(build) = std::env::var_os("CARGO_BUILD_BUILD_DIR") {
            let target = std::env::var_os("CARGO_TARGET_DIR")
                .map_or_else(|| PathBuf::from("target"), PathBuf::from);
            cargo_binary(&exe, Some((&PathBuf::from(build).canonicalize()?, &target)))
        } else {
            cargo_binary(&exe, None)
        }
    }
    #[cfg(not(test))]
    std::env::current_exe()
}

#[test]
fn split_cargo_outputs_use_the_matching_target_and_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build = root.join("intermediates");
    let target = root.join("target");
    for (profile, harness) in [
        ("debug", "deps/test-hash"),
        ("release", "build/tester/hash/out/test-hash"),
        ("triple/debug", "build/tester/hash/out/test-hash"),
    ] {
        let binary = target.join(profile).join("hgl-ai-tester");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, []).unwrap();
        let exe = Path::new(profile).join(harness);
        assert_eq!(
            cargo_binary(&build.join(&exe), Some((&build, &target))).unwrap(),
            binary
        );
        assert_eq!(cargo_binary(&target.join(&exe), None).unwrap(), binary);
    }
}

/// `cwd` is the whole workspace.
#[cfg(all(test, feature = "integration"))]
pub(crate) fn command(
    cwd: &Path,
    script: &str,
    env: &BTreeMap<String, String>,
) -> io::Result<Command> {
    command_in(&executable()?, cwd, cwd, script, env, &[], false)
}

/// Run `script` by `program`, from `cwd`, a directory of the workspace `root`. `needs` are the compilers
/// that the step has to have of its own: how its reason names each, and the program.
pub(crate) fn command_in(
    program: &Path,
    root: &Path,
    cwd: &Path,
    script: &str,
    env: &BTreeMap<String, String>,
    needs: &[(String, String)],
    final_output_only: bool,
) -> io::Result<Command> {
    if env
        .keys()
        .any(|k| k.starts_with('-') || k.contains('=') || k.is_empty())
    {
        return Err(io::Error::other("invalid test variable"));
    }
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd)
        .arg(ARG)
        .arg(root)
        .arg(script)
        .arg(serde_json::to_string(env)?);
    if !needs.is_empty() || final_output_only {
        cmd.arg(serde_json::to_string(needs)?);
    }
    if final_output_only {
        cmd.arg(FINAL_OUTPUT_ONLY);
    }
    Ok(cmd)
}

/// The unpacked workspace. A path can be relative and free of `..` and still
/// lead out through a link, so the boundary holds for what a path resolves to. Its
/// device and inode tell it under another name.
struct Boundary(PathBuf, rustix::fs::Stat);

const DIRECTORY_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::DIRECTORY
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

fn search_flags() -> rustix::fs::OFlags {
    use rustix::fs::OFlags;

    // Traversal only requires search permission.
    #[cfg(target_os = "linux")]
    let search = OFlags::PATH;
    #[cfg(target_os = "macos")]
    let search = OFlags::from_bits_retain(libc::O_SEARCH as _);
    DIRECTORY_FLAGS | search
}

fn open_link_dir(parent: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<Option<OwnedFd>> {
    use rustix::{
        fs::{Mode, openat},
        io::Errno,
    };

    // ENOTDIR can mean that the directory was replaced by a link.
    match openat(parent, name, search_flags(), Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A resolved prefix. Cache directory identities without holding descriptors
/// for ancestors or for branches that the resolution has left.
struct Prefix {
    parent: Option<Rc<Self>>,
    dir: Option<rustix::fs::Stat>,
    inside: bool,
}

impl Prefix {
    fn reopen(&self, path: &Path) -> io::Result<OwnedFd> {
        use rustix::fs::{Mode, fstat, open, openat};

        let chain: Vec<_> =
            std::iter::successors(Some(self), |&prefix| prefix.parent.as_deref()).collect();
        let mut fd = open("/", search_flags(), Mode::empty())?;
        for (name, prefix) in path.iter().zip(chain.into_iter().rev()) {
            if name != "/" {
                fd = openat(&fd, name, search_flags(), Mode::empty())?;
            }
            prefix.verify(&fd)?;
        }
        Ok(fd)
    }

    fn verify(&self, fd: &OwnedFd) -> io::Result<()> {
        let actual = rustix::fs::fstat(fd)?;
        if self.dir.as_ref().is_some_and(|expected| {
            expected.st_dev == actual.st_dev && expected.st_ino == actual.st_ino
        }) {
            Ok(())
        } else {
            Err(io::Error::other("directory changed during link resolution"))
        }
    }
}

impl Boundary {
    fn new(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let meta = rustix::fs::lstat(&root)?;
        Ok(Self(root, meta))
    }

    fn is_workspace(&self, meta: &rustix::fs::Stat) -> bool {
        meta.st_dev == self.1.st_dev && meta.st_ino == self.1.st_ino
    }

    /// A path that `run` names, from its directory `cwd`. A missing one is named as
    /// the pack would have it: the builder may have left it out (hgl-ai#3897).
    fn named(&self, cwd: &Path, path: &str) -> io::Result<PathBuf> {
        self.resolve(&cwd.join(path)).map_err(|e| {
            use io::ErrorKind::{NotADirectory, NotFound};
            if !matches!(e.kind(), NotFound | NotADirectory) {
                return e;
            }
            let dir = cwd.strip_prefix(&self.0).unwrap_or(Path::new(""));
            io::Error::other(Absent(dir.join(path).display().to_string()))
        })
    }

    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        let real = path.canonicalize()?;
        if real.starts_with(&self.0) {
            Ok(real)
        } else {
            Err(io::Error::other("path leaves the test workspace"))
        }
    }

    /// Refuse a link that leads out. One already there would redirect an
    /// entry about to be unpacked, and one just unpacked would redirect a
    /// later use. A dangling link counts by where its target would be, and one
    /// that can lead nowhere is no danger.
    fn check_links(&self) -> io::Result<()> {
        self.walk_links(|_| {})
    }

    fn walk_links(&self, mut before_open: impl FnMut(&Path)) -> io::Result<()> {
        use rustix::fs::FileType;

        let mut dirs = vec![self.0.clone()];
        while let Some(dir) = dirs.pop() {
            before_open(&dir);
            let Some((fd, entries)) = self.open_dir(&dir)? else {
                continue;
            };
            for entry in entries {
                let entry = entry.map_err(|e| self.at(&dir, e.into()))?;
                let name = entry.file_name();
                if name == c"." || name == c".." {
                    continue;
                }
                let path = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
                match entry.file_type() {
                    FileType::Directory => dirs.push(path),
                    FileType::Symlink => self.check_link(&path).map_err(|e| self.at(&path, e))?,
                    FileType::Unknown
                        if self
                            .still_dir(&fd, name, &path)
                            .map_err(|e| self.at(&path, e))? =>
                    {
                        dirs.push(path);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn at(&self, path: &Path, error: io::Error) -> io::Error {
        let relative = path.strip_prefix(&self.0).unwrap();
        let name = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        let path = name.to_owned();
        let cause = error.to_string();
        io::Error::new(error.kind(), Unfit { path, cause })
    }

    fn open_dir(&self, dir: &Path) -> io::Result<Option<(OwnedFd, rustix::fs::Dir)>> {
        use rustix::{
            fs::{Dir, Mode, openat},
            io::Errno,
        };

        use rustix::fs::open;

        let mut names = dir.iter().skip(1).peekable();
        let mut path = PathBuf::from("/");
        let flags = if names.peek().is_some() {
            search_flags()
        } else {
            DIRECTORY_FLAGS
        };
        let mut fd = open("/", flags, Mode::empty()).map_err(|e| self.at(&self.0, e.into()))?;
        while let Some(name) = names.next() {
            path.push(name);
            let flags = if names.peek().is_some() {
                search_flags()
            } else {
                DIRECTORY_FLAGS
            };
            let reported = if path.starts_with(&self.0) {
                &path
            } else {
                &self.0
            };
            match openat(&fd, name, flags, Mode::empty()) {
                Ok(child) => fd = child,
                Err(e @ (Errno::NOENT | Errno::NOTDIR | Errno::LOOP))
                    if path != self.0 && path.starts_with(&self.0) =>
                {
                    let still_dir = self
                        .still_dir(&fd, name, &path)
                        .map_err(|e| self.at(&path, e))?;
                    if still_dir {
                        return Err(self.at(&path, e.into()));
                    }
                    return Ok(None);
                }
                Err(e) => return Err(self.at(reported, e.into())),
            }
        }

        let listing =
            rustix::io::fcntl_dupfd_cloexec(&fd, 0).map_err(|e| self.at(dir, e.into()))?;
        let entries = Dir::new(listing).map_err(|e| self.at(dir, e.into()))?;
        Ok(Some((fd, entries)))
    }

    fn still_dir(
        &self,
        parent: &OwnedFd,
        name: impl rustix::path::Arg,
        path: &Path,
    ) -> io::Result<bool> {
        use rustix::{
            fs::{AtFlags, FileType, statat},
            io::Errno,
        };

        let metadata = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT | Errno::NOTDIR) => return Ok(false),
            other => other?,
        };
        let kind = FileType::from_raw_mode(metadata.st_mode);
        if kind == FileType::Symlink {
            self.check_link(path)?;
        }
        Ok(kind == FileType::Directory)
    }

    /// Read where `link` leads, name by name, so that the system follows no link. A
    /// name that does not exist yet, or is below a file, stands for a file or directory
    /// that can still be made there. Each link is read once, and one that needs its own
    /// end leads nowhere, so no count is needed.
    fn check_link(&self, link: &Path) -> io::Result<()> {
        self.resolve_link(link, |_| {})
    }

    fn resolve_link(&self, link: &Path, mut before_access: impl FnMut(&Path)) -> io::Result<()> {
        use rustix::{
            fs::{AtFlags, FileType, Mode, fstat, open, openat, readlinkat, statat},
            io::Errno,
        };
        use std::path::Component;

        let root_fd = open("/", search_flags(), Mode::empty())?;
        let meta = fstat(&root_fd)?;
        // Retain the nearest directory even when its child is missing or a file.
        let mut current = Some(root_fd);
        let root = Rc::new(Prefix {
            inside: self.is_workspace(&meta),
            parent: None,
            dir: Some(meta),
        });
        let mut prefix = root.clone();
        let mut at = PathBuf::from("/");
        // Cache each link's resolved prefix. An unfinished link marks a cycle.
        let mut ends = BTreeMap::new();
        let mut rest = vec![(link.to_owned(), None)];
        while let Some((path, of)) = rest.pop() {
            let mut parts = path.components();
            let Some(part) = parts.next() else {
                if let Some(link) = of {
                    ends.insert(link, Some((at.clone(), prefix.clone())));
                }
                continue;
            };
            rest.push((parts.as_path().to_owned(), of));
            let name = match part {
                Component::RootDir => {
                    at = PathBuf::from("/");
                    if prefix.parent.is_some() {
                        current = None;
                    }
                    prefix = root.clone();
                    continue;
                }
                Component::ParentDir => {
                    if let Some(parent) = &prefix.parent {
                        if let Some(fd) = prefix.dir.as_ref().and(current.as_ref()) {
                            let above = openat(fd, "..", search_flags(), Mode::empty())?;
                            parent.verify(&above)?;
                            current = Some(above);
                        }
                        at.pop();
                        prefix = parent.clone();
                    }
                    continue;
                }
                Component::Normal(name) => name,
                _ => continue,
            };
            if current.is_none() && prefix.dir.is_some() {
                current = Some(prefix.reopen(&at)?);
            }
            at.push(name);
            let child = if let Some(parent) = prefix.dir.as_ref().and(current.as_ref()) {
                match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(meta) => match FileType::from_raw_mode(meta.st_mode) {
                        FileType::Symlink => {
                            before_access(&at);
                            match readlinkat(parent, name, Vec::new()) {
                                Ok(target) => {
                                    match ends.get(&at) {
                                        Some(Some((end, resolved))) => {
                                            at = end.clone();
                                            prefix = Rc::clone(resolved);
                                            current = None;
                                        }
                                        Some(None) => return Ok(()),
                                        None => {
                                            let target =
                                                std::ffi::OsStr::from_bytes(target.as_bytes());
                                            ends.insert(at.clone(), None);
                                            let link = at.clone();
                                            at.pop();
                                            rest.push((target.into(), Some(link)));
                                        }
                                    }
                                    continue;
                                }
                                Err(Errno::NOENT) => None,
                                Err(Errno::INVAL) => {
                                    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                                        Ok(meta) => match FileType::from_raw_mode(meta.st_mode) {
                                            FileType::Directory => open_link_dir(parent, name)?,
                                            FileType::Symlink => return Err(Errno::INVAL.into()),
                                            _ => None,
                                        },
                                        Err(Errno::NOENT) => None,
                                        Err(e) => return Err(e.into()),
                                    }
                                }
                                Err(e) => return Err(e.into()),
                            }
                        }
                        FileType::Directory => {
                            before_access(&at);
                            open_link_dir(parent, name)?
                        }
                        _ => None,
                    },
                    Err(Errno::NOENT) => None,
                    // The name alone is too long, so nothing can have it.
                    Err(Errno::NAMETOOLONG) => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            } else {
                None
            };
            let dir = child.as_ref().map(fstat).transpose()?;
            if child.is_some() {
                current = child;
            }
            let inside = prefix.inside || dir.as_ref().is_some_and(|meta| self.is_workspace(meta));
            prefix = Rc::new(Prefix {
                parent: Some(prefix),
                dir,
                inside,
            });
        }
        if prefix.inside {
            Ok(())
        } else {
            Err(io::Error::other("link leaves the test workspace"))
        }
    }
}

fn status_code(status: ExitStatus) -> u8 {
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    code as u8
}

fn reraise_signal(status: ExitStatus) -> Option<i32> {
    (status.signal() == Some(libc::SIGKILL)).then_some(libc::SIGKILL)
}

/// Whether a program of `commands`, which follow from `cwd`, can still find the compiler
/// `tool`. What is not unpacked or made yet can have it.
fn finds_later(
    commands: &[Vec<String>],
    boundary: &Boundary,
    cwd: &Path,
    tool: &str,
    search: &std::ffi::OsStr,
) -> bool {
    let mut cwd = cwd.to_owned();
    for command in commands {
        match command[0].as_str() {
            "tar" => return true,
            "cd" => match boundary.resolve(&cwd.join(&command[1])) {
                Ok(dir) => cwd = dir,
                Err(_) => return true,
            },
            _ if !super::super::apple::lacks(tool, search, Some(&cwd)) => return true,
            _ => {}
        }
    }
    false
}

fn execute() -> io::Result<ExitStatus> {
    use std::io::{Read, Write};
    // This helper only runs once cap has installed its signal handlers.
    // Wait for the owner to authorize the pack before launching any child.
    io::stdout().write_all(THERE)?;
    io::stdout().flush()?;
    let mut start = [0; 4];
    io::stdin().read_exact(&mut start)?;
    if &start != b"run\n" {
        return Err(io::Error::other("missing test permit"));
    }
    let mut args = std::env::args_os().skip(2);
    let root = args
        .next()
        .ok_or_else(|| io::Error::other("missing workspace"))?;
    let boundary = Boundary::new(Path::new(&root))?;
    let mut args = args.map(|a| {
        a.into_string()
            .map_err(|_| io::Error::other("invalid argument"))
    });
    let script = args
        .next()
        .ok_or_else(|| io::Error::other("missing command"))??;
    let env: BTreeMap<String, String> = serde_json::from_str(
        &args
            .next()
            .ok_or_else(|| io::Error::other("missing environment"))??,
    )?;
    let mut needs: Vec<(String, String)> = match args.next() {
        Some(needs) => serde_json::from_str(&needs?)?,
        None => Vec::new(),
    };
    let final_output_only = match args.next().transpose()?.as_deref() {
        None => false,
        Some(FINAL_OUTPUT_ONLY) => true,
        Some(_) => return Err(io::Error::other("invalid packed output mode")),
    };
    let mut cwd = boundary.resolve(&std::env::current_dir()?)?;
    let commands = super::super::local::packed_command(&script)?;
    for (index, command) in commands.iter().enumerate() {
        let program = match command[0].as_str() {
            "cd" => {
                cwd = boundary.named(&cwd, &command[1])?;
                if !cwd.is_dir() {
                    return Err(io::Error::other(Absent(format!(
                        "the directory {}",
                        command[1]
                    ))));
                }
                continue;
            }
            "tar" => {
                boundary.named(&cwd, &command[2])?;
                boundary.check_links()?;
                PathBuf::from(TAR)
            }
            path => {
                // Keep the name given: a program can go by its own link.
                let program = cwd.join(path);
                boundary.named(&cwd, path)?;
                // A need is the step's, and nothing says which program has it: one that
                // finds the compiler is enough.
                let search = Path::new(env.get("PATH").map_or("", String::as_str)).as_os_str();
                needs.retain(|(_, tool)| super::super::apple::lacks(tool, search, Some(&cwd)));
                let rest = &commands[index + 1..];
                let lost = needs
                    .iter()
                    .find(|(_, tool)| !finds_later(rest, &boundary, &cwd, tool, search));
                if let Some((need, _)) = lost {
                    return Err(io::Error::other(Blocked(need.clone())));
                }
                program
            }
        };
        let last = index + 1 == commands.len();
        let mut child = Command::new(program);
        // Separate the streams before setup can consume any of the log
        // budget or leave a writer running alongside the selected program.
        if final_output_only && !last {
            child.stdout(Stdio::null()).stderr(Stdio::null());
        } else {
            child.stderr(Stdio::from(io::stdout().as_fd().try_clone_to_owned()?));
        }
        let mut child = child
            .args(&command[1..])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .env_clear()
            .envs(&env)
            .env(
                crate::container::NONCE_ENV,
                std::env::var_os(crate::container::NONCE_ENV).unwrap_or_default(),
            )
            .spawn()
            .map_err(|e| io::Error::other(format!("{}: {e}", command[0])))?;
        if last {
            eprintln!("{FINAL_STARTED}");
        }
        let status = child.wait()?;
        if !status.success() {
            if command[0] == "tar" {
                return Err(io::Error::other("could not unpack tests"));
            }
            return Ok(status);
        }
        if command[0] == "tar" {
            boundary.check_links()?;
        }
    }
    Ok(ExitStatus::from_raw(0))
}

pub fn run() -> ExitCode {
    match execute() {
        Ok(status) => {
            let code = status_code(status);
            eprintln!("{EXIT}{code}");
            // Preserve the distinction in cap's wait result: an ordinary exit
            // 137 must stay an ordinary exit, while SIGKILL stays SIGKILL.
            if let Some(sig) = reraise_signal(status) {
                // SAFETY: raise targets only this launcher, after its writes completed.
                unsafe { libc::raise(sig) };
            }
            ExitCode::from(code)
        }
        Err(e) => {
            let mark = match e.get_ref() {
                Some(e) if e.is::<Absent>() => ABSENT,
                Some(e) if e.is::<Blocked>() => BLOCKED,
                _ => REFUSED,
            };
            if let Some(Unfit { path, cause }) = e.get_ref().and_then(|e| e.downcast_ref()) {
                eprintln!(
                    "{UNFIT}{}",
                    serde_json::json!([path.as_os_str().as_bytes(), cause])
                );
            }
            eprintln!("{mark}{}", crate::redact::single_line(&e.to_string(), 240));
            ExitCode::from(125)
        }
    }
}

#[test]
fn walk_rechecks_a_listed_directory_before_opening_it() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    let boundary = {
        fs::create_dir_all(root.join("parent")).unwrap();
        Boundary::new(&root).unwrap()
    };
    let dir = boundary.0.join("parent/work");
    for replacement in [None, Some("file"), Some(".."), Some("../../..")] {
        fs::create_dir(&dir).unwrap();
        let result = boundary.walk_links(|path| {
            if path == dir {
                fs::remove_dir(path).unwrap();
                match replacement {
                    None => {}
                    Some("file") => fs::write(path, []).unwrap(),
                    Some(target) => symlink(target, path).unwrap(),
                }
            }
        });
        match replacement {
            None => result.unwrap(),
            Some("../../..") => {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "parent/work: link leaves the test workspace"
                );
                fs::remove_file(&dir).unwrap();
            }
            Some(_) => {
                result.unwrap();
                fs::remove_file(&dir).unwrap();
            }
        }
    }
}

#[test]
fn walk_rechecks_an_ancestor_before_opening_a_listed_child() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    let sibling = tmp.path().join("sibling");
    fs::create_dir_all(root.join("parent/work")).unwrap();
    fs::create_dir_all(sibling.join("work")).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    let parent = boundary.0.join("parent");
    let child = parent.join("work");
    let error = boundary
        .walk_links(|path| {
            if path == child {
                fs::rename(&parent, root.join("renamed")).unwrap();
                symlink("../sibling", &parent).unwrap();
            }
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "parent: link leaves the test workspace");
}

#[test]
fn link_resolution_rejects_an_ancestor_replaced_after_classification() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    fs::create_dir_all(root.join("parent")).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    let parent = boundary.0.join("parent");
    let link = parent.join("link");
    symlink("missing", &link).unwrap();

    let mut replaced = false;
    let result = boundary.resolve_link(&link, |path| {
        if path == parent {
            fs::rename(&parent, boundary.0.join("renamed")).unwrap();
            symlink("renamed", &parent).unwrap();
            replaced = true;
        }
    });
    assert!(replaced);
    assert!(result.is_err());
}

#[test]
fn link_resolution_allows_a_link_to_disappear_after_classification() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    fs::create_dir(&root).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    let link = boundary.0.join("link");
    for replace_with_file in [false, true] {
        symlink("../outside", &link).unwrap();
        let mut changed = false;
        boundary
            .resolve_link(&link, |path| {
                if path == link {
                    fs::remove_file(path).unwrap();
                    if replace_with_file {
                        fs::write(path, []).unwrap();
                    }
                    changed = true;
                }
            })
            .unwrap();
        assert!(changed);
    }
}

#[test]
fn walk_can_list_a_readable_directory_without_search_permission() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    let child = root.join("child");
    fs::create_dir_all(&child).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    fs::set_permissions(&child, fs::Permissions::from_mode(0o400)).unwrap();
    let result = boundary.check_links();
    fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
}

/// hgl-ai#7509: a link through a file, which a test had left, stopped the next step.
#[test]
fn a_link_that_leads_nowhere_stops_no_step_and_one_that_leads_out_is_named() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    fs::create_dir_all(root.join("left")).unwrap();
    fs::create_dir(tmp.path().join("outside")).unwrap();
    fs::write(root.join("left/file"), []).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    let long = "x".repeat(300);
    for (name, target) in [
        ("nothing", "none"),
        ("through", "file/none"),
        ("through-up", "file/../none"),
        ("self", "self"),
        ("one", "two/more"),
        ("two", "./one"),
        ("to-loop", "one/../../.."),
        ("long", &long),
        ("inside", ".."),
    ] {
        symlink(target, root.join("left").join(name)).unwrap();
    }
    boundary.check_links().unwrap();
    let link = root.join("left/away");
    for target in ["../../outside", "../../none", "file/../../../none"] {
        symlink(target, &link).unwrap();
        let error = boundary.check_links().unwrap_err();
        let Unfit { path, cause } = error.get_ref().unwrap().downcast_ref().unwrap();
        assert_eq!(path, Path::new("left/away"), "{target}");
        assert_eq!(cause, "link leaves the test workspace", "{target}");
        fs::remove_file(&link).unwrap();
    }
}

/// macOS folds case, and a link can spell the workspace in another one.
#[test]
fn a_link_is_inside_by_the_identity_of_the_workspace() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let at = tmp.path().canonicalize().unwrap();
    let (root, other) = (at.join("pack"), at.join("PACK"));
    fs::create_dir(&root).unwrap();
    let folds = other.symlink_metadata().is_ok();
    let boundary = Boundary::new(&root).unwrap();
    for (target, inside) in [
        (other.clone(), folds),
        (other.join("missing/file"), folds),
        (other.join("../outside"), false),
    ] {
        let link = root.join("link");
        symlink(&target, &link).unwrap();
        assert_eq!(boundary.check_links().is_ok(), inside, "{target:?}");
        fs::remove_file(&link).unwrap();
    }
    // The same directory by another name, on any file system.
    let moved = at.join("moved");
    fs::rename(&root, &moved).unwrap();
    let link = at.join("link");
    symlink(moved.join("missing/file"), &link).unwrap();
    boundary.check_link(&link).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(at.join("outside"), &link).unwrap();
    assert!(boundary.check_link(&link).is_err());
}

#[test]
fn a_link_is_followed_past_the_longest_path_of_the_system() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    let limit = libc::PATH_MAX as usize;
    let tmp = tempfile::tempdir().unwrap();
    let at = tmp.path().canonicalize().unwrap();
    let root = at.join("pack");
    fs::create_dir(&root).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    let chain = |name: &str, len: usize| {
        let part = name.repeat(100);
        vec![part; len / 101].join("/")
    };
    // Nothing is there. Each name and the target are short enough, the whole path is not.
    let mut target = chain("m", limit - 110) + "/";
    target += &"m".repeat(limit - 2 - target.len());
    assert!(root.as_os_str().len() + target.len() > limit);
    symlink(target, root.join("missing")).unwrap();
    boundary.check_links().unwrap();
    // Two directories, each with a short path, and then one below the other.
    let (upper, lower) = (chain("u", limit * 3 / 5), chain("l", limit * 3 / 5));
    fs::create_dir_all(root.join(&upper)).unwrap();
    fs::create_dir_all(at.join(&lower)).unwrap();
    symlink(at.join("outside"), at.join(&lower).join("out")).unwrap();
    symlink(&root, at.join(&lower).join("in")).unwrap();
    let top = "l".repeat(100);
    let (short, deep) = (at.join(&top), root.join(&upper).join(&top));
    symlink(&upper, root.join("upper")).unwrap();
    let cases = [("in", true), ("out", false), ("none", true)];
    for (name, _) in cases {
        symlink(format!("upper/{lower}/{name}"), root.join(name)).unwrap();
    }
    // A path leads through a directory that can be searched and not listed.
    let set =
        |dir: &Path, mode| fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    let below: Vec<_> = at.join(&lower).ancestors().map(Path::to_owned).collect();
    let below = below.iter().take_while(|dir| **dir != short);
    let below: Vec<_> = below.collect();
    let mut got = Vec::new();
    for mode in [0o700, 0o100] {
        below.iter().for_each(|dir| set(dir, mode));
        fs::rename(&short, &deep).unwrap();
        set(&deep, mode);
        set(deep.parent().unwrap(), mode);
        for (name, inside) in cases {
            let ends = boundary.check_link(&root.join(name));
            got.push((mode, name, inside, ends));
        }
        // Back to where each path is short, and open, so that all can be removed.
        set(deep.parent().unwrap(), 0o700);
        set(&deep, 0o700);
        fs::rename(&deep, &short).unwrap();
        below.iter().rev().for_each(|dir| set(dir, 0o700));
    }
    for (mode, name, inside, ends) in got {
        assert_eq!(ends.is_ok(), inside, "{mode:o} {name}: {ends:?}");
    }
}

#[test]
fn walk_requires_a_workspace_directory() {
    use std::{fs, os::unix::fs::symlink};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("pack");
    fs::create_dir(&root).unwrap();
    let boundary = Boundary::new(&root).unwrap();
    fs::remove_dir(&root).unwrap();
    fs::write(&root, []).unwrap();
    let error = boundary.check_links().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
    assert!(error.to_string().starts_with(".: "));
    fs::remove_file(&root).unwrap();
    assert_eq!(
        boundary.check_links().unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    symlink(tmp.path(), &root).unwrap();
    let error = boundary.check_links().unwrap_err();
    assert!(error.to_string().starts_with(".: "));
}

#[test]
fn normal_exit_137_is_not_re_raised_as_sigkill() {
    let got = |raw| {
        let status = ExitStatus::from_raw(raw);
        (status_code(status), reraise_signal(status))
    };
    assert_eq!(got(137 << 8), (137, None));
    assert_eq!(got(libc::SIGKILL), (137, Some(libc::SIGKILL)));
    assert_eq!(got(libc::SIGTERM), (143, None));
}

crate::integration_items!("src_exec_launch_packed.rs");
