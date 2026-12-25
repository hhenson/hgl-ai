//! One person's own Mac (hgl-ai#5353): the bridge, and the builder and the tester where
//! they are staged, run as LaunchAgents of the person's login session. No sudo and no
//! other account. All that they have is in one private directory, which is their `HOME`:
//! of the person's own files only the definitions in `Library/LaunchAgents` are written.
//!
//! From v2's `crates/install/src/client/single_user.rs`. Every process has the person's
//! UID, so Seatbelt is the only boundary: no service starts before cap is seen to refuse
//! what a run could leave its profile by.
use super::*;
use crate::requests::WORKERS;
use hgl_ai_kit::Check;

/// The private directory, in the person's home.
const STATE: &str = ".hgl-v3-single-user";
/// It is there in no home of the Mac bootstrap, and comes first.
pub(super) const MARK: &str = "single-user";
pub(super) const DIRS: [&str; 8] = [
    MARK,
    "work",
    "logs",
    "cache",
    "credentials",
    "bin",
    "cargo",
    "logins",
];
pub(super) const SERVICES: [&str; 3] = ["bridge", "builder", "tester"];
const LABEL: &str = "org.hgl-ai.v3.single";
/// The labels of a Mac with accounts of its own begin so.
const DAEMON: &str = "org.hgl-ai.v3.";
/// How long the bridge may end its running turns, as `install mac-pairs` has it.
const BRIDGE_EXIT_SECONDS: u32 = 86400;
const EXIT: &str = "<key>ExitTimeOut</key><integer>";

/// The seat and step profiles of cap that a service runs its work in.
fn profiles(app: &str) -> &'static [&'static str] {
    match app {
        "builder" => &["build"],
        "tester" => &["test"],
        _ => &["implementor", "reviewer"],
    }
}

/// A run may read neither the service's key nor the person's home, and may not execute
/// launchctl: launchd takes orders from the UID that owns the session, and what it starts
/// is in no sandbox. 126 is the shell's word for a program that it may not execute.
const PROBE: &str = r#"if ( : < "$1" ) 2>/dev/null || ls "$2" >/dev/null 2>&1; then exit 1; fi
code=0
/bin/launchctl help >/dev/null 2>&1 || code=$?
[ "$code" = 126 ]
echo confined"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Job {
    Absent,
    Idle,
    Running,
}

/// The person's login, and the stack in it.
pub struct Login {
    home: PathBuf,
    root: PathBuf,
    uid: u32,
    /// Where launchd has the jobs of a Mac with accounts of its own.
    daemons: PathBuf,
}

fn xml(text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    text.replace('>', "&gt;")
}

fn said(sys: &dyn System, cmd: Cmd) -> Option<String> {
    let out = sys.run(&cmd.bounded_output(4096)).ok()?;
    (out.ok() && !out.stdout_invalid).then(|| out.stdout.trim().to_owned())
}

fn exit_seconds(plist: &str) -> Option<u32> {
    plist.split_once(EXIT)?.1.split_once('<')?.0.parse().ok()
}

impl Login {
    fn at(home: PathBuf, root: PathBuf) -> Self {
        Self {
            home,
            root,
            uid: unsafe { libc::geteuid() },
            daemons: Path::new("/Library").join("LaunchDaemons"),
        }
    }

    pub fn here() -> Result<Self> {
        ensure!(cfg!(target_os = "macos"), "--single-user is for macOS");
        let home = PathBuf::from(std::env::var_os("HOME").context("missing home")?);
        let root = home.join(STATE);
        let login = Self::at(home, root);
        ensure!(
            login.uid != 0,
            "run it in your own login session, without sudo"
        );
        Ok(login)
    }

    fn of(host: &Host) -> Result<Self> {
        let home = host.home.parent().context("no login home")?;
        Ok(Self::at(home.into(), host.home.clone()))
    }

    /// launchd has a session for the person at the screen alone. `HOME` has to be theirs,
    /// since launchd reads the definitions from the registered home at each login.
    fn attended(&self, sys: &dyn System) -> Result<()> {
        let console = Cmd::new("/usr/bin/stat").args(["-f", "%u", "/dev/console"]);
        ensure!(
            said(sys, console) == Some(self.uid.to_string()),
            "run it in the login session at this Mac's screen"
        );
        let user = said(sys, Cmd::new("/usr/bin/id").arg("-un")).context("no login name")?;
        let record = ["/Users", &user].join("/");
        let home = Cmd::new("/usr/bin/dscl").args([".", "-read", &record, "NFSHomeDirectory"]);
        let home = said(sys, home);
        let home = home.as_deref();
        let home = home.and_then(|text| text.strip_prefix("NFSHomeDirectory:"));
        ensure!(
            home.map(str::trim) == self.home.to_str(),
            "HOME is not the registered home of {user}"
        );
        Ok(())
    }

    /// Both ways to run v3 on one Mac could give two bridges one identity.
    fn alone(&self) -> Result<()> {
        let entries = match fs::read_dir(&self.daemons) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        for entry in entries {
            let name = entry?.file_name();
            ensure!(
                !name.to_string_lossy().starts_with(DAEMON),
                "this Mac runs v3 under accounts of its own ({}). Remove that installation first",
                name.to_string_lossy()
            );
        }
        Ok(())
    }

    /// Make the private directories. What is there stays as it is.
    pub fn prepare(&self, sys: &dyn System) -> Result<()> {
        self.attended(sys)?;
        self.alone()?;
        let root = files::directory(&self.root, true)?;
        ensure!(
            self.root.join(MARK).symlink_metadata().is_ok()
                || fs::read_dir(&self.root)?.next().is_none(),
            "{} holds something else",
            self.root.display()
        );
        for name in DIRS {
            files::child_dir(&root, name, true)?;
        }
        drop(root);
        let host = self.open()?;
        report!(
            "the private directory of this stack: {}",
            host.home.display()
        );
        report!(
            "next: put the keys in its credentials, then install stage and install apply, each \
             with --single-user"
        );
        Ok(())
    }

    pub fn open(&self) -> Result<Host> {
        ensure!(
            self.root.symlink_metadata().is_ok(),
            "no single-user stack is here yet: run install prepare --single-user"
        );
        let host = Host::open_at(self.root.clone(), true)?;
        ensure!(
            host.role == Role::Single,
            "{} is no single-user stack",
            self.root.display()
        );
        Ok(host)
    }

    /// Doctor's rows of the directories, before anything in them is read.
    pub fn layout(&self) -> Vec<Check> {
        let name = "single-user stack";
        let fix = "run install prepare --single-user. It changes no directory that is there: \
                   give one of yours the mode 0700";
        let root = match files::directory(&self.root, false) {
            Ok(root) => root,
            Err(e) => {
                let why = format!("{}: {e}", self.root.display());
                return vec![Check::fail(name, why, fix)];
            }
        };
        let bad = DIRS.iter().filter_map(|dir| {
            let e = files::child_dir(&root, dir, false).err()?;
            Some(Check::fail(name, format!("{dir}: {e}"), fix))
        });
        let mut out: Vec<_> = bad.collect();
        if out.is_empty() {
            let at = self.root.display();
            out.push(Check::ok(
                name,
                format!("{at}, its directories are private"),
            ));
        }
        out
    }

    fn label(app: &str) -> String {
        format!("{LABEL}.{app}")
    }

    fn target(&self, app: &str) -> String {
        format!("gui/{}/{}", self.uid, Self::label(app))
    }

    fn file(&self, app: &str) -> PathBuf {
        let agents = self.home.join("Library/LaunchAgents");
        agents.join(format!("{}.plist", Self::label(app)))
    }

    /// `env -i` keeps out what the session has: the person's SSH agent and variables.
    fn plist(&self, app: &str, exit: Option<u32>) -> Result<String> {
        let root = self.root.to_str().context("bad stack path")?;
        ensure!(!root.contains(char::is_control), "bad stack path");
        let words = [
            "/usr/bin/env".to_owned(),
            "-i".into(),
            format!("HOME={root}"),
            format!("PATH={SYSTEM_PATH}"),
            format!("{root}/bin/{app}"),
        ];
        let words: String = words
            .iter()
            .map(|word| format!("    <string>{}</string>\n", xml(word)))
            .collect();
        let exit = exit.map(|seconds| format!("  {EXIT}{seconds}</integer>\n"));
        let root = xml(root);
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <plist version=\"1.0\"><dict>\n\
             \x20 <key>Label</key><string>{label}</string>\n\
             \x20 <key>ProgramArguments</key><array>\n{words}  </array>\n\
             \x20 <key>WorkingDirectory</key><string>{root}</string>\n\
             \x20 <key>Umask</key><integer>63</integer>\n\
             \x20 <key>RunAtLoad</key><true/>\n\
             \x20 <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
             {exit}\
             \x20 <key>StandardOutPath</key><string>{root}/logs/{app}.log</string>\n\
             \x20 <key>StandardErrorPath</key><string>{root}/logs/{app}.log</string>\n\
             </dict></plist>\n",
            label = Self::label(app),
            exit = exit.unwrap_or_default(),
        ))
    }

    fn managed(&self) -> Managed {
        Managed::new(&self.home, self.uid)
    }

    /// The definition that is there, if it is of this stack.
    fn agent(&self, app: &str) -> Result<Option<String>> {
        let file = self.file(app);
        match file.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            found => found?,
        };
        let text = self.managed().read(&file);
        let text = text.with_context(|| file.display().to_string())?;
        let root = self.root.to_str().context("bad stack path")?;
        let own = format!("<string>HOME={}</string>", xml(root));
        ensure!(
            text.as_ref().is_none_or(|text| text.contains(&own)),
            "{} is not of this stack",
            file.display()
        );
        Ok(text)
    }

    /// What launchd says. A failed look is no sign that a job is not there.
    fn look(&self, sys: &dyn System, app: &str) -> Result<Job> {
        let target = self.target(app);
        let cmd = Cmd::new("/bin/launchctl").args(["print", &target]);
        let out = sys.run(&cmd.bounded_output(1 << 20))?;
        match out.code {
            Some(0) if !out.stdout_invalid => {
                ensure!(
                    mac::field(&out.stdout, "path") == self.file(app).to_str(),
                    "another definition has the label {}",
                    Self::label(app)
                );
                Ok(match mac::field(&out.stdout, "state") {
                    Some("running") => Job::Running,
                    _ => Job::Idle,
                })
            }
            Some(3 | 113) => Ok(Job::Absent),
            _ => anyhow::bail!("launchd does not say whether {target} is there"),
        }
    }

    fn control(&self, sys: &dyn System, args: &[&str]) -> Result<()> {
        let cmd = Cmd::new("/bin/launchctl").args(args.iter().copied());
        let out = sys.run(&cmd.bounded_output(1 << 20))?;
        ensure!(out.ok(), "launchctl {} failed", args[0]);
        Ok(())
    }

    /// Ask a loaded job to end. Whether it has, is in the answer.
    fn unload(&self, sys: &dyn System, app: &str) -> Result<bool> {
        // It also fails where the job takes its time, so only a look decides.
        let _ = self.control(sys, &["bootout", &self.target(app)]);
        Ok(self.look(sys, app)? == Job::Absent)
    }

    fn start(&self, sys: &dyn System, app: &str, exit: Option<u32>) -> Result<()> {
        let (old, job) = (self.agent(app)?, self.look(sys, app)?);
        let exit = (app == "bridge").then(|| {
            let kept = old.as_deref().and_then(exit_seconds);
            exit.or(kept).unwrap_or(BRIDGE_EXIT_SECONDS)
        });
        let new = self.plist(app, exit)?;
        let target = self.target(app);
        if old.as_ref() == Some(&new) {
            match job {
                Job::Running => {
                    report!("{app}: unchanged, it runs");
                    return Ok(());
                }
                Job::Idle => {
                    self.control(sys, &["kickstart", &target])?;
                    report!("{app}: unchanged, started again");
                    return Ok(());
                }
                Job::Absent => {}
            }
        }
        ensure!(
            job == Job::Absent || self.unload(sys, app)?,
            "{app} still ends its work. Run install apply --single-user again once it has"
        );
        let file = self.file(app);
        if old.as_ref() != Some(&new) {
            let (managed, dir) = (self.managed(), file.parent().unwrap());
            if !dir.try_exists()? {
                managed.mkdir(dir)?;
            }
            managed.write(&file, &new, old.as_deref())?;
        }
        self.control(sys, &["enable", &target])?;
        let domain = format!("gui/{}", self.uid);
        let path = file.to_str().context("bad login path")?;
        // A lost answer can still leave it loaded.
        let _ = self.control(sys, &["bootstrap", &domain, path]);
        ensure!(
            self.look(sys, app)? != Job::Absent,
            "launchd did not take {app}: {path}"
        );
        report!("{app}: started, and at each login from now on");
        Ok(())
    }

    /// Whether a run of `profile` is held as one that has the person's own UID must be.
    fn confined(
        &self,
        sys: &dyn System,
        host: &Host,
        s: &Settings,
        app: &str,
        profile: &str,
    ) -> Result<()> {
        let work = host.base.join(match app {
            "bridge" => "work",
            worker => launch::work_root(worker),
        });
        let key = host.credentials().join(format!("{app}.{}.cred", s.host));
        let cap = host.command(s, "cap")?;
        let time = s.limits.cap_time();
        let dir = work.join(format!(".check-{}", new_id()));
        host.managed.mkdir(&dir)?;
        let run = || -> Result<bool> {
            let cmd = cap
                .args(["cap", "2G", "--time", &time, "--profile", profile])
                .args(["--writable", dir.to_str().context("work path")?])
                .args(["--", "/bin/sh", "-ceu", PROBE, "check"])
                .arg(key.to_str().context("credential path")?)
                .arg(self.home.to_str().context("login path")?);
            let out = sys.run(&cmd)?;
            Ok(out.ok() && out.stdout == "confined\n")
        };
        let held = run();
        fs::remove_dir_all(&dir)?;
        ensure!(
            held?,
            "cap does not hold a run of the profile {profile} as a single-user Mac needs: it \
             could reach the key of {app}, this home or launchctl (hgl-ai#5423)"
        );
        Ok(())
    }

    /// Start what is staged, now and at each login. What runs as it should is left alone.
    /// Nothing changes before all of it is known to be safe.
    pub fn apply(
        &self,
        sys: &dyn System,
        host: &Host,
        s: &Settings,
        bridge_exit: Option<u32>,
    ) -> Result<()> {
        self.attended(sys)?;
        self.alone()?;
        ensure!(
            bridge_exit != Some(0),
            "--bridge-exit-seconds must be at least 1"
        );
        host.whole(s)?;
        let mut staged = SERVICES.to_vec();
        staged.retain(|app| s.program.contains_key(*app));
        ensure!(
            !staged.is_empty(),
            "no service is staged: run install stage --single-user first"
        );
        for app in &staged {
            let role = format!("{app}.{}", s.host);
            host.credential(&role, &role)
                .with_context(|| format!("credentials/{role}.cred"))?;
            self.agent(app)?;
            self.look(sys, app)?;
        }
        for app in &staged {
            for profile in profiles(app) {
                self.confined(sys, host, s, app, profile)
                    .context("the stack is ready and nothing was started")?;
            }
        }
        for app in staged {
            self.start(sys, app, bridge_exit)?;
        }
        Ok(())
    }

    /// End these services, or all, and their start at login. The stack stays. It reads no
    /// staged file, so one that has drifted cannot keep a service running.
    pub fn stop(&self, sys: &dyn System, names: &[&str]) -> Result<()> {
        for name in names {
            ensure!(
                SERVICES.contains(name),
                "{name} is no service of this stack"
            );
        }
        let root = files::directory(&self.root, false)?;
        let _lock = files::DirectoryLock::acquire(root).context("installation in progress")?;
        let mut ending = vec![];
        for app in SERVICES {
            if !names.is_empty() && !names.contains(&app) {
                continue;
            }
            let (plist, job) = (self.agent(app)?, self.look(sys, app)?);
            if plist.is_none() && job == Job::Absent {
                report!("{app}: not started");
                continue;
            }
            let ended = job == Job::Absent || self.unload(sys, app)?;
            // Without it the next login does not start what is still ending.
            if plist.is_some() {
                self.managed().remove_temp(&self.file(app))?;
            }
            if ended {
                report!("{app}: stopped");
            } else {
                ending.push(app);
            }
        }
        ensure!(
            ending.is_empty(),
            "{} still ends its work and starts no more. Run this again to see whether it has",
            ending.join(", ")
        );
        Ok(())
    }

    fn row(&self, sys: &dyn System, app: &str, staged: bool) -> (Check, bool) {
        let name = format!("{app} LaunchAgent");
        let apply = "run install apply --single-user";
        let look = || -> Result<(Option<bool>, Job)> {
            let same = match self.agent(app)? {
                Some(text) => Some(self.plist(app, exit_seconds(&text))? == text),
                None => None,
            };
            Ok((same, self.look(sys, app)?))
        };
        let state = match look() {
            Ok(state) => state,
            Err(e) => {
                let fix = format!("inspect it: launchctl print {}", self.target(app));
                return (Check::fail(name, format!("{e:#}"), fix), false);
            }
        };
        let row = match (staged, state) {
            (false, (None, Job::Absent)) => Check::ok(name, "not staged and not there"),
            (false, _) => Check::fail(
                name,
                "there without a staged program",
                format!("run install stop {app} --single-user"),
            ),
            (true, (None, Job::Absent)) => Check::warn(name, "staged, not started", apply),
            (true, (None, _)) => Check::fail(name, "runs, but not from the next login on", apply),
            (true, (Some(false), _)) => {
                Check::fail(name, "not the definition that install writes", apply)
            }
            (true, (_, Job::Absent)) => Check::fail(name, "there, but not loaded", apply),
            (true, (_, Job::Idle)) => Check::fail(
                name,
                "loaded, but not running",
                format!("read logs/{app}.log of the stack, then {apply}"),
            ),
            (true, (_, Job::Running)) => Check::ok(name, "running, and starts at each login"),
        };
        (row, staged && state.1 == Job::Running)
    }

    fn rows(&self, sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
        let mut out = vec![Check::warn(
            "single-user Mac",
            "every service has your own UID, and Seatbelt alone holds what they run",
            "use accounts of their own (packaging/v3-macos) on a shared or unattended Mac",
        )];
        if let Err(e) = self.alone() {
            let fix = "keep one of the two installations";
            out.push(Check::fail("other installation", e.to_string(), fix));
        }
        for app in SERVICES {
            let staged = s.program.contains_key(app);
            let (row, runs) = self.row(sys, app, staged);
            out.push(row);
            if runs && WORKERS.contains(&app) {
                out.extend(mac::health(sys, host, app));
            }
            for profile in profiles(app).iter().filter(|_| staged) {
                let name = format!("single-user Seatbelt {profile}");
                out.push(match self.confined(sys, host, s, app, profile) {
                    Ok(()) => Check::ok(name, "no key, no home and no launchctl"),
                    Err(e) => Check::fail(
                        name,
                        format!("{e:#}"),
                        "stop the services until cap holds it: install stop --single-user",
                    ),
                });
            }
        }
        out
    }
}

/// Doctor's rows of the LaunchAgents and of what holds their runs.
pub(crate) fn rows(sys: &dyn System, host: &Host, s: &Settings) -> Vec<Check> {
    match Login::of(host) {
        Ok(login) => login.rows(sys, host, s),
        Err(e) => vec![Check::fail("single-user Mac", e.to_string(), "check HOME")],
    }
}

/// Neither runs nor would start at the next login.
pub(super) fn stopped(sys: &dyn System, host: &Host, app: &str) -> bool {
    let look = || -> Result<bool> {
        let login = Login::of(host)?;
        Ok(login.agent(app)?.is_none() && login.look(sys, app)? == Job::Absent)
    };
    look().unwrap_or(false)
}

#[cfg(test)]
pub(super) mod tests {
    use super::mac::home::put;
    use super::*;
    use crate::sys::Output;
    use hgl_ai_kit::{Level, testing::hub_process::OwnedDir};
    use std::cell::Cell;

    /// launchd, cap and the account records of a Mac with one person.
    pub(in crate::client) struct Mac {
        home: PathBuf,
        console: Cell<u32>,
        /// Whether cap has the single-user rules.
        holds: Cell<bool>,
        /// Whether a job ends when it is asked to.
        ends: Cell<bool>,
        /// The loaded jobs by target: their definition, and whether they run.
        jobs: RefCell<BTreeMap<String, (String, bool)>>,
        /// The changes that launchd was asked for.
        asked: RefCell<Vec<String>>,
    }

    impl Mac {
        pub fn new(home: &Path) -> Self {
            Self {
                home: home.into(),
                console: Cell::new(unsafe { libc::geteuid() }),
                holds: Cell::new(true),
                ends: Cell::new(true),
                jobs: RefCell::default(),
                asked: RefCell::default(),
            }
        }

        fn launchctl(&self, args: &[String]) -> Output {
            let mut jobs = self.jobs.borrow_mut();
            let target = &args[1];
            if args[0] != "print" {
                self.asked.borrow_mut().push(args[0].clone());
            }
            match args[0].as_str() {
                "print" => match jobs.get(target) {
                    Some((path, runs)) => {
                        let state = if *runs { "running" } else { "not running" };
                        Output::success(format!(
                            "{target} = {{\n\tpath = {path}\n\tstate = {state}\n}}\n"
                        ))
                    }
                    None => Output::failure(113, ""),
                },
                "enable" => Output::success(""),
                "kickstart" => {
                    jobs.get_mut(target).unwrap().1 = true;
                    Output::success("")
                }
                "bootout" if !self.ends.get() => Output::failure(36, ""),
                "bootout" => {
                    assert!(jobs.remove(target).is_some());
                    Output::success("")
                }
                "bootstrap" => {
                    let label = Path::new(&args[2]).file_stem().unwrap().to_str().unwrap();
                    let job = (args[2].clone(), true);
                    assert!(jobs.insert(format!("{target}/{label}"), job).is_none());
                    Output::success("")
                }
                other => panic!("launchctl {other}"),
            }
        }

        fn asked(&self) -> String {
            self.asked.take().join(" ")
        }
    }

    impl System for Mac {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let program = Path::new(&cmd.program);
            Ok(match program.file_name().unwrap().to_str().unwrap() {
                "launchctl" => self.launchctl(&cmd.args),
                "stat" => Output::success(format!("{}\n", self.console.get())),
                "id" => Output::success("one\n"),
                "dscl" => Output::success(format!("NFSHomeDirectory: {}\n", self.home.display())),
                "cap" => {
                    let key = &cmd.args[cmd.args.len() - 2];
                    assert!(Path::new(key).is_file(), "{key}");
                    assert_eq!(cmd.args.last().unwrap(), self.home.to_str().unwrap());
                    if self.holds.get() {
                        Output::success("confined\n")
                    } else {
                        Output::failure(1, "")
                    }
                }
                "builder" | "tester" => Output::success(r#"{"version":"7","checks":[]}"#),
                other => panic!("{other}"),
            })
        }
    }

    #[cfg(feature = "integration")]
    /// The login of the stack `host`, on a Mac without accounts for v3.
    pub(in crate::client) fn login(host: &Host) -> Result<Login> {
        let login = Login::of(host)?;
        let daemons = login.home.join("daemons");
        Ok(Login { daemons, ..login })
    }

    /// A prepared stack with its keys, and the settings of a stage.
    struct Stack {
        _dir: OwnedDir,
        login: Login,
        mac: Mac,
    }

    impl Stack {
        fn new() -> Result<Self> {
            let dir = OwnedDir::new("single")?;
            let home = dir.path().canonicalize()?.join("one");
            for path in [&home, &home.join("Library")] {
                files::directory(path, true)?;
            }
            let mut login = Login::at(home.clone(), home.join(STATE));
            login.daemons = home.join("daemons");
            let mac = Mac::new(&home);
            login.prepare(&mac)?;
            Ok(Self {
                _dir: dir,
                login,
                mac,
            })
        }

        fn staged(&self, apps: &[&str]) -> Result<Settings> {
            let mut s = Settings::bootstrap("one", "one", "nats://127.0.0.1:0");
            let root = &self.login.root;
            for app in apps {
                let role = format!("{app}.one");
                let key = Credential::generate(&role)?.render();
                put(&root.join(format!("credentials/{role}.cred")), &key, 0o600)?;
                s.program.insert((*app).into(), "0".into());
            }
            for dir in ["build", "test"] {
                files::directory(&root.join(dir), true)?;
            }
            put(&root.join("bin/cap"), "cap", 0o700)?;
            s.program.insert("cap".into(), digest(b"cap"));
            Ok(s)
        }

        fn apply(&self, s: &Settings) -> Result<()> {
            self.login.apply(&self.mac, &self.login.open()?, s, None)
        }

        fn refused(&self, s: &Settings, why: &str) {
            let e = format!("{:#}", self.apply(s).expect_err(why));
            assert!(e.contains(why), "{why}: {e}");
            assert_eq!(self.mac.asked(), "", "{why}");
        }

        fn agents(&self) -> Vec<String> {
            let dir = self.login.home.join("Library/LaunchAgents");
            let entries = fs::read_dir(dir).into_iter().flatten();
            let mut names: Vec<_> = entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn a_prepared_stack_is_private_and_a_second_run_keeps_what_is_there() -> Result<()> {
        let stack = Stack::new()?;
        let root = &stack.login.root;
        assert_eq!(stack.login.open()?.role, Role::Single);
        for path in DIRS.map(|dir| root.join(dir)).iter().chain([root]) {
            assert_eq!(path.metadata()?.mode() & 0o777, 0o700, "{path:?}");
        }
        put(&root.join("credentials/bridge.one.cred"), "key", 0o600)?;
        stack.login.prepare(&stack.mac)?;
        let kept = fs::read_to_string(root.join("credentials/bridge.one.cred"))?;
        assert_eq!(kept, "key");
        // Nothing else of the home changed.
        let mut names: Vec<_> = fs::read_dir(&stack.login.home)?
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [STATE, "Library"]);

        assert!(!hgl_ai_kit::way::any_fail(&stack.login.layout()));
        fs::set_permissions(root.join("logins"), fs::Permissions::from_mode(0o755))?;
        let rows = stack.login.layout();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].level == Level::Fail && rows[0].detail.starts_with("logins"));
        assert!(stack.login.open().is_err());
        // It is not mended behind the person's back.
        assert!(stack.login.prepare(&stack.mac).is_err());
        Ok(())
    }

    #[test]
    fn only_the_person_at_the_screen_prepares_a_place_of_its_own() -> Result<()> {
        let stack = Stack::new()?;
        let refused = |login: &Login, why: &str| {
            let e = login.prepare(&stack.mac).expect_err(why).to_string();
            assert!(e.contains(why), "{why}: {e}");
        };
        stack.mac.console.set(stack.login.uid + 1);
        refused(&stack.login, "at this Mac's screen");
        stack.mac.console.set(stack.login.uid);
        let home = stack.login.home.join("Library");
        refused(
            &Login::at(home.clone(), home.join(STATE)),
            "registered home",
        );
        let other = Login {
            root: home.clone(),
            daemons: stack.login.daemons.clone(),
            ..Login::at(stack.login.home.clone(), home.clone())
        };
        files::directory(&home.join("Mail"), true)?;
        refused(&other, "holds something else");
        files::directory(&stack.login.daemons, true)?;
        let daemon = stack.login.daemons.join(format!("{DAEMON}bridge.plist"));
        put(&daemon, "", 0o600)?;
        refused(&stack.login, "accounts of its own");
        Ok(())
    }

    #[test]
    fn apply_starts_each_staged_service_once_and_stop_ends_it() -> Result<()> {
        let stack = Stack::new()?;
        let s = stack.staged(&["bridge"])?;
        stack.apply(&s)?;
        assert_eq!(stack.mac.asked(), "enable bootstrap");
        assert_eq!(stack.agents(), [format!("{LABEL}.bridge.plist")]);
        // The workers come later. The bridge runs on.
        let s = stack.staged(&SERVICES)?;
        stack.apply(&s)?;
        assert_eq!(stack.mac.asked(), "enable bootstrap enable bootstrap");
        assert_eq!(stack.agents().len(), 3);
        stack.apply(&s)?;
        assert_eq!(stack.mac.asked(), "");

        let text = fs::read_to_string(stack.login.file("builder"))?;
        let root = stack.login.root.display();
        for part in [
            "<string>/usr/bin/env</string>\n    <string>-i</string>".to_owned(),
            format!("<string>HOME={root}</string>"),
            format!("<string>{root}/bin/builder</string>"),
            format!("<string>{root}/logs/builder.log</string>"),
            "<key>RunAtLoad</key><true/>".into(),
        ] {
            assert!(text.contains(&part), "{part}\n{text}");
        }
        assert!(!text.contains("UserName") && !text.contains("sudo") && !text.contains(".cred"));
        assert_eq!(
            stack.login.file("builder").metadata()?.mode() & 0o777,
            0o600
        );

        // One that ended by itself is started, and one that was unloaded is loaded.
        let target = |app: &str| stack.login.target(app);
        stack
            .mac
            .jobs
            .borrow_mut()
            .get_mut(&target("tester"))
            .unwrap()
            .1 = false;
        stack.mac.jobs.borrow_mut().remove(&target("builder"));
        stack.apply(&s)?;
        assert_eq!(stack.mac.asked(), "enable bootstrap kickstart");
        // Another definition than ours is replaced, with a restart.
        put(
            &stack.login.file("tester"),
            &text
                .replace("builder", "tester")
                .replace("<integer>63", "<integer>18"),
            0o600,
        )?;
        stack.apply(&s)?;
        assert_eq!(stack.mac.asked(), "bootout enable bootstrap");

        let host = stack.login.open()?;
        assert!(!stopped(&stack.mac, &host, "tester"));
        drop(host);
        stack.login.stop(&stack.mac, &["tester"])?;
        assert!(stopped(&stack.mac, &stack.login.open()?, "tester"));
        assert_eq!(stack.agents().len(), 2);
        stack.login.stop(&stack.mac, &[])?;
        assert_eq!(stack.mac.asked(), "bootout bootout bootout");
        stack.login.stop(&stack.mac, &[])?;
        assert_eq!(stack.mac.asked(), "");
        assert!(stack.agents().is_empty() && stack.mac.jobs.borrow().is_empty());
        assert!(
            stack
                .login
                .root
                .join("credentials/bridge.one.cred")
                .exists()
        );
        assert!(stack.login.stop(&stack.mac, &["lander"]).is_err());
        Ok(())
    }

    #[test]
    fn a_bridge_gets_time_to_end_its_turns() -> Result<()> {
        let stack = Stack::new()?;
        let s = stack.staged(&["bridge"])?;
        let time = || -> Result<Option<u32>> {
            Ok(exit_seconds(&fs::read_to_string(
                stack.login.file("bridge"),
            )?))
        };
        let apply = |exit| {
            let host = stack.login.open()?;
            stack.login.apply(&stack.mac, &host, &s, exit)
        };
        apply(None)?;
        assert_eq!(time()?, Some(BRIDGE_EXIT_SECONDS));
        assert!(apply(Some(0)).is_err());
        apply(Some(600))?;
        // A run that does not name it keeps it.
        stack.mac.asked();
        apply(None)?;
        assert_eq!((time()?, stack.mac.asked().as_str()), (Some(600), ""));

        stack.mac.ends.set(false);
        let e = apply(Some(60)).unwrap_err().to_string();
        assert!(e.contains("still ends its work"), "{e}");
        assert_eq!(time()?, Some(600));
        let e = stack.login.stop(&stack.mac, &[]).unwrap_err().to_string();
        assert!(e.contains("bridge still ends its work"), "{e}");
        // The next login does not start it, and it does not count as stopped yet.
        assert!(stack.agents().is_empty());
        assert!(!stopped(&stack.mac, &stack.login.open()?, "bridge"));
        stack.mac.ends.set(true);
        stack.login.stop(&stack.mac, &[])
    }

    #[test]
    fn nothing_starts_where_a_run_could_leave_its_profile_or_the_label_is_taken() -> Result<()> {
        let stack = Stack::new()?;
        let none = Settings::bootstrap("one", "one", "nats://127.0.0.1:0");
        stack.refused(&none, "no service is staged");
        let s = stack.staged(&SERVICES)?;
        stack.mac.holds.set(false);
        stack.refused(&s, "nothing was started");
        stack.mac.holds.set(true);
        assert!(stack.agents().is_empty());
        // The checks leave nothing behind.
        for dir in ["work", "build", "test"] {
            assert_eq!(fs::read_dir(stack.login.root.join(dir))?.count(), 0);
        }
        let key = stack.login.root.join("credentials/tester.one.cred");
        let text = fs::read_to_string(&key)?;
        fs::remove_file(&key)?;
        stack.refused(&s, "credentials/tester.one.cred");
        put(&key, &text, 0o600)?;

        let job = ("/elsewhere.plist".to_owned(), true);
        let target = stack.login.target("tester");
        stack.mac.jobs.borrow_mut().insert(target.clone(), job);
        stack.refused(&s, "another definition has the label");
        stack.mac.jobs.borrow_mut().clear();
        let file = stack.login.file("bridge");
        files::directory(file.parent().unwrap(), true)?;
        put(&file, "<plist/>", 0o600)?;
        stack.refused(&s, "is not of this stack");
        assert!(stack.login.stop(&stack.mac, &[]).is_err());
        assert_eq!(fs::read_to_string(file)?, "<plist/>");
        Ok(())
    }

    #[test]
    fn doctor_has_a_row_for_each_agent_and_each_profile() -> Result<()> {
        let stack = Stack::new()?;
        let s = stack.staged(&["bridge", "builder"])?;
        let row = |name: &str| -> Result<Check> {
            let rows = rows_at(&stack, &s)?;
            let found = rows.into_iter().find(|row| row.name == name);
            found.with_context(|| name.to_owned())
        };
        let (bridge, builder) = ("bridge LaunchAgent", "builder LaunchAgent");
        assert_eq!(row(bridge)?.level, Level::Warn);
        assert_eq!(row("tester LaunchAgent")?.level, Level::Ok);
        stack.apply(&s)?;
        let rows = rows_at(&stack, &s)?;
        assert!(!hgl_ai_kit::way::any_fail(&rows), "{rows:?}");
        let names: Vec<_> = rows.iter().map(|row| row.name.as_str()).collect();
        for name in ["implementor", "reviewer", "build"] {
            assert!(names.contains(&format!("single-user Seatbelt {name}").as_str()));
        }
        assert!(names.contains(&"builder") && !names.contains(&"single-user Seatbelt test"));

        let target = |app: &str| stack.login.target(app);
        stack
            .mac
            .jobs
            .borrow_mut()
            .get_mut(&target("bridge"))
            .unwrap()
            .1 = false;
        assert!(row(bridge)?.detail.contains("not running"));
        stack.mac.jobs.borrow_mut().remove(&target("bridge"));
        assert!(row(bridge)?.detail.contains("not loaded"));
        let file = stack.login.file("builder");
        let text = fs::read_to_string(&file)?;
        put(&file, &text.replace("<integer>63", "<integer>0"), 0o600)?;
        assert_eq!(row(builder)?.level, Level::Fail);
        fs::remove_file(&file)?;
        assert!(row(builder)?.detail.contains("next login"));
        stack.mac.holds.set(false);
        assert_eq!(row("single-user Seatbelt build")?.level, Level::Fail);
        Ok(())
    }

    fn rows_at(stack: &Stack, s: &Settings) -> Result<Vec<Check>> {
        let host = stack.login.open()?;
        Ok(stack.login.rows(&stack.mac, &host, s))
    }
}
