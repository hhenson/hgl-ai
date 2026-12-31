//! A move to the pair and back, cut off after each thing that it does (hgl-ai#4069). It is
//! asked each time: what runs now, what does a boot start, and who can end the move.
use super::*;
use crate::{
    managed::{CUT, cut},
    weight::tests::WEIGHT,
};
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
};

const OLD: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";
const NEW: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b.20261219-161000-2b3c4d";

/// The lock in the agent's settings. A service takes few characters in its path, and the
/// directory of a test can have others, so the note beside it is played: [`Played::note`].
const LOCK: &str = "/played/agent.lock";

/// A hub's host with one unit staged and its protected directory. Its systemd and its helper
/// do what they are told until the run is cut off.
struct Played {
    dir: OwnedDir,
    name: &'static str,
    apps: Vec<&'static str>,
    simulation: Simulation,
}

#[derive(Clone)]
struct Simulation {
    state: RefCell<BTreeMap<String, &'static str>>,
    /// They do not get ready, and systemd starts them again and again.
    bad: RefCell<BTreeSet<String>>,
    /// They get ready and end.
    ends: RefCell<BTreeSet<String>>,
    /// They got ready at their last start, so they can have work.
    ready: RefCell<BTreeSet<String>>,
    /// They do not end when they are asked to stop.
    hangs: RefCell<BTreeSet<String>>,
    killed: Cell<u32>,
    /// This word fails for this service, or for the helper.
    refused: RefCell<Option<(&'static str, String)>>,
    /// What the helper's `status` begins with.
    journal: RefCell<String>,
    /// Since when the agent runs.
    since: Cell<&'static str>,
    /// The services that systemd has read.
    known: RefCell<BTreeSet<String>>,
    /// A drop-in of a service in another place than beside it.
    elsewhere: RefCell<BTreeMap<String, &'static str>>,
}

impl Io for Played {
    fn control(&self, args: &[&str], limit: Option<Duration>) -> Result<String> {
        cut()?;
        let words: Vec<_> = args.iter().filter(|a| !a.starts_with("--")).collect();
        let service = args.last().unwrap().to_string();
        self.refuse(words[0], &service)?;
        if matches!(*words[0], "enable" | "disable" | "start" | "stop") {
            for service in &words[1..] {
                ensure!(self.units().join(service).exists(), "{service} not loaded");
            }
        }
        match *words[0] {
            "show" if args.contains(&"ExecMainStartTimestamp") => {
                return Ok(self.simulation.since.get().into());
            }
            "show" if args.contains(&"ActiveEnterTimestampMonotonic") => {
                let ready = if self.simulation.ready.borrow().contains(&service) {
                    7
                } else {
                    3
                };
                return Ok(format!(
                    "ActiveEnterTimestampMonotonic={ready}\nInactiveExitTimestampMonotonic=5"
                ));
            }
            "show" if args.contains(&"DropInPaths") => return Ok(self.drop_ins(&service)),
            "show" => return Ok(self.is(&service).into()),
            "enable" => {
                if !enabled(&self.home(), &service) {
                    symlink(self.units().join(&service), self.wants().join(&service))?;
                }
                if args.contains(&"--now") {
                    self.start(&service)?;
                }
            }
            "disable" => {
                if enabled(&self.home(), &service) {
                    fs::remove_file(self.wants().join(&service))?;
                }
                if args.contains(&"--now") {
                    self.simulation.state.borrow_mut().remove(&service);
                }
            }
            // systemd has them all, and goes on by itself.
            "start" if args.contains(&"--no-block") => {
                for service in &words[1..] {
                    let _ = self.start(service);
                }
            }
            "start" => self.start(&service)?,
            "stop" if self.simulation.hangs.borrow().contains(&service) => {
                if !args.contains(&"--no-block") {
                    let limit = limit.expect("a wait for a program that hangs");
                    return Err(Expired(format!("{} s are over", limit.as_secs())).into());
                }
            }
            "stop" => drop(self.simulation.state.borrow_mut().remove(&service)),
            "kill" => {
                let hung = self.simulation.hangs.borrow_mut().remove(&service);
                assert!(hung, "{service} is killed with its work");
                self.simulation.state.borrow_mut().remove(&service);
                self.simulation.killed.set(self.simulation.killed.get() + 1);
            }
            "daemon-reload" => {
                let files = fs::read_dir(self.units())?;
                let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
                *self.simulation.known.borrow_mut() = names.collect();
            }
            "reset-failed" => (),
            _ => panic!("{args:?}"),
        }
        Ok(String::new())
    }

    fn helper(&self, unit: &Unit, verb: &str) -> Result<String> {
        cut()?;
        self.refuse(verb, "")?;
        let journal = self.simulation.journal.borrow().clone();
        let stage = |name| fs::read(unit.dir.join("stage").join(name)).unwrap();
        let slots = self.apps.iter().flat_map(|app| SLOTS.map(|s| slot(app, s)));
        Ok(match verb {
            "status" => {
                let whole = !journal.starts_with("installed") || unit.program.exists();
                ensure!(whole, "digest mismatch");
                format!("{journal}\nprevious none\n")
            }
            "selection" => "a\n".into(),
            "verify" => {
                ensure!(journal.starts_with("installed"), "incomplete");
                "ready to roll\n".into()
            }
            "check" => {
                let commit = String::from_utf8(stage("commit")).unwrap();
                let now = journal.strip_prefix("installed ").context("incomplete")?;
                let sum = digest(&stage("program"));
                format!("{sum}\nchecked {} over {now}\n", commit.trim())
            }
            // As hgl-ai#4267 has it: for a moment there is no program.
            "install" | "install-idle" => {
                for service in slots.filter(|_| verb == "install-idle") {
                    let used = enabled(&self.home(), &service) || self.is(&service) != "inactive";
                    ensure!(!used, "{service} is in use");
                }
                *self.simulation.journal.borrow_mut() = format!("install {NEW} over {OLD}");
                cut()?;
                if verb == "install-idle" {
                    fs::remove_file(&unit.program)?;
                    cut()?;
                }
                put(unit.program.clone(), &String::from_utf8(stage("program"))?);
                cut()?;
                *self.simulation.journal.borrow_mut() = format!("installed {NEW}");
                String::new()
            }
            // At `installed` it would take a good version away, and a slot that runs would go
            // on with another one.
            "rollback" => {
                assert!(journal.starts_with("install "), "{journal}");
                for service in slots {
                    assert_eq!(self.is(&service), "inactive", "{service}");
                }
                put(unit.program.clone(), "one");
                cut()?;
                *self.simulation.journal.borrow_mut() = format!("installed {OLD}");
                String::new()
            }
            _ => panic!("{verb}"),
        })
    }

    fn health(&self, _: &Host, _: &Path) -> Result<Output> {
        panic!("a service answers over the hub")
    }

    fn confined(&self, _: &Host, _: &Path) -> Result<bool> {
        panic!("no turn starts a service")
    }

    fn noted(&self, path: &Path) -> bool {
        assert_eq!(path, Path::new(&format!("{LOCK}.rolling")));
        there(self.note())
    }
}

#[derive(PartialEq)]
enum Entry {
    Directory(u32),
    File(u32, Vec<u8>),
    Link(PathBuf),
}

fn tree(dir: &Path, found: &mut BTreeMap<PathBuf, Entry>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let metadata = path.symlink_metadata().unwrap();
        let mode = metadata.permissions().mode();
        let entry = if metadata.is_dir() {
            tree(&path, found);
            Entry::Directory(mode)
        } else if metadata.is_symlink() {
            Entry::Link(fs::read_link(&path).unwrap())
        } else {
            assert!(metadata.is_file(), "unexpected fixture entry {path:?}");
            Entry::File(mode, fs::read(&path).unwrap())
        };
        found.insert(path, entry);
    }
}

/// A checkpoint restored in the same temporary root so absolute links and
/// paths embedded in settings and profiles keep referring to this fixture.
struct Checkpoint {
    entries: BTreeMap<PathBuf, Entry>,
    simulation: Simulation,
}

impl Checkpoint {
    fn capture(host: &Played) -> Self {
        let mut entries = BTreeMap::new();
        tree(&host.top(), &mut entries);
        Self {
            entries,
            simulation: host.simulation.clone(),
        }
    }

    fn restore(&self, host: &mut Played) {
        let mut current = BTreeMap::new();
        tree(&host.top(), &mut current);
        // Remove children before their parents. Keep directories whose mode
        // changed so their unchanged children can stay in place.
        for (path, entry) in current.iter().rev() {
            match (entry, self.entries.get(path)) {
                (Entry::Directory(_), Some(Entry::Directory(_))) => (),
                (entry, Some(saved)) if entry == saved => (),
                (Entry::Directory(_), _) => fs::remove_dir(path).unwrap(),
                _ => fs::remove_file(path).unwrap(),
            }
        }
        // Parents sort before their children.
        for (path, entry) in &self.entries {
            if current.get(path) == Some(entry) {
                continue;
            }
            match entry {
                Entry::Directory(mode) => {
                    if !matches!(current.get(path), Some(Entry::Directory(_))) {
                        fs::create_dir(path).unwrap();
                    }
                    fs::set_permissions(path, fs::Permissions::from_mode(*mode)).unwrap();
                }
                Entry::File(mode, bytes) => {
                    fs::write(path, bytes).unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(*mode)).unwrap();
                }
                Entry::Link(target) => symlink(target, path).unwrap(),
            }
        }
        host.simulation = self.simulation.clone();
    }
}

fn put(path: PathBuf, text: &str) {
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

impl Played {
    /// The single service runs the program that root installed.
    fn new(name: &'static str) -> Self {
        let new = Self {
            // As in a task's directory (hgl-ai#6570).
            dir: OwnedDir::new("repo#1-move").unwrap(),
            name,
            apps: match name {
                ALONE => vec![ALONE, AGENT],
                _ => vec![name],
            },
            simulation: Simulation {
                state: Default::default(),
                bad: Default::default(),
                ends: Default::default(),
                ready: Default::default(),
                hangs: Default::default(),
                killed: Default::default(),
                refused: Default::default(),
                journal: RefCell::new(format!("installed {OLD}")),
                since: Cell::new("Fri 2100-01-01 00:00:00.000000 UTC"),
                known: Default::default(),
                elsewhere: Default::default(),
            },
        };
        let (base, dir) = (new.base(), new.root().join(name));
        for dir in [
            new.wants(),
            base.join("bin"),
            base.join("logins"),
            base.join("bridge"),
            base.join("nats"),
            base.join("services"),
            dir.join("bin"),
            dir.join("stage"),
        ] {
            let mut make = fs::DirBuilder::new();
            make.recursive(true).mode(0o700).create(dir).unwrap();
        }
        let conf = "server_name: hgl-v3-1\nhttp: \"127.0.0.1:8323\"\n";
        put(base.join("nats/nats.conf"), conf);
        new.agent("");
        put(new.protected(), "one");
        let user = crate::client::identity("id", "-un").unwrap();
        let profile = format!(
            "deploy_user {user}\nbinary {}\nstage {}\n",
            new.protected().display(),
            dir.join("stage").display()
        );
        put(dir.join("profile"), &profile);

        let mut settings = crate::client::Settings::bootstrap("one", &user, "nats://x:1");
        for app in &new.apps {
            put(
                new.units().join(single(app)),
                &crate::plan::application(app),
            );
            settings.program.insert(app.to_string(), String::new());
        }
        new.open().save(&settings).unwrap();
        new.stage("one");
        for app in &new.apps {
            new.control(&["enable", "--now", &single(app)], None)
                .unwrap();
        }
        new
    }
    fn refuse(&self, word: &str, service: &str) -> Result<()> {
        let refused = self.simulation.refused.borrow();
        let this = refused
            .as_ref()
            .is_some_and(|(w, s)| *w == word && s == service);
        ensure!(!this, "{word} {service} is refused");
        Ok(())
    }
    /// Of a service that systemd has not read it says none.
    fn drop_ins(&self, service: &str) -> String {
        if !self.simulation.known.borrow().contains(service) {
            return String::new();
        }
        let own = self.units().join(service).with_extension("service.d");
        let own = fs::read_dir(own).into_iter().flatten();
        let mut paths: Vec<_> = own
            .map(|f| f.unwrap().path().into_os_string().into_string().unwrap())
            .collect();
        let elsewhere = self.simulation.elsewhere.borrow();
        paths.extend(elsewhere.get(service).map(|p| p.to_string()));
        paths.join(" ")
    }
    /// The agent's settings.
    fn agent(&self, more: &str) {
        let text = format!("[deploy.agent]\nlock={LOCK:?}\n{more}");
        put(self.base().join(format!("services/{AGENT}.toml")), &text);
    }
    fn stage(&self, program: &str) {
        let path = self.dir.path().join("staged");
        put(path.clone(), program);
        let sha = digest(program.as_bytes());
        let dir = self.base().join("services/bin");
        let places: Vec<_> = self.apps.iter().map(|app| dir.join(app)).collect();
        self.open().adopt_program(&places, &path, &sha).unwrap();
    }
    fn top(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }
    /// Where the agent's note of an order is here.
    fn note(&self) -> PathBuf {
        self.top().join("agent.lock.rolling")
    }
    fn home(&self) -> PathBuf {
        self.top().join("svc")
    }
    fn base(&self) -> PathBuf {
        self.home().join(".local/share/hgl-v3")
    }
    fn root(&self) -> PathBuf {
        self.top().join("units")
    }
    fn protected(&self) -> PathBuf {
        self.root().join(self.name).join("bin").join(self.name)
    }
    fn units(&self) -> PathBuf {
        unit_dir(&self.home())
    }
    fn wants(&self) -> PathBuf {
        self.units().join("default.target.wants")
    }
    fn open(&self) -> Host {
        Host::open_at(self.home(), false).unwrap()
    }
    fn is(&self, service: &str) -> &'static str {
        self.simulation
            .state
            .borrow()
            .get(service)
            .unwrap_or(&"inactive")
    }
    fn side(&self, app: &str, side: Side) -> String {
        match side {
            Side::Single => single(app),
            Side::Slot => slot(app, "a"),
        }
    }
    fn start(&self, service: &str) -> Result<()> {
        if self.is(service) == "active" {
            return Ok(());
        }
        // The two sides are in `Conflicts=`.
        for app in &self.apps {
            for (this, other) in [(Side::Single, Side::Slot), (Side::Slot, Side::Single)] {
                if self.side(app, this) == service {
                    self.simulation
                        .state
                        .borrow_mut()
                        .remove(&self.side(app, other));
                }
            }
        }
        let bad = self.simulation.bad.borrow().contains(service);
        if bad {
            self.simulation.ready.borrow_mut().remove(service);
        } else {
            self.simulation.ready.borrow_mut().insert(service.into());
        }
        if !self.simulation.ends.borrow().contains(service) {
            let state = if bad { "activating" } else { "active" };
            self.simulation
                .state
                .borrow_mut()
                .insert(service.into(), state);
        }
        ensure!(!bad, "failed");
        Ok(())
    }
    /// Of two enabled sides systemd starts the one that names the other in `Conflicts=`.
    fn boot(&self) {
        self.simulation.state.borrow_mut().clear();
        for app in &self.apps {
            for side in [Side::Single, Side::Slot] {
                let service = self.side(app, side);
                if enabled(&self.home(), &service) {
                    let _ = self.start(&service);
                }
            }
        }
    }
    fn go(&self, to: Side, release: Option<&str>) -> Result<()> {
        match to {
            Side::Slot => switch(&self.root(), &mut self.open(), self.name, release, self),
            Side::Single => crate::pair::back(&self.root(), &mut self.open(), self.name, self),
        }
    }
    /// The side of each app that runs. A boot starts that one too.
    fn runs(&self) -> Vec<Side> {
        let side = |app: &&str| {
            let is = |side: &Side| self.is(&self.side(app, *side)) == "active";
            let on = |side: &Side| enabled(&self.home(), &self.side(app, *side));
            let run: Vec<_> = Side::BOTH.into_iter().filter(is).collect();
            assert_eq!(
                run,
                Vec::from_iter(Side::BOTH.into_iter().find(on)),
                "{app}"
            );
            run[0]
        };
        self.apps.iter().map(side).collect()
    }
    /// The move is over: every app is on this side, and the other one is not even enabled.
    fn all(&self, side: Side) -> bool {
        let left = |app: &&str| enabled(&self.home(), &self.side(app, side.other()));
        self.runs().iter().all(|s| *s == side) && !self.apps.iter().any(left)
    }
    /// The program of what runs.
    fn program(&self) -> Vec<String> {
        let path = |(app, side): (&&str, Side)| match side {
            Side::Single => self.base().join("services/bin").join(app),
            Side::Slot => self.protected(),
        };
        let paths = self.apps.iter().zip(self.runs()).map(path);
        paths.map(|p| fs::read_to_string(p).unwrap()).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    Slot,
    Single,
}
impl Side {
    /// As a boot prefers them.
    const BOTH: [Side; 2] = [Side::Slot, Side::Single];
    fn other(self) -> Side {
        match self {
            Side::Slot => Side::Single,
            Side::Single => Side::Slot,
        }
    }
}

/// Whether the side to which the move goes gets ready.
#[derive(Clone, Copy, Debug, PartialEq)]
enum New {
    Works,
    /// Until the run is cut off.
    Fails,
    Never,
}

/// Each write, removal and call is once the last one of the run.
fn cut_off(name: &'static str, to: Side, newer: bool) {
    let from = to.other();
    let release = newer.then_some(NEW).filter(|_| to == Side::Slot);
    let mut host = Played::new(name);
    if to == Side::Single {
        host.go(Side::Slot, None).unwrap();
        if newer {
            put(host.protected(), "two");
            *host.simulation.journal.borrow_mut() = format!("installed {NEW}");
        }
    } else if newer {
        host.stage("two");
    }
    let baseline = Checkpoint::capture(&host);
    let program = if newer { "two" } else { "one" };
    let new: BTreeSet<_> = host.apps.iter().map(|app| host.side(app, to)).collect();
    let suffixes = [(false, to), (true, to), (false, from), (true, from)];
    for ready in [New::Works, New::Fails, New::Never] {
        let mut cuts = 0;
        let mut recoveries = 0;
        loop {
            baseline.restore(&mut host);
            if ready == New::Never {
                *host.simulation.bad.borrow_mut() = new.clone();
            }
            CUT.set(Some(cuts));
            let end = host.go(to, release).map_err(|e| format!("{e:#}"));
            CUT.set(None);
            if !end.as_ref().is_err_and(|e| e.contains("cut off")) {
                let at = format!("{name} to {to:?}, newer {newer}, {ready:?}, {cuts} steps");
                assert_eq!(end.is_ok(), ready != New::Never, "{at}: {end:?}");
                assert!(host.all(if end.is_ok() { to } else { from }), "{at}");
                assert_eq!(host.program(), vec![program; host.apps.len()], "{at}");
                break;
            }

            let interrupted = Checkpoint::capture(&host);
            for (index, (boots, then)) in suffixes.into_iter().enumerate() {
                let at = format!(
                    "{name} to {to:?}, newer {newer}, {ready:?}, {cuts} steps, boot {boots}, then {then:?}"
                );
                if index != 0 {
                    interrupted.restore(&mut host);
                }
                if boots {
                    host.boot();
                }
                for app in &host.apps {
                    let on = |side: &Side| enabled(&host.home(), &host.side(app, *side));
                    let runs = |side: &Side| host.is(&host.side(app, *side)) == "active";
                    assert!(Side::BOTH.iter().any(on), "{at}: a boot starts no {app}");
                    // The one gap: the new side does not get ready, and nobody is left to see it.
                    // The next boot has the old one.
                    let gap = ready == New::Never && !boots && on(&from);
                    assert!(gap || Side::BOTH.iter().any(runs), "{at}: no {app} runs");
                }

                if ready == New::Fails {
                    *host.simulation.bad.borrow_mut() = new.clone();
                }
                let release = release.filter(|_| then == to);
                match host.go(then, release).map_err(|e| format!("{e:#}")) {
                    Ok(()) => assert!(host.all(then), "{at}"),
                    // Nothing was written yet, or only the last file was left.
                    Err(e) if e.contains("is no pair here") => {
                        assert!(then == Side::Single && host.all(then), "{at}");
                    }
                    Err(e) => {
                        assert!(then == to && ready != New::Works, "{at}: {e}");
                        assert!(host.runs().contains(&from), "{at}: {e}");
                    }
                }
                assert_eq!(host.program(), vec![program; host.apps.len()], "{at}");
                if then == Side::Single && host.all(then) {
                    let record = fs::read_to_string(host.base().join("bridge/host.toml"));
                    assert!(!record.unwrap().contains("next = "), "{at}");
                }
                recoveries += 1;
            }
            cuts += 1;
        }
        assert!(cuts > 10, "{name} to {to:?}: {cuts}");
        assert_eq!(recoveries, cuts * suffixes.len());
        eprintln!(
            "{name} to {to:?}, newer {newer}, {ready:?}: {cuts} cuts, {recoveries} recoveries"
        );
    }
}

#[test]
fn a_service_goes_to_its_pair_through_any_stop() {
    cut_off("lander", Side::Slot, false);
}
#[test]
fn a_service_goes_to_its_pair_with_a_newer_program_through_any_stop() {
    cut_off("lander", Side::Slot, true);
}
#[test]
fn a_pair_goes_back_with_its_program_through_any_stop() {
    cut_off("lander", Side::Single, true);
}
#[test]
fn deploy_goes_to_its_protected_program_through_any_stop() {
    cut_off(ALONE, Side::Slot, false);
}
#[test]
fn deploy_goes_to_a_newer_protected_program_through_any_stop() {
    cut_off(ALONE, Side::Slot, true);
}
#[test]
fn deploy_goes_back_with_its_program_through_any_stop() {
    cut_off(ALONE, Side::Single, true);
}

#[test]
fn a_slot_that_gets_ready_and_ends_gives_way_to_the_single_service() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        host.simulation.ends.borrow_mut().insert(slot(name, "a"));
        let why = format!("{:#}", host.go(Side::Slot, None).unwrap_err());
        assert!(why.starts_with("the single service runs again"), "{why}");
        assert!(why.contains("does not run any more"), "{why}");
        assert!(host.all(Side::Single));
        host.simulation.ends.borrow_mut().clear();
        host.go(Side::Slot, None).unwrap();
        assert!(host.all(Side::Slot));
    }
}

/// It can have taken work before the last checks of the move.
#[test]
fn a_slot_that_got_ready_ends_its_work_before_the_single_service_runs_again() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        let last = slot(host.apps.last().unwrap(), "a");
        for fault in [("verify", String::new()), ("enable", last.clone())] {
            *host.simulation.refused.borrow_mut() = Some(fault);
            let why = format!("{:#}", host.go(Side::Slot, None).unwrap_err());
            assert!(why.starts_with("the single service runs again"), "{why}");
            assert!(why.contains("is refused"), "{why}");
            assert!(host.all(Side::Single));
            assert_eq!(host.simulation.killed.get(), 0);
        }
    }
}

/// It takes requests while a check of its health fails (hgl-ai#4304).
#[test]
fn a_slot_that_never_got_ready_is_killed_only_if_it_does_not_end() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        let last = slot(host.apps.last().unwrap(), "a");
        host.simulation.bad.borrow_mut().insert(last.clone());
        for (hangs, killed) in [(false, 0), (true, 1)] {
            if hangs {
                host.simulation.hangs.borrow_mut().insert(last.clone());
            }
            let why = format!("{:#}", host.go(Side::Slot, None).unwrap_err());
            assert!(why.starts_with("the single service runs again"), "{why}");
            assert!(host.all(Side::Single));
            assert_eq!(host.simulation.killed.get(), killed);
        }
        // Another failure of the stop is no reason to end the work.
        *host.simulation.refused.borrow_mut() = Some(("stop", last));
        let why = format!("{:#}", host.go(Side::Slot, None).unwrap_err());
        assert!(why.starts_with("GOING BACK FAILED TOO"), "{why}");
        assert_eq!(host.simulation.killed.get(), 1);
    }
}

/// Only the same release ends a move that was cut off, and only then.
#[test]
fn a_release_is_repeated_only_to_end_its_own_move() {
    let host = Played::new("lander");
    host.stage("two");
    host.go(Side::Slot, Some(NEW)).unwrap();
    let again = |release| host.go(Side::Slot, Some(release)).unwrap_err().to_string();
    assert!(again(NEW).contains("runs as a pair already"));
    host.control(&["enable", &single("lander")], None).unwrap();
    let why = again(OLD);
    let ends = format!("is not over, and it has {NEW}, not {OLD}");
    assert!(why.contains(&ends), "{why}");
    let ends = format!("install pair lander --release {NEW}");
    assert!(why.ends_with(&ends), "{why}");
    assert!(enabled(&host.home(), &single("lander")));
    host.go(Side::Slot, Some(NEW)).unwrap();
    assert!(host.all(Side::Slot));
    assert_eq!(host.program(), ["two"]);
}

/// Deploy has two services, and one can have moved alone (hgl-ai#4304).
#[test]
fn a_move_that_is_half_done_ends_only_with_the_release_that_it_has() {
    let host = Played::new(ALONE);
    host.go(Side::Slot, None).unwrap();
    host.control(&["disable", &slot(AGENT, "a")], None).unwrap();
    host.control(&["enable", "--now", &single(AGENT)], None)
        .unwrap();
    host.control(&["stop", &slot(AGENT, "a")], None).unwrap();
    let why = host.go(Side::Slot, Some(NEW)).unwrap_err().to_string();
    assert!(why.contains("is not over"), "{why}");
    assert_eq!(host.runs(), [Side::Slot, Side::Single]);
    host.go(Side::Slot, Some(OLD)).unwrap();
    assert!(host.all(Side::Slot));
}

#[test]
fn a_single_service_that_does_not_run_gives_way_to_the_pair() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        host.go(Side::Slot, None).unwrap();
        let last = single(host.apps.last().unwrap());
        for fault in [&host.simulation.bad, &host.simulation.ends] {
            fault.borrow_mut().insert(last.clone());
            let why = format!("{:#}", host.go(Side::Single, None).unwrap_err());
            assert!(why.starts_with("the pair runs again"), "{why}");
            assert!(host.all(Side::Slot));
            fault.borrow_mut().clear();
        }
        host.simulation
            .bad
            .borrow_mut()
            .extend([last, slot(name, "a")]);
        let why = format!("{:#}", host.go(Side::Single, None).unwrap_err());
        assert!(why.starts_with("GOING BACK FAILED TOO"), "{why}");
        host.simulation.bad.borrow_mut().clear();
        host.boot();
        assert!(host.all(Side::Slot));
    }
}

/// Deploy can have rolled it since, so the staged program is an older one.
#[test]
fn a_pair_that_was_stopped_starts_with_the_version_that_it_has() {
    let host = Played::new("lander");
    host.go(Side::Slot, None).unwrap();
    put(host.protected(), "two");
    *host.simulation.journal.borrow_mut() = format!("installed {NEW}");
    host.control(&["stop", &slot("lander", "a")], None).unwrap();
    let why = host.go(Side::Slot, Some(OLD)).unwrap_err().to_string();
    assert!(why.contains("is a pair already"), "{why}");
    host.go(Side::Slot, None).unwrap();
    assert!(host.all(Side::Slot));
    assert_eq!(host.program(), ["two"]);
}

/// The agent can still write it, or has to end it, whatever its settings say.
#[test]
fn deploy_does_not_move_while_its_agent_has_an_order_for_it() {
    for to in [Side::Slot, Side::Single] {
        let host = Played::new(ALONE);
        if to == Side::Single {
            host.go(Side::Slot, None).unwrap();
        }
        let note = host.note();
        put(note.clone(), NEW);
        for units in ["", "[deploy.agent.units.deploy]\n"] {
            host.agent(units);
            let why = host.go(to, None).unwrap_err().to_string();
            assert!(
                why.contains("Leave deploy in the agent's settings"),
                "{why}"
            );
            assert!(host.all(to.other()));
        }
        fs::remove_file(note).unwrap();
        let why = host.go(to, None).unwrap_err().to_string();
        assert!(why.contains("Take deploy out of its settings"), "{why}");
        host.agent("");

        // One that has not read them.
        host.simulation
            .since
            .set("Fri 2026-12-18 06:58:31.036331 UTC");
        let why = host.go(to, None).unwrap_err().to_string();
        assert!(why.contains("since before its settings changed"), "{why}");
        host.simulation.since.set("n/a");
        assert!(host.go(to, None).is_err());
        assert!(host.all(to.other()));
        host.simulation
            .since
            .set("Fri 2100-01-01 00:00:00.000000 UTC");
        host.go(to, None).unwrap();
        assert!(host.all(to));
    }
    // The order is deploy's alone, and an agent that is down reads them at its start.
    let host = Played::new("lander");
    put(host.note(), NEW);
    host.simulation.since.set("");
    host.go(Side::Slot, None).unwrap();
    assert!(host.all(Side::Slot));
}

/// Give `service` the drop-in `weight.conf` with `text`.
fn weigh(host: &Played, service: &str, text: &str) -> PathBuf {
    let own = host.units().join(service).with_extension("service.d");
    let mut make = fs::DirBuilder::new();
    make.recursive(true).mode(0o700).create(&own).unwrap();
    let file = own.join("weight.conf");
    put(file.clone(), text);
    file
}

/// hgl-ai#7286
#[test]
fn the_cpu_weight_of_a_pair_outlasts_a_roll_and_the_way_back() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        let services = host.apps.iter();
        let services = services.flat_map(|app| slots(name).iter().map(|s| slot(app, s)));
        let files: Vec<_> = services.map(|s| weigh(&host, &s, WEIGHT)).collect();
        let kept = || {
            let is = |f: &PathBuf| fs::read_to_string(f).is_ok_and(|text| text == WEIGHT);
            assert!(files.iter().all(is), "{name}");
        };
        host.go(Side::Slot, None).unwrap();
        assert!(host.all(Side::Slot));
        kept();
        // Deploy has rolled it since, and the pair is brought up to date.
        put(host.protected(), "two");
        *host.simulation.journal.borrow_mut() = format!("installed {NEW}");
        host.go(Side::Slot, None).unwrap();
        kept();
        host.go(Side::Single, None).unwrap();
        assert!(host.all(Side::Single));
        kept();
        host.go(Side::Slot, None).unwrap();
        assert!(host.all(Side::Slot));
        kept();
    }
}

/// hgl-ai#7286
#[test]
fn a_pair_takes_only_a_cpu_weight_that_both_slots_have() {
    let host = Played::new("lander");
    let [a, b] = SLOTS.map(|s| slot("lander", s));
    let files = || {
        let mut found = BTreeMap::new();
        tree(&host.top(), &mut found);
        found
    };
    let refused = |word: &str| {
        let before = files();
        let why = format!("{:#}", host.go(Side::Slot, None).unwrap_err());
        assert!(why.contains(word), "{why}");
        assert!(before == files(), "{word}: a refusal changed a file");
        assert!(host.all(Side::Single));
    };
    weigh(&host, &a, WEIGHT);
    refused("differ");
    let file = weigh(&host, &b, "[Service]\nCPUWeight=300\n");
    refused("differ");
    // The same in both, and more than a weight.
    for service in [&a, &b] {
        weigh(&host, service, "[Service]\nCPUWeight=200\nNice=5\n");
    }
    refused("nothing else");
    for service in [&a, &b] {
        weigh(&host, service, WEIGHT);
    }
    // The name decides which of two files counts.
    let other = file.with_file_name("other.conf");
    fs::rename(&file, &other).unwrap();
    refused("differ");
    fs::rename(&other, &file).unwrap();
    host.go(Side::Slot, None).unwrap();
    assert!(host.all(Side::Slot));
}

/// Such as one of `systemctl --user --runtime set-property`. It outranks the files beside the
/// slot, and a first move knows of it only once the slot is written (hgl-ai#7286).
#[test]
fn an_override_in_another_place_is_refused_before_a_service_changes() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        let app = host.apps.last().unwrap();
        for s in slots(name) {
            weigh(&host, &slot(app, s), WEIGHT);
        }
        let last = slot(app, slots(name).last().unwrap());
        let refused = |side: Side| {
            for path in [
                "/run/user/7/systemd/user.control/x.service.d/50-CPUWeight.conf",
                "/etc/systemd/user/service.d/weight.conf",
            ] {
                let mut elsewhere = host.simulation.elsewhere.borrow_mut();
                elsewhere.insert(last.clone(), path);
                drop(elsewhere);
                let state = host.simulation.state.borrow().clone();
                let ready = host.simulation.ready.borrow().clone();
                let why = host.go(Side::Slot, None).unwrap_err().to_string();
                assert!(why.contains(&last) && why.ends_with(path), "{why}");
                assert!(host.all(side));
                assert_eq!(*host.simulation.state.borrow(), state);
                assert_eq!(*host.simulation.ready.borrow(), ready);
            }
            host.simulation.elsewhere.borrow_mut().clear();
        };
        refused(Side::Single);
        host.go(Side::Slot, None).unwrap();
        assert!(host.all(Side::Slot));
        refused(Side::Slot);
        host.go(Side::Slot, None).unwrap();
    }
}
