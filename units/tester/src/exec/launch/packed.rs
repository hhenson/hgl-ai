//! Trusted launcher inside cap. Only this process writes execution evidence
//! on stderr. Named findings reserve the bounded output pipe for the final child.
use std::{
    collections::BTreeMap,
    io,
    os::{
        fd::AsFd,
        unix::{ffi::OsStrExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus, Stdio},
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

/// The path of the workspace that it was refused for and the cause, as JSON, before that line.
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
    path: String,
    cause: String,
}
impl std::fmt::Display for Unfit {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.cause)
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
/// lead out through a link, so the boundary holds for what a path resolves to.
struct Boundary(PathBuf);

/// Where each link followed by hand ends; `None` while that is not known.
type Ends = BTreeMap<PathBuf, Option<PathBuf>>;

impl Boundary {
    fn new(root: &Path) -> io::Result<Self> {
        Ok(Self(root.canonicalize()?))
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
        let mut ends = Ends::new();
        while let Some(dir) = dirs.pop() {
            before_open(&dir);
            let Some(entries) = self
                .open_dir(&dir, &mut ends)
                .map_err(|e| self.at(&dir, e))?
            else {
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
                    FileType::Symlink => self
                        .check_link(&path, &mut ends)
                        .map_err(|e| self.at(&path, e))?,
                    FileType::Unknown
                        if self
                            .still_dir(&path, &mut ends)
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
        let path = name.display().to_string();
        let cause = error.to_string();
        io::Error::new(error.kind(), Unfit { path, cause })
    }

    fn open_dir(&self, dir: &Path, ends: &mut Ends) -> io::Result<Option<rustix::fs::Dir>> {
        use rustix::{
            fs::{Dir, Mode, OFlags, open},
            io::Errno,
        };

        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match open(dir, flags, Mode::empty()) {
            Ok(fd) => Ok(Some(Dir::new(fd)?)),
            // A replaced child can give ELOOP or ENOTDIR for a link.
            Err(e @ (Errno::NOENT | Errno::NOTDIR | Errno::LOOP)) if dir != self.0 => {
                if self.still_dir(dir, ends)? {
                    return Err(e.into());
                }
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn still_dir(&self, path: &Path, ends: &mut Ends) -> io::Result<bool> {
        let metadata = match std::fs::symlink_metadata(path) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false);
            }
            other => other?,
        };
        if metadata.is_symlink() {
            self.check_link(path, ends)?;
        }
        Ok(metadata.is_dir())
    }

    /// Read where `link` leads, name by name, so that the system follows no link. A
    /// name that does not exist yet, or is below a file, stands for a file or directory
    /// that can still be made there. Each link is read once, and one that needs its own
    /// end leads nowhere, so no count is needed.
    fn check_link(&self, link: &Path, ends: &mut Ends) -> io::Result<()> {
        use std::path::Component;
        let mut at = PathBuf::new();
        // What is left of each path, and the link whose target it is.
        let mut rest = vec![(link.to_owned(), None)];
        while let Some((path, of)) = rest.pop() {
            let mut parts = path.components();
            let Some(part) = parts.next() else {
                if let Some(link) = of {
                    ends.insert(link, Some(at.clone()));
                }
                continue;
            };
            rest.push((parts.as_path().to_owned(), of));
            match part {
                Component::ParentDir => drop(at.pop()),
                Component::CurDir => {}
                part => at.push(part),
            }
            if !matches!(part, Component::Normal(_)) {
                continue;
            }
            match std::fs::read_link(&at) {
                Ok(target) => match ends.get(&at) {
                    Some(Some(end)) => at = end.clone(),
                    // Without an end, neither has any link that is still open here.
                    Some(None) => return Ok(()),
                    None => {
                        ends.insert(at.clone(), None);
                        let link = at.clone();
                        at.pop();
                        rest.push((target, Some(link)));
                    }
                },
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::NotADirectory
                            | io::ErrorKind::InvalidInput
                    ) => {}
                // No file system here can hold this name.
                Err(e)
                    if e.raw_os_error() == Some(libc::ENAMETOOLONG)
                        && part.as_os_str().len() > 255 =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        if at.starts_with(&self.0) {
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
                eprintln!("{UNFIT}{}", serde_json::json!([path, cause]));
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
        assert_eq!(path, "left/away", "{target}");
        assert_eq!(cause, "link leaves the test workspace", "{target}");
        fs::remove_file(&link).unwrap();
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
