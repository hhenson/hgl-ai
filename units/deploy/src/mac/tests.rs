//! The helper on real files, with a scripted launchd that has the real boot directory.
//! No process starts and no time passes.
use super::*;
use crate::local::{Inspection, parse, receipt};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;

const ONE: &str = "1111111111111111111111111111111111111111.20261218-161000-2b3c4d";
const TWO: &str = "2222222222222222222222222222222222222222.20261218-161001-2b3c4e";
const THREE: &str = "3333333333333333333333333333333333333333.20261218-161002-2b3c4f";
const A: &str = "org.example.unit";
const B: &str = "org.example.unit-next";

/// A program is Mach-O by its first bytes. One that is `bad` ends at its start.
fn program(name: &str) -> Vec<u8> {
    [&[0xcf, 0xfa, 0xed, 0xfe], name.as_bytes()].concat()
}

struct Process {
    pid: i32,
    file: String,
    program: Vec<u8>,
}
struct Job {
    plist: PathBuf,
    process: Option<Process>,
    exit: Option<i32>,
    ending: bool,
}

/// launchd, the accounts and the clock.
struct Fake {
    dir: PathBuf,
    jobs: RefCell<BTreeMap<String, Job>>,
    pids: Cell<i32>,
    now: Cell<Duration>,
    deploy_uid: u32,
    /// Changes left until the helper is killed. Then no other one is made.
    steps: Cell<Option<usize>>,
    /// The reply of the next `bootstrap` is an error, although it worked.
    lost_reply: Cell<bool>,
    /// So many requests to stop get no answer in time, and were not taken.
    deaf: Cell<usize>,
    /// A told process works on until `finish`.
    working: Cell<bool>,
    groups: RefCell<String>,
    disabled: RefCell<String>,
    print_fails: Cell<bool>,
    /// Another process has the slot after the next look at a program.
    crash: Cell<bool>,
    /// The same right before the next request to stop is taken.
    crash_at_stop: Cell<bool>,
    /// The program of each process that got a SIGKILL.
    kills: RefCell<Vec<Vec<u8>>>,
    boots: Cell<u32>,
    load_fails: Cell<bool>,
    /// This launchctl call hangs for as long as it may, and nothing comes of it.
    hangs: RefCell<Option<String>>,
    /// Each order to shut down, by its command line.
    shutdowns: RefCell<Vec<String>>,
    shutdown_fails: Cell<bool>,
}

impl Fake {
    fn spawn(&self, job: &mut Job) {
        let file = self.dir.join("bin/program");
        let bytes = fs::read(&file).unwrap();
        self.pids.set(self.pids.get() + 1);
        job.process = None;
        if bytes.ends_with(b"bad") {
            job.exit = Some(1);
            return;
        }
        job.process = Some(Process {
            pid: self.pids.get(),
            file: files::identity(&file).unwrap(),
            program: bytes,
        });
    }
    fn load(&self, plist: &Path) {
        let text: Value = serde_json::from_slice(&fs::read(plist).unwrap()).unwrap();
        let mut job = Job {
            plist: plist.into(),
            process: None,
            exit: None,
            ending: false,
        };
        self.spawn(&mut job);
        let label = text["Label"].as_str().unwrap().to_owned();
        assert!(self.jobs.borrow_mut().insert(label, job).is_none());
    }
    /// The host starts again. launchd starts what its boot directory holds.
    fn reboot(&self) {
        self.boots.set(self.boots.get() + 1);
        self.jobs.borrow_mut().clear();
        for entry in fs::read_dir(self.dir.join("boot")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|end| end == "plist") {
                self.load(&path);
            }
        }
    }
    /// The process of a label ends by itself, and launchd starts it again.
    fn crash(&self, label: &str) {
        let mut jobs = self.jobs.borrow_mut();
        self.spawn(jobs.get_mut(label).unwrap());
    }
    fn finish(&self) {
        self.working.set(false);
        self.jobs.borrow_mut().retain(|_, job| !job.ending);
    }
    /// Label, PID and program of each process that was not told to stop.
    fn active(&self) -> Vec<(String, i32, Vec<u8>)> {
        let jobs = self.jobs.borrow();
        let active = jobs.iter().filter(|(_, job)| !job.ending);
        active
            .filter_map(|(label, job)| {
                let process = job.process.as_ref()?;
                Some((label.clone(), process.pid, process.program.clone()))
            })
            .collect()
    }

    fn launchctl(&self, args: &[&str]) -> (i32, String) {
        let label = |target: &str| target.strip_prefix("system/").unwrap().to_owned();
        match args {
            ["print-disabled", "system"] => (0, self.disabled.borrow().clone()),
            ["print", _] if self.print_fails.get() => (1, String::new()),
            ["print", target] => {
                let label = label(target);
                let jobs = self.jobs.borrow();
                let Some(job) = jobs.get(&label) else {
                    return (113, String::new());
                };
                let (state, pid) = match &job.process {
                    Some(process) => ("running", format!("\tpid = {}\n", process.pid)),
                    None => ("spawn scheduled", String::new()),
                };
                let exit = match job.exit {
                    Some(code) => format!("{code}: EX_SCRIPTED"),
                    None => "(never exited)".into(),
                };
                let text = format!(
                    "{target} = {{\n\tpath = {}\n\tstate = {state}\n\tusername = _seat\n\
                     \tendpoints = {{\n\t\tpid = 1\n\t}}\n{pid}\tlast exit code = {exit}\n}}\n",
                    job.plist.display()
                );
                (0, text)
            }
            ["bootstrap", "system", _] if self.load_fails.get() => (5, String::new()),
            ["bootstrap", "system", plist] => {
                self.load(Path::new(plist));
                (if self.lost_reply.take() { 5 } else { 0 }, String::new())
            }
            ["kickstart", target] => {
                self.crash(&label(target));
                (0, String::new())
            }
            ["bootout", target] => {
                let mut jobs = self.jobs.borrow_mut();
                let Some(job) = jobs.get_mut(&label(target)) else {
                    return (113, String::new());
                };
                if self.crash_at_stop.take() {
                    self.spawn(job);
                }
                let again = std::mem::replace(&mut job.ending, true);
                (if again { 37 } else { 0 }, String::new())
            }
            ["kill", "SIGKILL", target] => {
                let label = label(target);
                let mut jobs = self.jobs.borrow_mut();
                let Some(job) = jobs.get_mut(&label) else {
                    return (113, String::new());
                };
                let killed = job.process.take().map(|process| process.program);
                self.kills.borrow_mut().extend(killed);
                if job.ending {
                    jobs.remove(&label);
                } else {
                    self.spawn(job);
                }
                (0, String::new())
            }
            _ => panic!("launchctl {args:?}"),
        }
    }
}

impl System for Fake {
    fn run(&self, program: &str, args: &[&str], most: Duration) -> Result<Output> {
        assert!(!most.is_zero());
        if self.hangs.borrow().as_ref() == Some(&args.join(" ")) {
            self.now.set(self.now.get() + most);
            return Ok(Output {
                timed_out: true,
                ..Default::default()
            });
        }
        if args[0] == "bootout" && self.deaf.get() > 0 {
            self.deaf.set(self.deaf.get() - 1);
            return Ok(Output {
                timed_out: true,
                ..Default::default()
            });
        }
        let (code, stdout) = match (program, args) {
            ("/usr/bin/id", ["-u", "_seat"]) => (0, "471\n".into()),
            ("/usr/bin/id", ["-u", "_deploy"]) => (0, format!("{}\n", self.deploy_uid)),
            ("/usr/bin/id", ["-Gn", "_seat"]) => (0, self.groups.borrow().clone()),
            ("/usr/sbin/sysctl", ["-n", "kern.bootsessionuuid"]) => {
                (0, format!("BOOT-{}\n", self.boots.get()))
            }
            // The definitions of these tests are JSON already.
            ("/usr/bin/plutil", ["-convert", "json", "-o", "-", "--", path]) => {
                (0, fs::read_to_string(path)?)
            }
            ("/usr/sbin/lsof", ["-nP", "-a", "-p", pid, "-d", "txt", "-F", "Di"]) => {
                let pid: i32 = pid.parse()?;
                let mut text = format!("p{pid}\nftxt\nD0x1\ni1\n");
                let mut jobs = self.jobs.borrow_mut();
                for job in jobs.values_mut() {
                    if job.process.as_ref().is_none_or(|p| p.pid != pid) {
                        continue;
                    }
                    let file = job.process.as_ref().unwrap().file.clone();
                    let (device, number) = file.split_once(':').unwrap();
                    let device: u64 = device.parse()?;
                    text = format!("{text}ftxt\nD{device:#x}\ni{number}\n");
                    if self.crash.take() {
                        self.spawn(job);
                    }
                }
                (0, text)
            }
            ("/bin/launchctl", args) => self.launchctl(args),
            _ => panic!("{program} {args:?}"),
        };
        Ok(Output {
            code: Some(code),
            stdout,
            ..Default::default()
        })
    }
    fn order(&self, program: &str, args: &[&str]) -> Result<()> {
        let line = format!("{program} {}", args.join(" "));
        self.shutdowns.borrow_mut().push(line);
        ensure!(!self.shutdown_fails.get(), "shutdown failed");
        self.reboot();
        Ok(())
    }
    fn now(&self) -> Duration {
        self.now.get()
    }
    fn pause(&self) {
        self.now.set(self.now.get() + Duration::from_millis(100));
        if !self.working.get() {
            self.jobs.borrow_mut().retain(|_, job| !job.ending);
        }
    }
    fn step(&self) -> Result<()> {
        match self.steps.get() {
            Some(0) => bail!("killed"),
            left => self.steps.set(left.map(|left| left - 1)),
        }
        Ok(())
    }
}

struct Fixture {
    place: Place,
    sys: Fake,
    _dir: tempfile::TempDir,
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

impl Fixture {
    /// What install supplies, by the table in the README.
    fn new(more: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let place =
            fixture::bootstrap(&root, "_deploy", more, ONE, program("one").as_slice()).unwrap();
        // As root the deploy login has to be another one, which owns the stage.
        let deploy_uid = if place.owner == 0 { 1 } else { place.owner };
        let sys = Fake {
            dir: root,
            jobs: RefCell::default(),
            pids: Cell::new(100),
            now: Cell::default(),
            deploy_uid,
            steps: Cell::default(),
            lost_reply: Cell::default(),
            deaf: Cell::default(),
            working: Cell::default(),
            groups: RefCell::new("staff everyone\n".into()),
            disabled: RefCell::new("disabled services = {\n\t\"other\" => disabled\n}\n".into()),
            print_fails: Cell::default(),
            crash: Cell::default(),
            crash_at_stop: Cell::default(),
            kills: RefCell::default(),
            boots: Cell::default(),
            load_fails: Cell::default(),
            hangs: RefCell::default(),
            shutdowns: RefCell::default(),
            shutdown_fails: Cell::default(),
        };
        let f = Self {
            place,
            sys,
            _dir: dir,
        };
        f.give(&f.sys.dir.join("stage"));
        if !more.is_empty() {
            fixture::pair(&f.place, [A, B], "_seat", 471).unwrap();
            for (name, label) in [("a.plist", A), ("b.plist", B)] {
                fixture::write(&f.place.base.join(name), f.plist(label), 0o644).unwrap();
            }
            fixture::write(&f.boot(), f.plist(A), 0o644).unwrap();
            f.sys.reboot();
        }
        f
    }
    fn service() -> Self {
        Self::new("manager launchd-pair\n")
    }
    fn bridge() -> Self {
        Self::new("manager launchd-pair\nhands_over yes\n")
    }

    fn plist(&self, label: &str) -> Vec<u8> {
        let plist = json!({"Label": label, "UserName": "_seat", "RunAtLoad": true,
            "ProgramArguments": [self.sys.dir.join("bin/program"), "serve"],
            "KeepAlive": {"SuccessfulExit": false}, "ExitTimeOut": 600});
        serde_json::to_vec(&plist).unwrap()
    }
    fn boot(&self) -> PathBuf {
        self.place.boot.join(format!("{A}.pair.plist"))
    }
    /// To the deploy login.
    fn give(&self, path: &Path) {
        if self.sys.deploy_uid != self.place.owner {
            std::os::unix::fs::chown(path, Some(self.sys.deploy_uid), None).unwrap();
        }
    }
    fn stage(&self, name: &str, stamp: &str) {
        let stage = self.sys.dir.join("stage");
        fs::write(stage.join("program"), program(name)).unwrap();
        fs::write(stage.join("commit"), format!("{stamp}\n")).unwrap();
        self.give(&stage.join("program"));
        self.give(&stage.join("commit"));
    }

    /// The newest process of the installed program: the one whose `up` the agent goes by.
    fn newest(&self) -> Option<i32> {
        let program = fs::read(self.sys.dir.join("bin/program")).unwrap();
        let active = self.sys.active().into_iter();
        let pids = active.filter(|(_, _, runs)| *runs == program);
        pids.map(|(_, pid, _)| pid).max()
    }
    /// The program of each process, also of those that were told to stop.
    fn all(&self) -> Vec<Vec<u8>> {
        let jobs = self.sys.jobs.borrow();
        let programs = jobs.values().filter_map(|job| job.process.as_ref());
        programs.map(|process| process.program.clone()).collect()
    }
    fn drain(&self, proved: &str) -> Result<String> {
        let path = self.sys.dir.join("stage/proved");
        fs::write(&path, proved).unwrap();
        self.give(&path);
        run(&self.place, &self.sys, Verb::Drain, None)
    }

    /// One call, by its arguments, as the agent makes it. Each one is another process.
    fn call(&self, args: &[&str]) -> Result<String> {
        if args == ["drain"]
            && let Some(pid) = self.newest()
        {
            return self.drain(&format!("{pid}\n"));
        }
        match Call::parse(args).unwrap() {
            Call::Supervised(verb) | Call::Plain(verb) => run(&self.place, &self.sys, verb, None),
            Call::Reserved => {
                let held = File::open(self.sys.dir.join("bin/program"))?;
                held.try_lock()?;
                run(&self.place, &self.sys, Verb::Install, Some(&held))
            }
        }
    }
    fn ok(&self, verb: &str) -> String {
        let args: &[&str] = match verb {
            "status" | "check" => &["--supervised", verb],
            "install" => &["--reserved", verb],
            _ => &[verb],
        };
        self.call(args).unwrap_or_else(|e| panic!("{verb}: {e:#}"))
    }
    fn refused(&self, args: &[&str], why: &str) {
        let error = format!("{:#}", self.call(args).unwrap_err());
        assert!(error.contains(why), "{args:?}: {error}");
    }

    /// Fetch, check and install, with the receipts that the agent wants.
    fn install(&self, name: &str, stamp: &str, base: &str) {
        self.stage(name, stamp);
        let out = self.ok("check");
        let (sum, line) = out.trim_end().split_once('\n').unwrap();
        assert_eq!(sum, hex::encode(sha2_of(&program(name))));
        let (main, prior) = receipt(line, "checked").unwrap();
        assert_eq!(
            (main.stamp().as_str(), prior.stamp().as_str()),
            (stamp, base)
        );
        self.ok("install");
        self.installed(stamp, Some(base));
    }
    fn installed(&self, stamp: &str, prior: Option<&str>) {
        let Inspection::Complete {
            installed,
            previous,
        } = parse(&self.ok("status")).unwrap()
        else {
            panic!("incomplete");
        };
        assert_eq!(installed.stamp(), stamp);
        assert_eq!(previous.map(|image| image.stamp()).as_deref(), prior);
    }
    /// One slot runs, and this program.
    fn runs(&self, label: &str, name: &str) -> i32 {
        let active = self.sys.active();
        let [(found, pid, bytes)] = &active[..] else {
            panic!("{} active", active.len());
        };
        assert_eq!((found.as_str(), bytes), (label, &program(name)));
        *pid
    }
    fn selected(&self, text: &str) {
        assert_eq!(self.ok("selection"), format!("{text}\n"));
    }

    fn client(&self, letter: &str, pid: i32, name: &str) {
        let bin = self.sys.dir.join("bin");
        let selected = bin.join("client-slot");
        let client = bin.join(format!("client-{letter}"));
        let identity = files::with(&client, ".pid");
        assert_eq!(text(&selected).unwrap(), format!("{letter}\n"));
        let boot = self.sys.boots.get();
        assert_eq!(text(&identity).unwrap(), format!("BOOT-{boot} {pid}\n"));
        assert_eq!(fs::read(&client).unwrap(), program(name));
        for (file, expected) in [(selected, 0o644), (identity, 0o644), (client, 0o755)] {
            self.place.trusted(&file, false).unwrap();
            assert_eq!(mode(&file).unwrap(), expected);
        }
    }
}

fn sha2_of(bytes: &[u8]) -> Vec<u8> {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).to_vec()
}

#[test]
fn only_the_fixed_verbs_are_taken() {
    for args in [
        &[][..],
        &["install"],
        &["status", "extra"],
        &["--supervised", "install"],
        &["--reserved", "rollback"],
        &["--reserved", "install-idle"],
        &["start-c"],
        &["reboot"],
        &["check", "/elsewhere"],
    ] {
        assert_eq!(Call::parse(args), None, "{args:?}");
    }
}

#[test]
fn a_command_rolls_twice_and_goes_back() {
    let f = Fixture::new("");
    let journal = f.place.base.join("private/live/journal");
    let first = fs::read_to_string(&journal).unwrap();
    fs::write(&journal, format!("install {TWO} over {ONE}\n{first}")).unwrap();
    f.installed(ONE, None);
    f.ok("verify");
    f.install("two", TWO, ONE);
    f.install("three", THREE, TWO);
    assert_eq!(
        fs::read_to_string(&journal).unwrap(),
        format!("install {THREE} over {TWO}\n")
    );
    f.ok("rollback");
    assert_eq!(
        fs::read_to_string(&journal).unwrap(),
        format!("rollback {TWO} over {THREE}\n")
    );
    f.installed(TWO, Some(THREE));
    assert_eq!(
        fs::read(f.sys.dir.join("bin/program")).unwrap(),
        program("two")
    );
    f.refused(&["rollback"], "no install to roll back");
    f.install("three", THREE, TWO);
    for verb in ["selection", "start-b", "drain", "abandon"] {
        f.refused(&[verb], "not a service");
    }
}

#[test]
fn a_service_rolls_twice_with_no_step_of_the_owner() {
    let f = Fixture::service();
    assert!(f.ok("verify").ends_with("ready to roll\n"));
    f.install("two", TWO, ONE);
    f.refused(&["start-a"], "stale selection");
    f.ok("start-b");
    f.selected("start b");
    assert_eq!(f.sys.active().len(), 2);
    f.refused(&["start-b"], "stale selection");
    f.ok("drain");
    f.selected("b");
    let pid = f.runs(B, "two");
    f.ok("drain");
    assert_eq!(f.runs(B, "two"), pid);
    f.install("three", THREE, TWO);
    f.ok("start-a");
    f.ok("drain");
    f.selected("a");
    f.runs(A, "three");
    f.sys.reboot();
    f.runs(A, "three");
    f.ok("verify");
}

#[test]
fn a_version_that_does_not_start_leaves_the_old_one_and_can_be_followed() {
    let f = Fixture::service();
    f.install("bad", TWO, ONE);
    f.refused(&["start-b"], "failed at its start");
    f.runs(A, "one");
    f.selected("start b");
    f.ok("rollback");
    f.ok("abandon");
    f.ok("abandon");
    f.installed(ONE, Some(TWO));
    f.selected("a");
    f.runs(A, "one");
    f.install("three", THREE, ONE);
    f.ok("start-b");
    f.ok("drain");
    f.runs(B, "three");
}

/// The agent found the new version not healthy, before the switch and in the middle of it.
#[test]
fn a_version_that_starts_and_then_fails_is_taken_back() {
    for step in ["start b", "switch b"] {
        let f = Fixture::service();
        f.install("two", TWO, ONE);
        f.ok("start-b");
        if step == "switch b" {
            // Killed after the boot definition was replaced.
            f.sys.steps.set(Some(2));
            f.refused(&["drain"], "killed");
            f.sys.steps.set(None);
        }
        f.selected(step);
        f.ok("rollback");
        f.ok("abandon");
        let slot = if step == "start b" {
            ("a", A)
        } else {
            ("b", B)
        };
        f.selected(slot.0);
        f.runs(slot.1, "one");
        f.sys.reboot();
        f.runs(slot.1, "one");
        f.ok("verify");
    }
}

/// The host started again before the drain. launchd starts the old slot alone, from the new
/// program, and that is the process that the agent proves.
#[test]
fn a_drain_keeps_the_proved_process_whichever_slot_it_has() {
    for f in [Fixture::service(), Fixture::bridge()] {
        f.install("two", TWO, ONE);
        f.ok("start-b");
        f.sys.reboot();
        let pid = f.runs(A, "two");
        f.ok("drain");
        f.selected("a");
        assert_eq!(f.runs(A, "two"), pid);
        f.ok("verify");
        f.sys.reboot();
        f.runs(A, "two");
        f.install("three", THREE, TWO);
        f.ok("start-b");
        f.ok("drain");
        f.runs(B, "three");
    }
}

#[test]
fn a_drain_without_the_proof_of_a_running_process_changes_nothing() {
    let f = Fixture::bridge();
    let old = f.runs(A, "one");
    f.install("two", TWO, ONE);
    f.ok("start-b");
    let run_drain = || run(&f.place, &f.sys, Verb::Drain, None);
    for (proof, why) in [
        ("99999\n".to_owned(), "does not run"),
        (format!("{old}\n"), "does not run the installed program"),
        ("0\n".into(), "invalid proof"),
        ("two\n".into(), "invalid proof"),
        ("1".repeat(17), "size limit"),
    ] {
        let error = format!("{:#}", f.drain(&proof).unwrap_err());
        assert!(error.contains(why), "{proof}: {error}");
        f.selected("start b");
        assert_eq!(f.sys.active().len(), 2);
    }
    // Each proof serves once.
    f.drain("99999\n").unwrap_err();
    let error = format!("{:#}", run_drain().unwrap_err());
    assert!(error.contains("cannot open proved"), "{error}");
    f.ok("drain");
    f.runs(B, "two");
}

/// No answer in time does not say that launchd took the request.
#[test]
fn a_stop_that_launchd_did_not_take_is_no_drain() {
    let f = Fixture::bridge();
    f.install("two", TWO, ONE);
    f.ok("start-b");
    f.sys.deaf.set(2);
    f.refused(&["drain"], "was not told to stop");
    f.selected("switch b");
    assert_eq!(f.sys.active().len(), 2);
    f.sys.deaf.set(1);
    f.ok("drain");
    f.selected("b");
    f.runs(B, "two");
}

#[test]
fn a_start_goes_on_after_a_lost_reply() {
    let f = Fixture::service();
    f.install("two", TWO, ONE);
    f.sys.lost_reply.set(true);
    f.ok("start-b");
    f.ok("drain");
    f.runs(B, "two");
}

/// What the agent does after its own restart: take back what is incomplete, and finish
/// what is installed.
fn recover(f: &Fixture, base: &str, main: &str) {
    let service = f.place.base.join("labels").exists();
    match parse(&f.ok("status")).unwrap() {
        Inspection::Incomplete { candidate, prior } => {
            assert_eq!(candidate.stamp(), main);
            assert_eq!(prior.stamp(), base);
            f.ok("rollback");
            f.installed(base, Some(main));
            if service {
                f.ok("abandon");
            }
        }
        Inspection::Complete { installed, .. } if installed.stamp() == main && service => {
            if f.ok("selection") == "a\n" {
                f.ok("start-b");
            }
            if f.newest().is_some() {
                f.ok("drain");
                return;
            }
            // Cut off before the new slot started, so no process ever proves the version.
            f.ok("rollback");
            f.installed(base, Some(main));
            f.ok("abandon");
        }
        Inspection::Complete { .. } => {}
    }
}

/// Killed before each of its lasting changes in turn, with and without a restart of the
/// host for managed workers. Never do two versions stay, or none, and the next roll works.
#[test]
fn a_roll_that_is_cut_off_anywhere_ends_with_one_worker_and_can_be_followed() {
    for kind in [
        "",
        "manager launchd-pair\n",
        "manager launchd-pair\nhands_over yes\n",
    ] {
        let reboots: &[bool] = if kind.is_empty() {
            &[false]
        } else {
            &[false, true]
        };
        for &reboot in reboots {
            let mut cuts = 0;
            loop {
                let f = Fixture::new(kind);
                f.stage("two", TWO);
                f.ok("check");
                f.sys.steps.set(Some(cuts));
                let mut calls: Vec<&[&str]> = vec![&["--reserved", "install"]];
                if !kind.is_empty() {
                    calls.push(&["start-b"]);
                    calls.push(&["drain"]);
                }
                let whole = calls.iter().all(|args| f.call(args).is_ok());
                f.sys.steps.set(None);
                if reboot {
                    f.sys.reboot();
                    assert_eq!(f.sys.active().len(), 1, "{kind} cut {cuts}");
                }
                recover(&f, ONE, TWO);
                f.sys.finish();
                let Inspection::Complete { installed, .. } = parse(&f.ok("status")).unwrap() else {
                    panic!("{kind} cut {cuts}: incomplete");
                };
                let installed = installed.stamp();
                let name = if installed == TWO { "two" } else { "one" };
                if !kind.is_empty() {
                    let slot = f.ok("selection");
                    let (label, next) = match slot.as_str() {
                        "a\n" => (A, "start-b"),
                        "b\n" => (B, "start-a"),
                        _ => panic!("{kind} cut {cuts}: {slot}"),
                    };
                    f.runs(label, name);
                    f.install("three", THREE, &installed);
                    f.ok(next);
                    f.ok("drain");
                    f.sys.finish();
                    f.sys.reboot();
                    f.runs(if label == A { B } else { A }, "three");
                } else {
                    f.install("three", THREE, &installed);
                }
                if whole {
                    assert_eq!(name, "two");
                    break;
                }
                cuts += 1;
            }
            assert!(cuts > 4, "{kind}: {cuts}");
        }
    }
}

#[test]
fn a_roll_back_that_is_cut_off_anywhere_can_be_repeated() {
    for (reboot, hands_over) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut cuts = 0;
        loop {
            let f = match hands_over {
                true => Fixture::bridge(),
                false => Fixture::service(),
            };
            f.install("two", TWO, ONE);
            f.ok("start-b");
            f.sys.steps.set(Some(cuts));
            let whole = ["rollback", "abandon"].iter().all(|v| f.call(&[v]).is_ok());
            f.sys.steps.set(None);
            if reboot {
                f.sys.reboot();
            }
            // The agent ignores the reply of this one, and judges the status after it.
            let _ = f.call(&["rollback"]);
            f.installed(ONE, Some(TWO));
            f.ok("abandon");
            f.selected("a");
            f.runs(A, "one");
            f.ok("verify");
            if whole {
                break;
            }
            cuts += 1;
        }
        assert!(cuts > 4, "{cuts}");
    }
}

#[test]
fn what_was_checked_is_what_is_installed() {
    let f = Fixture::new("");
    f.stage("two", TWO);
    f.ok("check");
    f.stage("three", THREE);
    f.ok("install");
    f.installed(TWO, Some(ONE));
    assert_eq!(
        fs::read(f.sys.dir.join("bin/program")).unwrap(),
        program("two")
    );
    // A check is good for one install.
    f.refused(&["--reserved", "install"], "check required");
    f.ok("check");
    fs::write(f.place.base.join("private/a/new/program"), program("other")).unwrap();
    f.refused(&["--reserved", "install"], "digest mismatch");
    f.installed(TWO, Some(ONE));
    // The profile is part of what was checked.
    let profile = f.place.base.join("profile");
    fs::write(&profile, format!("{}\n", text(&profile).unwrap())).unwrap();
    f.refused(&["--supervised", "status"], "digest mismatch");
}

/// The agent stages the program for itself alone (hgl-ai#6617).
#[test]
fn a_program_that_is_private_in_the_stage_is_installed_executable() {
    let f = Fixture::new("");
    f.stage("two", TWO);
    chmod(&f.sys.dir.join("stage/program"), 0o600);
    f.ok("check");
    f.ok("install");
    f.installed(TWO, Some(ONE));
    let binary = f.sys.dir.join("bin/program");
    assert_eq!(fs::read(&binary).unwrap(), program("two"));
    let mode = binary.metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o755);
}

#[test]
fn a_candidate_of_another_type_or_owner_is_refused() {
    let f = Fixture::new("");
    let stage = f.sys.dir.join("stage");
    f.stage("two", "main");
    f.refused(&["--supervised", "check"], "invalid ticket");
    f.stage("two", &TWO.to_uppercase().replace('2', "g"));
    f.refused(&["--supervised", "check"], "invalid release");
    f.stage("two", TWO);
    fs::write(stage.join("program"), b"").unwrap();
    f.refused(&["--supervised", "check"], "size limit");
    fs::remove_file(stage.join("program")).unwrap();
    std::os::unix::fs::symlink(f.sys.dir.join("bin/program"), stage.join("program")).unwrap();
    f.refused(&["--supervised", "check"], "cannot open program");
    fs::remove_file(stage.join("program")).unwrap();
    f.stage("two", TWO);
    chmod(&stage, 0o755);
    f.refused(&["--supervised", "check"], "unsafe");
    chmod(&stage, 0o700);

    // The files are of this process, so the deploy login gets another UID.
    let mut f = f;
    f.sys.deploy_uid += 1;
    f.refused(&["--supervised", "check"], "unsafe");
    f.sys.deploy_uid = 0;
    f.refused(&["--supervised", "status"], "unsafe deploy user");
}

#[test]
fn nothing_that_others_can_write_is_trusted() {
    let mut f = Fixture::service();
    for path in [
        "unit",
        "unit/profile",
        "unit/labels",
        "unit/a.plist",
        "bin",
        "boot",
        "boot/org.example.unit.pair.plist",
    ] {
        let path = f.sys.dir.join(path);
        let before = mode(&path).unwrap();
        chmod(&path, before | 0o020);
        f.refused(&["verify"], "unprotected");
        chmod(&path, before);
    }
    f.ok("verify");
    // The same bytes, but by a link.
    fs::remove_file(f.boot()).unwrap();
    std::os::unix::fs::symlink(f.place.base.join("a.plist"), f.boot()).unwrap();
    f.refused(&["verify"], "unprotected");
    f.place.owner += 1;
    f.refused(&["--supervised", "status"], "unprotected");
}

#[test]
fn an_install_needs_the_lock_on_the_program_that_is_installed() {
    let f = Fixture::new("");
    f.stage("two", TWO);
    f.ok("check");
    let install = |held: &File| {
        let error = run(&f.place, &f.sys, Verb::Install, Some(held)).unwrap_err();
        assert!(format!("{error:#}").contains("reservation required"));
    };
    install(&File::open(f.sys.dir.join("stage/program")).unwrap());
    let other = File::open(f.sys.dir.join("bin/program")).unwrap();
    other.try_lock().unwrap();
    install(&File::open(f.sys.dir.join("bin/program")).unwrap());
    drop(other);
    let state = File::open(f.place.base.join("private")).unwrap();
    state.try_lock().unwrap();
    f.refused(&["--supervised", "status"], "busy");
    drop(state);
    f.ok("install");
}

/// Nothing starts as root, as an admin, or as another account than the assigned one.
#[test]
fn a_service_starts_only_as_its_assigned_role() {
    let f = Fixture::service();
    f.install("two", TWO, ONE);
    for groups in ["staff admin\n", "wheel\n", ""] {
        *f.sys.groups.borrow_mut() = groups.into();
        assert!(f.call(&["start-b"]).is_err(), "{groups}");
    }
    *f.sys.groups.borrow_mut() = "staff\n".into();
    let user = f.place.base.join("service-user");
    for (text, why) in [
        ("_seat 472\n", "is not UID"),
        ("_seat 0\n", "as root"),
        ("_seat 471 more\n", "bad service-user"),
    ] {
        fs::write(&user, text).unwrap();
        f.refused(&["start-b"], why);
    }
    fs::write(&user, "_seat 471\n").unwrap();
    let path = f.place.base.join("b.plist");
    let good: Value = serde_json::from_slice(&f.plist(B)).unwrap();
    for (key, value) in [
        ("Label", json!("org.example.other")),
        ("UserName", json!("root")),
        ("UserName", Value::Null),
        ("GroupName", json!("wheel")),
        ("ProgramArguments", json!(["/bin/sh"])),
        ("Program", json!("/bin/sh")),
        ("Disabled", json!(false)),
        ("RunAtLoad", json!(false)),
        ("KeepAlive", json!(false)),
        ("ExitTimeOut", json!(0)),
        ("ExitTimeOut", Value::Null),
    ] {
        let mut plist = good.clone();
        plist[key] = value;
        fs::write(&path, plist.to_string()).unwrap();
        f.refused(&["start-b"], key);
    }
    fs::write(&path, good.to_string()).unwrap();
    f.selected("a");
    f.runs(A, "one");
    f.ok("start-b");
}

#[test]
fn a_pair_that_is_not_settled_is_not_rolled() {
    let f = Fixture::service();
    f.stage("two", TWO);
    let refused = |why: &str| {
        f.ok("check");
        f.refused(&["--reserved", "install"], why);
        f.installed(ONE, None);
    };
    f.sys.load(&f.place.base.join("b.plist"));
    refused("is still loaded");
    f.sys.reboot();
    let before = f.sys.disabled.replace(format!("\t\"{B}\" => disabled\n"));
    refused("is disabled in launchd");
    *f.sys.disabled.borrow_mut() = before;
    fs::write(f.boot(), f.plist(B)).unwrap();
    refused("does not hold the definition");
    fs::write(f.boot(), f.plist(A)).unwrap();
    f.sys.print_fails.set(true);
    refused("cannot inspect");
    f.sys.print_fails.set(false);
    f.sys.jobs.borrow_mut().get_mut(A).unwrap().process = None;
    refused("does not run");
    f.sys.jobs.borrow_mut().clear();
    // A service of the same label from elsewhere.
    let other = f.sys.dir.join("bin/other.plist");
    fs::write(&other, f.plist(A)).unwrap();
    f.sys.load(&other);
    refused("another definition");
    f.sys.reboot();
    f.ok("check");
    f.ok("install");
}

/// A drain waits for the outgoing process, up to `manager_seconds`, and can be repeated.
#[test]
fn a_drain_waits_for_the_end_of_the_outgoing_process() {
    let f = Fixture::service();
    let seconds = f.place.base.join("manager_seconds");
    fs::write(&seconds, "60\n").unwrap();
    chmod(&seconds, 0o644);
    assert!(f.ok("verify").contains("limit 60 seconds\n"));
    fs::write(&seconds, "0\n").unwrap();
    assert!(
        f.ok("verify")
            .contains("limit 60 seconds (manager_seconds refused")
    );
    f.install("two", TWO, ONE);
    f.ok("start-b");
    f.sys.working.set(true);
    let from = f.sys.now();
    f.refused(&["drain"], "no end within 60 seconds");
    assert!(f.sys.now() - from <= Duration::from_secs(61));
    f.selected("switch b");
    f.runs(B, "two");
    f.sys.finish();
    f.ok("drain");
    f.selected("b");
    f.runs(B, "two");
}

#[test]
fn the_client_follows_the_serving_process_through_handover_and_rollback() {
    let f = Fixture::bridge();
    let old = f.runs(A, "one");
    f.install("two", TWO, ONE);
    f.client("a", old, "one");
    f.ok("start-b");
    f.client("a", old, "one");
    f.ok("rollback");
    f.ok("abandon");
    f.client("a", old, "one");

    f.install("two", TWO, ONE);
    f.ok("start-b");
    let proved = f.newest().unwrap();
    f.sys.working.set(true);
    f.drain(&format!("{proved}\n")).unwrap();
    f.client("b", proved, "two");
    assert_eq!(f.sys.jobs.borrow().len(), 2);
    f.sys.finish();
    f.ok("rollback");
    f.ok("abandon");
    f.client("b", f.runs(B, "one"), "one");
}

#[test]
fn the_client_identity_is_refreshed_when_the_old_slot_proves_after_reboot() {
    let f = Fixture::bridge();
    f.install("two", TWO, ONE);
    f.ok("start-b");
    f.sys.reboot();
    let pid = f.runs(A, "two");
    f.ok("drain");
    f.client("a", pid, "two");
}

#[test]
fn a_writable_bin_cannot_receive_a_client_selection() {
    let f = Fixture::bridge();
    f.stage("two", TWO);
    f.ok("check");
    let bin = f.sys.dir.join("bin");
    chmod(&bin, 0o775);
    f.refused(&["--reserved", "install"], "unprotected");
    assert!(!bin.join("client-slot").exists());
    assert!(!bin.join("client-a").exists());
}

#[test]
fn a_restart_during_the_image_check_does_not_publish_a_stale_proof() {
    let f = Fixture::bridge();
    let old = f.runs(A, "one");
    f.install("two", TWO, ONE);
    f.ok("start-b");
    f.sys.crash.set(true);
    f.refused(&["drain"], "the service restarted");
    f.selected("start b");
    f.client("a", old, "one");
    f.ok("drain");
    f.client("b", f.runs(B, "two"), "two");
}

/// The old process works on for longer than the helper can wait. It is not ended with a
/// version that fails, and holds the next roll until its end.
#[test]
fn a_unit_that_hands_over_keeps_the_work_of_its_old_process() {
    let f = Fixture::bridge();
    let old = f.runs(A, "one");
    f.install("two", TWO, ONE);
    f.ok("start-b");
    f.ok("rollback");
    f.ok("abandon");
    f.ok("abandon");
    assert_eq!(f.runs(A, "one"), old);
    // The file is another one now, with the bytes of the program that still runs.
    f.install("two", TWO, ONE);
    f.ok("start-b");
    f.sys.working.set(true);
    f.ok("drain");
    f.selected("b");
    let two = f.runs(B, "two");
    assert_eq!(f.sys.jobs.borrow().len(), 2);
    f.stage("three", THREE);
    f.ok("check");
    f.refused(&["--reserved", "install"], "has not finished its work");
    f.sys.finish();
    assert_eq!(f.runs(B, "two"), two);
    f.install("three", THREE, TWO);
    f.ok("start-a");
    f.ok("drain");
    f.runs(A, "three");
}

/// The old process crashed while the new program was in place, so launchd started it from
/// that one. It ends, also if it crashes again while it is looked at.
#[test]
fn a_process_of_the_version_taken_back_does_not_stay() {
    for crash in [false, true] {
        let f = Fixture::bridge();
        f.install("two", TWO, ONE);
        f.sys.crash(A);
        f.runs(A, "two");
        f.ok("rollback");
        f.sys.crash.set(crash);
        f.ok("abandon");
        let pid = f.runs(A, "one");
        f.ok("abandon");
        assert_eq!(f.runs(A, "one"), pid);
    }
}

/// The same in the middle of the switch: the old slot has the version taken back, and would
/// work on with it for as long as its work takes.
#[test]
fn an_interrupted_switch_leaves_no_process_of_the_version_taken_back() {
    for crash in [false, true] {
        let f = Fixture::bridge();
        f.install("two", TWO, ONE);
        f.ok("start-b");
        f.sys.steps.set(Some(2));
        f.refused(&["drain"], "killed");
        f.sys.steps.set(None);
        f.selected("switch b");
        if crash {
            f.sys.crash(A);
        }
        f.ok("rollback");
        f.sys.working.set(true);
        // Only a slot that runs alone needs no new start for its proof.
        assert_eq!(f.ok("abandon"), if crash { "alone\n" } else { "" });
        assert_eq!(f.all(), vec![program("one"); if crash { 1 } else { 2 }]);
        f.selected("b");
        f.sys.finish();
        f.runs(B, "one");
    }
}

/// The same after the drain, whose reply was lost: the agent asked again, found the new
/// process failed and took the roll back.
#[test]
fn a_complete_switch_leaves_no_process_of_the_version_taken_back() {
    let f = Fixture::bridge();
    f.install("two", TWO, ONE);
    f.ok("start-b");
    let new = f.newest().unwrap();
    f.sys.crash(A);
    f.sys.working.set(true);
    f.drain(&format!("{new}\n")).unwrap();
    f.selected("b");
    assert_eq!(f.all(), [program("two"), program("two")]);
    f.ok("rollback");
    assert_eq!(f.ok("abandon"), "alone\n");
    assert_eq!(f.all(), [program("one")]);
    f.runs(B, "one");
}

/// launchd starts a process of the version put back right before it takes the stop of the
/// rejected one. That one ends in its own time, and then the slot starts again: by the next
/// call of the agent, or by a restart of the host, after which nothing is left to do.
#[test]
fn a_process_of_the_version_put_back_is_never_killed() {
    for reboot in [false, true] {
        let f = Fixture::bridge();
        f.install("two", TWO, ONE);
        f.sys.crash(A);
        f.ok("rollback");
        f.sys.crash_at_stop.set(true);
        f.sys.working.set(true);
        for _ in 0..2 {
            assert_eq!(f.ok("abandon"), "pending\n");
            assert_eq!(f.all(), [program("one")]);
            f.refused(&["verify"], "not finished");
        }
        assert!(f.sys.kills.borrow().is_empty());
        f.sys.finish();
        if reboot {
            f.sys.reboot();
        } else {
            assert_eq!(f.ok("abandon"), "alone\n");
        }
        f.runs(A, "one");
        f.ok("verify");
        f.install("three", THREE, ONE);
        f.ok("start-b");
        f.ok("drain");
        f.runs(B, "three");
    }
}

/// A unit that does not hand over drains too. Its slots end independently, before the switch
/// and in the middle of it, and the selected one starts again once and works on.
#[test]
fn an_abandon_goes_on_once_the_work_of_a_service_is_done() {
    for (switch, reboot) in [(false, false), (true, false), (false, true), (true, true)] {
        let f = Fixture::service();
        f.install("two", TWO, ONE);
        f.ok("start-b");
        if switch {
            // Killed right before the old slot was told to stop.
            f.sys.steps.set(Some(2));
            f.refused(&["drain"], "killed");
            f.sys.steps.set(None);
        }
        let (letter, label) = if switch { ("b", B) } else { ("a", A) };
        f.ok("rollback");
        f.sys.working.set(true);
        assert_eq!(f.ok("abandon"), "pending\n");
        f.selected(letter);
        assert!(f.sys.active().is_empty());
        if reboot {
            f.sys.reboot();
            f.runs(label, "one");
            f.ok("verify");
            continue;
        }
        f.sys.jobs.borrow_mut().remove(label);
        assert_eq!(f.ok("abandon"), "pending\n");
        let pid = f.runs(label, "one");
        assert_eq!(f.ok("abandon"), "pending\n");
        f.refused(&["verify"], "not finished");
        f.sys.finish();
        assert_eq!(f.ok("abandon"), "alone\n");
        assert_eq!(f.runs(label, "one"), pid);
        f.ok("verify");
    }
}

/// Both slots run the version taken back. The old one ends, whatever becomes of the other.
#[test]
fn trouble_in_the_selected_slot_does_not_keep_rejected_work_in_the_other() {
    for refused in [false, true] {
        let f = Fixture::bridge();
        f.install("two", TWO, ONE);
        f.ok("start-b");
        let new = f.newest().unwrap();
        f.sys.crash(A);
        f.sys.working.set(true);
        f.drain(&format!("{new}\n")).unwrap();
        f.ok("rollback");
        if refused {
            f.sys.load_fails.set(true);
            f.refused(&["abandon"], "cannot load");
            assert!(f.all().is_empty());
            f.sys.load_fails.set(false);
        } else {
            // The selected slot has a process of the version put back, which works on.
            f.sys.crash_at_stop.set(true);
            assert_eq!(f.ok("abandon"), "pending\n");
            assert_eq!(f.all(), [program("one")]);
            f.sys.finish();
        }
        f.refused(&["verify"], "not finished");
        assert_eq!(f.ok("abandon"), "alone\n");
        f.runs(B, "one");
        f.ok("verify");
    }
}

/// The same with a launchctl that hangs on the selected slot: it uses up its own part of the
/// time and no more.
#[test]
fn a_hanging_call_for_the_selected_slot_leaves_time_to_end_the_other() {
    for (call, left) in [("bootstrap", 0), ("bootout", 1), ("print", 1)] {
        let f = Fixture::bridge();
        f.install("two", TWO, ONE);
        f.ok("start-b");
        let new = f.newest().unwrap();
        f.sys.crash(A);
        f.sys.working.set(true);
        f.drain(&format!("{new}\n")).unwrap();
        f.ok("rollback");
        let target = match call {
            "bootstrap" => format!("system {}", f.place.base.join("b.plist").display()),
            _ => format!("system/{B}"),
        };
        *f.sys.hangs.borrow_mut() = Some(format!("{call} {target}"));
        let from = f.sys.now();
        f.call(&["abandon"]).unwrap_err();
        assert!(f.sys.now() - from <= Duration::from_secs(541), "{call}");
        assert!(!f.sys.jobs.borrow().contains_key(A), "{call}");
        assert_eq!(f.all(), vec![program("two"); left], "{call}");
        *f.sys.hangs.borrow_mut() = None;
        assert_eq!(f.ok("abandon"), "alone\n", "{call}");
        f.runs(B, "one");
        f.ok("verify");
    }
}

#[test]
fn a_unit_that_hands_over_has_to_be_a_program_that_can_be_told() {
    let f = Fixture::bridge();
    let stage = f.sys.dir.join("stage");
    f.stage("two", TWO);
    fs::write(stage.join("program"), "#!/bin/sh\n").unwrap();
    f.ok("check");
    f.refused(&["--reserved", "install"], "no Mach-O program");
    // The service was started from a file that is not the installed one.
    let other = f.sys.dir.join("bin/program");
    fs::rename(&other, f.sys.dir.join("bin/before")).unwrap();
    fs::write(&other, program("one")).unwrap();
    chmod(&other, 0o755);
    f.stage("two", TWO);
    f.ok("check");
    f.refused(
        &["--reserved", "install"],
        "does not run the installed program",
    );
    f.installed(ONE, None);
}

/// The file of the reboot helper, in the directory of the unit.
fn reboot_helper(f: &Fixture) -> PathBuf {
    let path = f.place.base.join("hgl-ai-reboot");
    fs::write(&path, program("reboot")).unwrap();
    chmod(&path, 0o755);
    path
}

#[test]
fn the_reboot_helper_takes_its_one_word_and_no_other() {
    assert!(reboot::asked(&["reboot"]));
    for args in [
        &[][..],
        &[""],
        &["Reboot"],
        &["-r"],
        &["now"],
        &["halt"],
        &["status"],
        &["--supervised", "reboot"],
        &["reboot", "now"],
        &["reboot", "reboot"],
        &["reboot", "/elsewhere"],
    ] {
        assert!(!reboot::asked(args), "{args:?}");
    }
}

#[test]
fn a_planned_restart_is_asked_for_once_and_launchd_starts_the_selected_slot() {
    let f = Fixture::service();
    let path = reboot_helper(&f);
    let (boots, before) = (f.sys.boots.get(), f.runs(A, "one"));
    reboot::run(&f.place, &path, &f.sys).unwrap();
    assert_eq!(*f.sys.shutdowns.borrow(), ["/sbin/shutdown -r now"]);
    assert_eq!(f.sys.boots.get(), boots + 1);
    assert_ne!(f.runs(A, "one"), before);
}

#[test]
fn a_failed_shutdown_is_an_error_and_is_not_asked_again() {
    let f = Fixture::service();
    let path = reboot_helper(&f);
    let boots = f.sys.boots.get();
    f.sys.shutdown_fails.set(true);
    assert!(reboot::run(&f.place, &path, &f.sys).is_err());
    assert_eq!(f.sys.shutdowns.borrow().len(), 1);
    assert_eq!(f.sys.boots.get(), boots);
}

#[test]
fn an_unsafe_reboot_helper_restarts_nothing() {
    let mut f = Fixture::service();
    let path = reboot_helper(&f);
    let refused = |f: &Fixture, path: &Path| {
        let error = reboot::run(&f.place, path, &f.sys).unwrap_err();
        assert!(format!("{error:#}").contains("unprotected"), "{error:#}");
    };
    // The file and a directory above it, for the group and for all.
    for unsafe_path in [path.clone(), f.place.base.clone()] {
        let before = mode(&unsafe_path).unwrap();
        for more in [0o020, 0o002] {
            chmod(&unsafe_path, before | more);
            refused(&f, &path);
        }
        chmod(&unsafe_path, before);
    }
    let link = f.place.base.join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    refused(&f, &link);
    refused(&f, &f.place.base.join("missing"));
    f.place.owner += 1;
    refused(&f, &path);
    f.place.owner -= 1;
    assert!(f.sys.shutdowns.borrow().is_empty());
    reboot::run(&f.place, &path, &f.sys).unwrap();
}

#[test]
fn cleanup_retries_a_lost_bootout_without_reading_the_fixture() {
    let f = Fixture::service();
    fs::remove_file(f.place.base.join("profile")).unwrap();
    f.sys.deaf.set(1);
    f.sys.working.set(true);
    fixture::cleanup(&f.sys, &[A.into(), B.into()]).unwrap();
    assert!(f.sys.jobs.borrow().is_empty());
    assert_eq!(f.sys.kills.borrow().len(), 1);
}

#[test]
fn cleanup_reports_the_unconfirmed_label_and_still_removes_the_other() {
    let f = Fixture::service();
    f.sys.load(&f.place.base.join("b.plist"));
    f.sys.deaf.set(2);
    let error = fixture::cleanup(&f.sys, &[A.into(), B.into()]).unwrap_err();
    assert!(error.to_string().contains(&format!("system/{A}:")));
    assert!(f.sys.jobs.borrow().contains_key(A));
    assert!(!f.sys.jobs.borrow().contains_key(B));
    assert_eq!(f.sys.kills.borrow().len(), 1);
}

#[test]
fn a_failed_print_does_not_confirm_cleanup_of_either_label() {
    let f = Fixture::service();
    f.sys.print_fails.set(true);
    let error = fixture::cleanup(&f.sys, &[A.into(), B.into()]).unwrap_err();
    for label in [A, B] {
        assert!(error.to_string().contains(&format!("system/{label}:")));
    }
    assert!(f.sys.jobs.borrow().is_empty());
}

#[test]
fn only_a_denial_inside_a_sandbox_withholds_the_rehearsal() {
    let answer = |code, stderr: &str| -> Result<Output> {
        Ok(Output {
            code,
            stderr: stderr.into(),
            ..Default::default()
        })
    };
    let unstarted =
        |errno| -> Result<Output> { Err(std::io::Error::from_raw_os_error(errno).into()) };
    let refused = || {
        answer(
            Some(1),
            "Could not print domain: 1: Operation not permitted\n",
        )
    };
    let read = |confined, probe| fixture::access("user/471", confined, probe);
    for denied in [refused(), unstarted(libc::EPERM)] {
        assert_eq!(read(true, denied).unwrap(), fixture::Access::Withheld);
    }
    for denied in [refused(), unstarted(libc::EPERM)] {
        let error = format!("{:#}", read(false, denied).unwrap_err());
        assert!(error.contains("user/471") && error.contains("not permitted"));
    }

    for confined in [true, false] {
        let usable = read(confined, answer(Some(0), "")).unwrap();
        assert_eq!(usable, fixture::Access::Usable);
        let absent = answer(Some(113), "Could not find domain");
        for broken in [absent, answer(Some(1), "other"), answer(None, "")] {
            assert!(read(confined, broken).is_err());
        }
        for errno in [libc::ENOENT, libc::EACCES] {
            assert!(read(confined, unstarted(errno)).is_err());
        }
    }
}
