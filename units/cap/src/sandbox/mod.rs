//! The caller selects the worker's tree and binding. No login-wide grant.
use crate::{
    CapChild,
    seatbelt::{self, Role},
};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
mod linux;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Profile {
    Seat,
    Implementor,
    Reviewer,
    TestWriter,
    Debugger,
    #[value(alias = "builder", alias = "builder-step")]
    Build,
    #[value(alias = "tester")]
    Test,
    Fetch,
}

impl Profile {
    fn role(self) -> Role {
        match self {
            Self::Build | Self::Test => Role::BuilderStep,
            Self::Fetch => Role::Fetch,
            _ => Role::Seat,
        }
    }
}

pub fn executable(name: &OsStr) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut error = io::ErrorKind::NotFound;
    let check = |path: &Path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let program = Path::new(name);
    if program.file_name() == Some(name) {
        let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if check(&candidate) {
                return std::path::absolute(candidate);
            }
            if candidate.exists() {
                error = io::ErrorKind::PermissionDenied;
            }
        }
    } else if check(program) {
        return std::path::absolute(program);
    } else if program.exists() {
        error = io::ErrorKind::PermissionDenied;
    }
    Err(error.into())
}

struct LaunchOptions {
    role: Role,
    writable: Vec<PathBuf>,
    read: Vec<PathBuf>,
}

impl LaunchOptions {
    fn new(
        profile: Profile,
        writable: &[PathBuf],
        program: &Path,
        args: &[OsString],
    ) -> io::Result<Self> {
        let writable = writable
            .iter()
            .map(|dir| seatbelt::writable_root(&std::path::absolute(dir)?))
            .collect::<io::Result<Vec<_>>>()?;
        let role = profile.role();
        let mut read = vec![program.canonicalize()?];
        // The seat adaptor needs its binding document and checkout. A reviewer's
        // checkout can differ from the writable test tree.
        if role == Role::Seat
            && program
                .file_name()
                .is_some_and(|s| s.as_encoded_bytes().starts_with(b"seat-"))
        {
            for pair in args.windows(2) {
                if pair[0] == "--binding" || pair[0] == "--cwd" {
                    read.push(Path::new(&pair[1]).canonicalize()?);
                }
            }
            // The adaptor links its binding to the login's credential.
            // Never follow a binding-controlled link to some other session.
            if let Some(dir) = writable.get(1)
                && let Some(sessions) = dir.parent()
                && sessions.file_name() == Some(OsStr::new("sessions"))
                && let Some(login) = sessions.parent()
            {
                let credential = login.join(".credentials.json");
                if credential.symlink_metadata().is_ok_and(|m| m.is_file())
                    && dir.join(".credentials.json").read_link().ok().as_ref() == Some(&credential)
                {
                    read.push(credential);
                }
            }
            if let Ok(host) = hgl_ai_kit::settings::default_path()
                && host.is_file()
            {
                read.push(host.canonicalize()?);
            }
        }
        Ok(Self {
            role,
            writable,
            read,
        })
    }
}

pub struct Launch {
    #[cfg(target_os = "linux")]
    rules: linux::Rules,
    #[cfg(target_os = "macos")]
    launch: seatbelt::Launch,
    #[cfg(target_os = "macos")]
    tree: crate::procs::macos::StepTree,
    #[cfg(target_os = "macos")]
    _control: tempfile::TempDir,
}

impl Launch {
    pub fn prepare(
        profile: Option<Profile>,
        writable: &[PathBuf],
        program: &Path,
        args: &[OsString],
    ) -> io::Result<Option<Self>> {
        // The reviewer example names its grants without an explicit profile.
        if profile.is_none() && writable.is_empty() {
            return Ok(None);
        }
        let opts = LaunchOptions::new(profile.unwrap_or(Profile::Seat), writable, program, args)?;
        // A parent Seatbelt profile can grant the whole checkout. It cannot
        // stand in for the requested narrower grants, and profiles cannot nest.
        #[cfg(target_os = "macos")]
        if seatbelt::probe::is_confined()? {
            return Err(io::Error::other("cannot apply a nested Seatbelt profile"));
        }
        #[cfg(target_os = "linux")]
        let launch = Self {
            rules: linux::Rules::new(&opts)?,
        };
        #[cfg(target_os = "macos")]
        let launch = Self::seat(&opts, program)?;
        Ok(Some(launch))
    }

    pub fn command(&self, program: &Path) -> io::Result<Command> {
        #[cfg(target_os = "linux")]
        return Ok(Command::new(program));
        #[cfg(target_os = "macos")]
        self.launch.command(program)
    }

    pub(crate) fn track(&self, _child: &mut CapChild) {
        #[cfg(target_os = "macos")]
        _child.track_step(self.tree.clone());
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn confine(
        &self,
        cmd: &mut Command,
        report: Option<&tempfile::NamedTempFile>,
    ) -> io::Result<()> {
        self.rules.apply(cmd, report)
    }

    #[cfg(target_os = "macos")]
    fn seat(opts: &LaunchOptions, program: &Path) -> io::Result<Self> {
        use seatbelt::{Mode, Network};
        let control = tempfile::tempdir()?;
        let root = control.path().canonicalize()?;
        let marker = root.join("marker");
        let record = root.join("record");
        std::fs::write(&marker, [])?;
        std::fs::write(&record, [])?;
        let tree = crate::procs::macos::StepTree::new(&marker, &record)?;
        let scratch = root.join("private");
        std::fs::create_dir(&scratch)?;
        let work = opts.writable.first().unwrap_or(&scratch);
        let network = match opts.role {
            Role::Seat => Network::LoopbackSeat(443),
            Role::BuilderStep => Network::None,
            Role::Fetch => Network::Fetch,
        };
        let mut run = seatbelt::Launch::prepare(
            opts.role,
            network,
            Mode::MultiUser,
            work,
            work,
            work,
            opts.writable.get(1).map(PathBuf::as_path),
            work,
            work,
        )?;
        if opts.role == Role::BuilderStep {
            run = run.builder_step(false);
        }
        if opts.writable.is_empty() {
            run.deny_tree(&scratch)?;
        }
        run.grant_program(program)?;
        if opts.role != Role::Fetch
            && let Ok(home) = seatbelt::service_home()
        {
            run.toolchain(&home)?;
        }
        for path in &opts.read {
            run.grant(path, false)?;
        }
        for path in opts.writable.iter().skip(1) {
            run.grant_prepared_scratch(path)?;
        }
        run.stdio_file(&marker)?;
        run.deny_file(&record)?;
        Ok(Self {
            launch: run,
            tree,
            _control: control,
        })
    }
}

// Inspect the actual sandbox-exec arguments even in a confined builder step,
// where the kernel will not let the test apply a second profile.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn reviewer_seatbelt_grants_the_checkout_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let task = root.join("task");
    let test = root.join("task-test");
    let sessions = root.join("sessions");
    let mine = sessions.join("mine");
    let other = sessions.join("other");
    for path in [&task, &test, &mine, &other] {
        std::fs::create_dir_all(path).unwrap();
    }
    let program = root.join("seat-example");
    std::fs::write(&program, []).unwrap();
    let opts = LaunchOptions::new(
        Profile::Reviewer,
        &[test.clone(), mine.clone()],
        &program,
        &["run".into(), "--cwd".into(), task.clone().into_os_string()],
    )
    .unwrap();
    let launch = Launch::seat(&opts, &program).unwrap();
    let command = launch.command(&program).unwrap();
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    let (params, tail) = args.split_at(args.iter().position(|arg| *arg == "-p").unwrap());
    let profile = tail[1];
    let mut checkout = false;
    let (pairs, remainder) = params.as_chunks::<2>();
    assert!(remainder.is_empty());
    for &[flag, assignment] in pairs {
        assert_eq!(flag, "-D");
        let (key, value) = assignment.split_once('=').unwrap();
        let path = Path::new(value);
        assert!(path != root && path != sessions && path != other);
        if path == task {
            checkout = true;
            assert!(profile.contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#)));
        }
    }
    assert!(checkout);
    for (key, path) in [("WORK", &test), ("CACHE", &test), ("CLI_STATE", &mine)] {
        let param = format!("{key}={}", path.display());
        assert!(params.contains(&param.as_str()));
    }
}
