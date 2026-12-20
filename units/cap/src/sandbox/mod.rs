//! The caller selects the worker's tree and binding. No login-wide grant.
use crate::{
    CapChild,
    seatbelt::{self, Role},
};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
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
    host: Option<PathBuf>,
}

impl LaunchOptions {
    // The first fetch grant is the read-only checkout. Neither a second
    // grant nor the per-run scratch directory may make it writable.
    fn check_fetch_writes(&self, scratch: &Path) -> io::Result<()> {
        if self.role == Role::Fetch
            && let Some((work, extra)) = self.writable.split_first()
            && extra
                .iter()
                .map(PathBuf::as_path)
                .chain([scratch])
                .any(|dir| dir.starts_with(work) || work.starts_with(dir))
        {
            return Err(io::Error::other("fetch writes overlap the checkout"));
        }
        Ok(())
    }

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
        let mut host = None;
        // The seat adaptor needs its binding document and checkout. A reviewer's
        // checkout can differ from the writable test tree.
        if role == Role::Seat
            && program
                .file_name()
                .is_some_and(|s| s.as_encoded_bytes().starts_with(b"seat-"))
        {
            let mut args = args.iter();
            while let Some(arg) = args.next() {
                if arg == "--" {
                    break;
                }
                let value = if arg == "--binding" || arg == "--cwd" {
                    args.next().map(OsString::as_os_str)
                } else {
                    let bytes = arg.as_bytes();
                    bytes
                        .strip_prefix(b"--binding=")
                        .or_else(|| bytes.strip_prefix(b"--cwd="))
                        .map(OsStr::from_bytes)
                };
                if let Some(path) = value {
                    read.push(Path::new(path).canonicalize()?);
                }
            }
            // The adaptor links its binding to the login's credential.
            // Never follow a binding-controlled link to some other session.
            let binding = match (profile, writable.as_slice()) {
                (Profile::Reviewer, [session]) => Some(session),
                _ => writable.get(1),
            };
            if let Some(dir) = binding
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
            if let Ok(path) = hgl_ai_kit::settings::default_path()
                && path.is_file()
            {
                host = Some(path.canonicalize()?);
            }
        }
        Ok(Self {
            role,
            writable,
            read,
            host,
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
        // A denied placeholder must never contain the child's HOME or TMPDIR.
        let placeholder = root.join("work");
        let scratch = root.join("scratch");
        std::fs::create_dir(&scratch)?;
        if opts.writable.is_empty() {
            std::fs::create_dir(&placeholder)?;
        }
        let work = opts.writable.first().unwrap_or(&placeholder);
        opts.check_fetch_writes(&scratch)?;
        let cache = if opts.role == Role::Fetch {
            &scratch
        } else {
            work
        };
        let network = match opts.role {
            Role::Seat => Network::LoopbackSeat(443),
            // net-local excludes SSH and v2's default egress proxy port.
            Role::BuilderStep => Network::Local(3128),
            Role::Fetch => Network::Fetch,
        };
        let mut run = seatbelt::Launch::prepare(
            opts.role,
            network,
            Mode::MultiUser,
            work,
            cache,
            &scratch,
            opts.writable.get(1).map(PathBuf::as_path),
            &scratch,
            &scratch,
        )?;
        if opts.role == Role::BuilderStep {
            run = run.builder_step(false);
        }
        if opts.writable.is_empty() {
            run.deny_tree(&placeholder)?;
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
        if let Some(host) = &opts.host {
            let granted = run.grant(host, false)?;
            run.set_env(hgl_ai_kit::settings::HOST_FILE_ENV, granted);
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

#[cfg(test)]
#[test]
fn reviewer_only_reads_a_regular_login_file_linked_from_its_binding() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let login = dir.path().canonicalize().unwrap();
    let program = login.join("seat-example");
    let credential = login.join(".credentials.json");
    let mine = login.join("sessions/mine");
    let other = login.join("sessions/other");
    let tree = login.join("trees/mine");
    for path in [&mine, &other, &tree] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(&program, []).unwrap();
    fs::write(&credential, "fixture").unwrap();
    let link = mine.join(".credentials.json");
    symlink(&credential, &link).unwrap();
    symlink(&credential, tree.join(".credentials.json")).unwrap();
    let reads = |profile, grants: &[PathBuf]| {
        LaunchOptions::new(profile, grants, &program, &[])
            .unwrap()
            .read
    };
    let sole = std::slice::from_ref(&mine);
    let program_only = std::slice::from_ref(&program);
    assert_eq!(
        reads(Profile::Reviewer, sole),
        [program.clone(), credential.clone()]
    );
    assert_eq!(reads(Profile::Implementor, sole), program_only);
    assert_eq!(
        reads(Profile::Reviewer, &[mine.clone(), tree.clone()]),
        program_only
    );
    assert_eq!(reads(Profile::Reviewer, &[tree]), program_only);

    let sibling = other.join(".credentials.json");
    fs::write(&sibling, "other").unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&sibling, &link).unwrap();
    assert_eq!(reads(Profile::Reviewer, sole), program_only);
    fs::remove_file(&link).unwrap();
    symlink(&credential, &link).unwrap();
    fs::remove_file(&credential).unwrap();
    symlink(&sibling, &credential).unwrap();
    assert_eq!(reads(Profile::Reviewer, sole), program_only);
}

// Inspect the actual sandbox-exec arguments even in a confined builder step,
// where the kernel will not let the test apply a second profile.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn reviewer_seatbelt_grants_the_checkout_read_only() {
    check_reviewer_seatbelt(false);
    check_reviewer_seatbelt(true);
}

#[cfg(all(test, target_os = "macos"))]
fn check_reviewer_seatbelt(with_test_tree: bool) {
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
    let credential = root.join(".credentials.json");
    std::fs::write(&credential, "fixture").unwrap();
    std::os::unix::fs::symlink(&credential, mine.join(".credentials.json")).unwrap();
    let grants = [test, mine.clone()];
    let writable = if with_test_tree {
        &grants[..]
    } else {
        &grants[1..]
    };
    let mut opts = LaunchOptions::new(
        Profile::Reviewer,
        writable,
        &program,
        &["run".into(), "--cwd".into(), task.clone().into_os_string()],
    )
    .unwrap();
    let host = root.join("host.toml");
    std::fs::write(&host, []).unwrap();
    opts.host = Some(host.clone());
    let launch = Launch::seat(&opts, &program).unwrap();
    let command = launch.command(&program).unwrap();
    assert!(
        command
            .get_envs()
            .any(|(k, v)| k == hgl_ai_kit::settings::HOST_FILE_ENV && v == Some(host.as_os_str()))
    );
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    let (params, tail) = args.split_at(args.iter().position(|arg| *arg == "-p").unwrap());
    let profile = tail[1];
    let mut readable = Vec::new();
    let (pairs, remainder) = params.as_chunks::<2>();
    assert!(remainder.is_empty());
    for &[flag, assignment] in pairs {
        assert_eq!(flag, "-D");
        let (key, value) = assignment.split_once('=').unwrap();
        let path = Path::new(value);
        assert!(path != root && path != sessions && !path.starts_with(&other));
        if path == task || path == host || path == credential {
            readable.push(path);
            assert!(profile.contains(&format!(r#"(allow file-read* (subpath (param "{key}")))"#)));
        }
    }
    for path in [&task, &host, &credential] {
        assert!(
            readable.contains(&path.as_path()),
            "missing read grant for {path:?}"
        );
    }
    let work = &writable[0];
    let state = if with_test_tree {
        mine
    } else {
        let tmp = params
            .iter()
            .find_map(|arg| arg.strip_prefix("TMP="))
            .unwrap();
        Path::new(tmp).join("home")
    };
    for (key, path) in [("WORK", work), ("CACHE", work), ("CLI_STATE", &state)] {
        let param = format!("{key}={}", path.display());
        assert!(params.contains(&param.as_str()));
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn private_scratch_is_outside_work_and_builder_loopback_is_local() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().canonicalize().unwrap();
    let program = Path::new("/bin/sh");
    for profile in [Profile::Seat, Profile::Fetch, Profile::Build, Profile::Test] {
        let dirs: &[PathBuf] = if matches!(profile, Profile::Seat) {
            &[]
        } else {
            std::slice::from_ref(&checkout)
        };
        let opts = LaunchOptions::new(profile, dirs, program, &[]).unwrap();
        let launch = Launch::seat(&opts, program).unwrap();
        let command = launch.command(program).unwrap();
        let mut args = command.get_args().map(|arg| arg.to_str().unwrap());
        let mut params = std::collections::HashMap::new();
        while args.next() == Some("-D") {
            let (key, value) = args.next().unwrap().split_once('=').unwrap();
            params.insert(key, value);
        }
        let rules = args.next().unwrap();
        let work = Path::new(params["WORK"]);
        let tmp = Path::new(params["TMP"]);
        assert!(tmp.starts_with(launch._control.path().canonicalize().unwrap()));
        assert!(!tmp.starts_with(work));
        assert!(tmp.join("home").is_dir());
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "HOME" && value == Some(tmp.join("home").as_os_str()))
        );
        match opts.role {
            Role::Seat => assert!(
                params
                    .iter()
                    .any(|(key, value)| key.starts_with("DENY") && Path::new(value) == work)
            ),
            Role::Fetch => {
                assert_eq!(work, checkout);
                assert!(tmp.starts_with(params["CACHE"]));
                assert!(!Path::new(params["CACHE"]).starts_with(work));
                assert!(rules.contains(r#"(param "WORK_GIT_RE")"#));
            }
            Role::BuilderStep => {
                assert!(rules.contains(r#"(allow network-bind (local ip "localhost:*"))"#));
                assert!(rules.contains(r#"(allow network-outbound (remote ip "localhost:*"))"#));
                assert_eq!(params["PROXY_PORT"], "3128");
            }
        }
    }
}
