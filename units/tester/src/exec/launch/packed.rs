//! Trusted launcher inside cap. Only this process writes execution evidence
//! on stderr. Each child inherits the bounded output pipe on both streams.
use std::{
    collections::BTreeMap,
    io,
    os::{fd::AsFd, unix::process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

pub const ARG: &str = "--tester-exec-packed";
/// The program that unpacks a packed step's tests: no search of `PATH` finds it.
pub const TAR: &str = "/usr/bin/tar";
pub(super) const EXIT: &str = "tester-packed-exit=";
/// Why no program ran to its end, on one line.
pub(super) const REFUSED: &str = "tester-packed-refused=";
/// The same, where `run` names what the pack does not have. No host can start it.
pub(super) const ABSENT: &str = "tester-packed-absent=";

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

fn executable() -> io::Result<PathBuf> {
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
    command_in(cwd, cwd, script, env)
}

/// Run `script` from `cwd`, a directory of the workspace `root`.
pub(crate) fn command_in(
    root: &Path,
    cwd: &Path,
    script: &str,
    env: &BTreeMap<String, String>,
) -> io::Result<Command> {
    if env
        .keys()
        .any(|k| k.starts_with('-') || k.contains('=') || k.is_empty())
    {
        return Err(io::Error::other("invalid test variable"));
    }
    let mut cmd = Command::new(executable()?);
    cmd.current_dir(cwd)
        .arg(ARG)
        .arg(root)
        .arg(script)
        .arg(serde_json::to_string(env)?);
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
    /// later use. A dangling link counts by where its target would be.
    fn check_links(&self) -> io::Result<()> {
        let mut dirs = vec![self.0.clone()];
        let mut ends = Ends::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    dirs.push(entry.path());
                } else if kind.is_symlink() {
                    match self.resolve(&entry.path()) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            self.check_dangling(&entry.path(), &mut ends)?;
                        }
                        other => drop(other?),
                    }
                }
            }
        }
        Ok(())
    }

    /// Follow `link` by hand. A name that does not exist yet stands for a
    /// file or directory that can still be made there. Each link is followed
    /// once, and one that needs its own end has none, so no count is needed.
    fn check_dangling(&self, link: &Path, ends: &mut Ends) -> io::Result<()> {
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
                    Some(None) => return Err(io::Error::other("link leads to itself")),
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
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                    ) => {}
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

fn execute() -> io::Result<u8> {
    use std::io::{Read, Write};
    // This helper only runs once cap has installed its signal handlers.
    // Wait for the owner to authorize the pack before launching any child.
    io::stdout().write_all(b"R")?;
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
    let mut cwd = boundary.resolve(&std::env::current_dir()?)?;
    for command in super::super::local::packed_command(&script)? {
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
                program
            }
        };
        let status = Command::new(program)
            .args(&command[1..])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .env_clear()
            .envs(&env)
            .env(
                crate::container::NONCE_ENV,
                std::env::var_os(crate::container::NONCE_ENV).unwrap_or_default(),
            )
            .stderr(Stdio::from(io::stdout().as_fd().try_clone_to_owned()?))
            .status()
            .map_err(|e| io::Error::other(format!("{}: {e}", command[0])))?;
        if !status.success() {
            if command[0] == "tar" {
                return Err(io::Error::other("could not unpack tests"));
            }
            return Ok(status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
                as u8);
        }
        if command[0] == "tar" {
            boundary.check_links()?;
        }
    }
    Ok(0)
}

pub fn run() -> ExitCode {
    match execute() {
        Ok(code) => {
            eprintln!("{EXIT}{code}");
            ExitCode::from(code)
        }
        Err(e) => {
            let absent = e.get_ref().is_some_and(|e| e.is::<Absent>());
            eprintln!(
                "{}{}",
                if absent { ABSENT } else { REFUSED },
                crate::redact::single_line(&e.to_string(), 240)
            );
            ExitCode::from(125)
        }
    }
}

#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::{
        cap::{CapSpec, Method},
        exec::{Cancel, StepRun, launch::Launcher},
    };
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    struct Pack {
        dir: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Pack {
        /// A workspace beside a directory with a program of its own. Each
        /// program leaves `ran` in its working directory.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path().canonicalize().unwrap();
            let (root, outside) = (at.join("pack"), at.join("outside"));
            for base in [&root.join("units/demo"), &outside] {
                fs::create_dir_all(base.join("tests")).unwrap();
                let program = base.join("tests/check");
                fs::write(&program, "#!/bin/sh\ntouch ran\n").unwrap();
                fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
            }
            fs::create_dir(root.join("artifacts")).unwrap();
            Self { dir, root, outside }
        }

        fn archive(&self, from: &Path, name: &str, entries: &[&str]) {
            let mut tar = Command::new("/usr/bin/tar");
            tar.current_dir(from)
                .arg("-cf")
                .arg(self.root.join("artifacts").join(name))
                .args(entries);
            let made = super::super::start_child(&mut tar).and_then(|mut child| child.wait());
            assert!(made.unwrap().success());
        }

        fn run(&self, script: &str) -> StepRun {
            let launcher = Launcher::recorded(self.dir.path().join("records"), Method::Rlimit);
            let mut launch = launcher.start("step", &[&self.root]).unwrap();
            launch.packed = true;
            launch.run_piped(
                &command(&self.root, script, &Default::default()).unwrap(),
                CapSpec::new(1 << 30),
                &self.dir.path().join("log"),
                &Cancel::default(),
            )
        }

        fn refused(&self, script: &str) {
            let run = self.run(script);
            assert!(
                run.launched.is_none() && run.exit.is_none() && run.error.is_some(),
                "{script}: {run:?}"
            );
            for dir in [&self.outside, &self.root, &self.root.join("units/demo")] {
                assert!(!dir.join("ran").exists(), "{script}: ran in {dir:?}");
            }
        }
    }

    #[test]
    fn links_out_of_the_workspace_cannot_supply_a_directory_or_program() {
        let p = Pack::new();
        symlink(&p.outside, p.root.join("away")).unwrap();
        symlink("../outside/tests/check", p.root.join("program")).unwrap();
        for script in ["cd ./away && tests/check", "away/tests/check", "./program"] {
            p.refused(script);
        }
    }

    /// hgl-ai#3897: the builder left a tar out, and nobody could tell which.
    #[test]
    fn a_file_of_run_that_is_missing_is_named() {
        let p = Pack::new();
        let missing =
            |path: &str| format!("test command could not start: {path} of `run` is missing");
        for (script, path) in [
            (
                "tar -xf artifacts/build/tests.tar && cd units/demo && tests/check",
                "artifacts/build/tests.tar",
            ),
            ("cd units/other && tests/check", "units/other"),
            (
                "cd units/demo/tests/check && tests/check",
                "the directory units/demo/tests/check",
            ),
            ("units/demo/tests/check/more", "units/demo/tests/check/more"),
            (
                "cd units/demo && tests/gone --list",
                "units/demo/tests/gone",
            ),
            ("units/demo/tests/gone", "units/demo/tests/gone"),
        ] {
            let run = p.run(script);
            assert_eq!(run.error, Some(missing(path)), "{script}");
            assert!(run.absent, "{script}");
            p.refused(script);
        }
        // It is there, and what it needs is not.
        let program = p.root.join("units/demo/tests/check");
        fs::write(&program, "#!/no/such/shell\n").unwrap();
        let run = p.run("units/demo/tests/check");
        assert!(!run.absent);
        let error = run.error.unwrap();
        let start = "test command could not start: units/demo/tests/check: ";
        assert!(error.starts_with(start), "{error}");
        // A program's own words are no evidence.
        let fake = "#!/bin/sh\necho tester-packed-absent=fake >&2\nexit 125\n";
        fs::write(&program, fake).unwrap();
        let run = p.run("units/demo/tests/check");
        assert_eq!((run.exit, run.error, run.absent), (Some(125), None, false));
    }

    #[test]
    fn unpacking_stays_in_the_workspace() {
        let p = Pack::new();
        // Each archive unpacks a link that leads out, one of them dangling.
        for (name, target) in [
            ("abs", p.outside.as_path()),
            ("up", Path::new("../missing")),
        ] {
            symlink(target, p.root.join("link")).unwrap();
            p.archive(&p.root, name, &["link"]);
            fs::remove_file(p.root.join("link")).unwrap();
            p.refused(&format!(
                "tar -xf artifacts/{name} && units/demo/tests/check"
            ));
            fs::remove_file(p.root.join("link")).unwrap();
        }
        // A link already there must not redirect the entries below its name.
        let source = p.dir.path().join("source");
        fs::create_dir_all(source.join("link")).unwrap();
        fs::write(source.join("link/planted"), []).unwrap();
        p.archive(&source, "below", &["link/planted"]);
        symlink(&p.outside, p.root.join("link")).unwrap();
        p.refused("tar -xf artifacts/below && units/demo/tests/check");
        assert!(!p.outside.join("planted").exists());
    }

    #[test]
    fn a_start_in_flight_cannot_keep_a_written_program_busy() {
        use super::super::{STARTING, start_child};
        use std::{io::Read, os::unix::process::CommandExt};
        let p = Pack::new();
        let program = p.root.join("units/demo/tests/check");
        let writer = fs::OpenOptions::new().append(true).open(&program);
        let (mut forked, tell) = io::pipe().unwrap();
        let (wait, go) = io::pipe().unwrap();
        std::thread::scope(|s| {
            // A child that stays between its fork and its exec until told.
            s.spawn(|| {
                let mut child = Command::new("/bin/sh");
                child.args(["-c", ":"]);
                // SAFETY: read and write are async signal safe.
                unsafe {
                    child.pre_exec(move || {
                        rustix::io::write(&tell, b"f")?;
                        rustix::io::read(&wait, &mut [0])?;
                        Ok(())
                    });
                }
                assert!(start_child(&mut child).unwrap().wait().unwrap().success());
            });
            forked.read_exact(&mut [0]).unwrap();
            drop(writer);
            let started = Command::new(&program).current_dir(&p.outside).status();
            // The next start waits for this lock.
            let in_flight = STARTING.try_write().is_err();
            // The child holds its own end of `go`: tell it before any assertion.
            rustix::io::write(&go, b"g").unwrap();
            assert!(in_flight);
            if cfg!(target_os = "linux") {
                let busy = started.unwrap_err();
                assert_eq!(busy.kind(), io::ErrorKind::ExecutableFileBusy);
            }
            let run = p.run("cd units/demo && tests/check");
            assert_eq!(run.exit, Some(0), "{run:?}");
        });
        assert!(p.root.join("units/demo/ran").is_file());
    }

    /// `spawn` can return before the exec has closed the child's files (hgl-ai#3753).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_holds_no_written_program_when_it_execs() {
        use super::super::{STARTING, let_go_of_writers, start_child};
        use std::{io::Read, os::unix::process::CommandExt};
        let p = Pack::new();
        let program = p.root.join("units/demo/tests/check");
        let writer = fs::OpenOptions::new().append(true).open(&program);
        let (mut forked, tell) = io::pipe().unwrap();
        let (wait, go) = io::pipe().unwrap();
        let mut child = Command::new("/bin/sh");
        child.args(["-c", ":"]);
        let_go_of_writers(&mut child);
        // SAFETY: read and write are async signal safe.
        unsafe {
            child.pre_exec(move || {
                rustix::io::write(&tell, b"f")?;
                rustix::io::read(&wait, &mut [0])?;
                Ok(())
            });
        }
        std::thread::scope(|s| {
            // It stays between its last step and its exec until told. Until then it has a
            // copy of each file open at its fork. A start in flight would wait for its
            // own pipe to close there, and the start below for that one, without end.
            let alone = STARTING.write().unwrap_or_else(|e| e.into_inner());
            let held = s.spawn(move || child.spawn().unwrap().wait().unwrap());
            forked.read_exact(&mut [0]).unwrap();
            drop(alone);
            drop(writer);
            let mut run = Command::new(&program);
            let started = start_child(run.current_dir(&p.outside)).and_then(|mut c| c.wait());
            // The child holds its own end of `go`: tell it before any assertion.
            rustix::io::write(&go, b"g").unwrap();
            assert!(held.join().unwrap().success());
            assert!(started.unwrap().success());
        });
    }

    #[test]
    fn a_dangling_link_counts_by_where_its_target_would_be() {
        let p = Pack::new();
        let boundary = Boundary::new(&p.root).unwrap();
        let demo = p.root.join("units/demo");
        symlink(p.root.join("later"), demo.join("later")).unwrap();
        let link = demo.join("link");
        // Below `later` the parent is that of the target, not of the link.
        for (target, inside) in [
            (p.root.join("new/file"), true),
            (p.root.join("../pack/new"), true),
            (PathBuf::from("later/new"), true),
            (PathBuf::from("later/../new"), true),
            (PathBuf::from("later/../../new"), false),
            (PathBuf::from("../../../new"), false),
            (p.outside.join("new"), false),
            (PathBuf::from("link/new"), false),
            (PathBuf::from("new/../link"), false),
            (PathBuf::from("later/../units/demo/later"), true),
        ] {
            symlink(&target, &link).unwrap();
            let got = boundary.check_dangling(&link, &mut Ends::new());
            assert_eq!(got.is_ok(), inside, "{target:?}: {got:?}");
            fs::remove_file(&link).unwrap();
        }
        // A long chain has an end. Each link names the one before it twice,
        // so following every mention would never finish.
        symlink("new", demo.join("l0")).unwrap();
        for n in 1..100 {
            let target = format!("missing/../l{0}/../l{0}", n - 1);
            symlink(target, demo.join(format!("l{n}"))).unwrap();
        }
        boundary.check_links().unwrap();
        // The archive can supply what an absolute link of the pack waits for.
        let source = p.dir.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("later"), []).unwrap();
        p.archive(&source, "late", &["later"]);
        let run = p.run("tar -xf artifacts/late && units/demo/tests/check");
        assert_eq!(run.exit, Some(0), "{run:?}");
    }

    #[test]
    fn links_within_the_workspace_still_run() {
        let p = Pack::new();
        symlink("demo", p.root.join("units/alias")).unwrap();
        symlink("tests/check", p.root.join("units/demo/program")).unwrap();
        symlink("later", p.root.join("units/demo/dangling")).unwrap();
        p.archive(&p.root, "all", &["units"]);
        fs::remove_dir_all(p.root.join("units")).unwrap();
        let run = p.run("tar -xf artifacts/all && cd units/alias && ./program && tests/check");
        assert_eq!(run.exit, Some(0), "{run:?}");
        assert!(run.launched.is_some());
        assert!(p.root.join("units/demo/ran").is_file());
    }
}
