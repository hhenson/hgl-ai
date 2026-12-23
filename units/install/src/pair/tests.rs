use super::*;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
};

fn unit(name: &str, apps: &[&'static str], hands_over: bool) -> Unit {
    let dir = Path::new(ROOT).join(name);
    Unit {
        name: name.into(),
        program: dir.join("bin").join(name),
        dir,
        apps: apps.to_vec(),
        hands_over,
        home: "/home/svc".into(),
    }
}

#[test]
fn a_service_of_a_pair_starts_the_protected_program_as_its_launcher_did() {
    let has = |text: &str, line: &str| text.lines().any(|l| l == line);
    let limits = Limits::DEFAULT;
    let lander = unit("lander", &["lander"], false).service("lander", "b", &limits, None);
    for line in [
        "Description=HGL v3 lander, slot b of its pair",
        "Conflicts=hgl-v3-lander.service",
        "Type=notify",
        "Environment=HGL_AI_HOST_FILE=/home/svc/.local/share/hgl-v3/services/lander.toml",
        "ExecStart=/opt/hgl-v3/units/lander/bin/lander",
        // The helper's own limit, manager_seconds, is the one that counts.
        "TimeoutStartSec=infinity",
    ] {
        assert!(has(&lander, line), "{line} in {lander}");
    }
    // Nobody waits for its work, so systemd's own limit for a stop stays.
    assert!(!lander.contains("KillMode") && !lander.contains("TimeoutStopSec"));

    let limits = Limits {
        start_seconds: 60,
        stop_seconds: 7200,
        agent_start_seconds: 30,
        agent_back_seconds: 40,
        ..limits
    };
    let builder = unit("builder", &["builder"], true).service("builder", "a", &limits, None);
    for line in [
        "Environment=HGL_AI_CAP=/home/svc/.local/bin/v3/bin/cap",
        "ExecStart=/opt/hgl-v3/units/builder/bin/builder builder serve",
        "KillMode=mixed",
        "TimeoutStopSec=7200",
        "TimeoutStartSec=60",
    ] {
        assert!(has(&builder, line), "{line} in {builder}");
    }
    let bridge = unit("bridge", &["bridge"], true).service("bridge", "a", &limits, None);
    let file = "Environment=HGL_AI_HOST_FILE=/home/svc/.local/share/hgl-v3/bridge/host.toml";
    assert!(has(&bridge, file), "{bridge}");

    // Deploy's two services end by themselves for a new program. Only the agent is put
    // back, for `serve` rolls nothing.
    let deploy = unit("deploy", &["deploy", "deploy-agent"], false);
    for (app, words, lock) in [
        ("deploy", "serve", None),
        ("deploy-agent", "agent", Some("/x/agent.lock")),
    ] {
        let text = deploy.service(app, "a", &limits, lock);
        for line in [
            format!("ExecStart=/opt/hgl-v3/units/deploy/bin/deploy {words}").as_str(),
            "TimeoutStartSec=30",
            "SuccessExitStatus=75",
            "RestartForceExitStatus=75",
        ] {
            assert!(has(&text, line), "{line} in {text}");
        }
        // systemd runs it between the end of the agent and its next start, and nothing here
        // stops the agent, which would end that start (hgl-ai#4069).
        let back = " back /x/agent.lock.rolling /opt/hgl-v3/units/deploy/hgl-ai-deploy";
        let by = |l: &str| l.starts_with("ExecStopPost=/bin/sh -uc '") && l.ends_with(back);
        assert_eq!(text.lines().any(by), lock.is_some());
        assert_eq!(has(&text, "TimeoutStopSec=40"), lock.is_some());
        assert!(!text.contains("systemctl") && !text.contains("OnFailure"));
    }
}

#[test]
fn a_service_is_known_by_the_slot_that_is_enabled() {
    let dir = OwnedDir::new("pair").unwrap();
    let home = dir.path();
    let units = unit_dir(home);
    let wants = units.join("default.target.wants");
    fs::create_dir_all(&wants).unwrap();
    let on = |service: &str| symlink("x", wants.join(service)).unwrap();
    let off = |service: &str| fs::remove_file(wants.join(service)).unwrap();
    let state = |state: &'static str| move |_: &[&str]| Ok(state.to_owned());
    let (single, a, b) = (single("state"), slot("state", "a"), slot("state", "b"));

    // Never staged, and then the single service, on or off.
    assert_eq!(label(home, "state"), single);
    on(&single);
    for file in [&single, &a, &b] {
        fs::write(units.join(file), "").unwrap();
    }
    assert_eq!(label(home, "state"), single);
    assert!(!in_use(home, "state"));
    assert!(!busy(home, "state", state("inactive")).unwrap());
    // A move that was cut off left a slot that runs and is not enabled.
    let runs = |which: String| {
        move |args: &[&str]| -> Result<String> {
            let is = args.last().unwrap() == &which;
            Ok(if is { "active" } else { "inactive" }.into())
        }
    };
    assert!(busy(home, "state", runs(b.clone())).unwrap());
    assert_eq!(to_stop(home, "state", runs(b.clone())).unwrap(), b);
    assert_eq!(
        to_stop(home, "state", runs(single.clone())).unwrap(),
        single
    );
    assert_eq!(to_stop(home, "state", state("inactive")).unwrap(), single);

    // In the middle of a move both are enabled. The pair is what a start would take.
    on(&b);
    assert_eq!(label(home, "state"), b);
    off(&single);
    assert_eq!(to_start(home, "state").unwrap(), b);
    assert!(busy(home, "state", state("inactive")).unwrap());
    // A way back that was cut off left the single service, not enabled yet.
    assert_eq!(
        to_stop(home, "state", runs(single.clone())).unwrap(),
        single
    );

    // Down. Which slot is next only the helper knows.
    off(&b);
    assert!(in_use(home, "state"));
    assert!(!busy(home, "state", state("inactive")).unwrap());
    assert!(busy(home, "state", state("deactivating")).unwrap());
    let why = to_start(home, "state").unwrap_err().to_string();
    assert!(why.ends_with("install pair state"), "{why}");
    assert_eq!(shown(&b, "state").unwrap(), "slot b of its pair");
    assert_eq!(shown(&single, "state"), None);
}

#[test]
fn only_a_unit_of_the_hubs_login_can_have_a_directory() {
    for unit in ["bridge", "lander", "deploy"] {
        known(unit).unwrap();
    }
    // The agent is the other half of deploy's unit.
    for unit in ["console", "deploy-agent", "nats", "tree", "../x", ""] {
        assert!(known(unit).is_err(), "{unit}");
    }
    let commit = "0a".repeat(20);
    assert!(is_release(&format!("{commit}.20261218-161000-2b3c4d")));
    for bad in [
        commit.clone(),
        format!("{commit}."),
        format!("{commit}.20261218-161000"),
        format!("{commit}.20261218-161000-2B3C4D"),
        format!("{commit}.20261218-161000-2b3c4d-1"),
        format!("{}.20261218-161000-2b3c4d", &commit[1..]),
        format!("{commit}.20261218-161000-2b3c4d\n"),
    ] {
        assert!(!is_release(&bad), "{bad}");
    }
}

#[test]
fn a_stage_changes_the_figures_that_it_names_and_no_wait_is_nothing() {
    let own = |text: &str| toml::from_str::<Figures>(text).map(|f| f.over(Limits::DEFAULT));
    let limits = own("wait_seconds=30\nstart_seconds=900").unwrap();
    limits.validate().unwrap();
    assert_eq!((limits.wait_seconds, limits.start_seconds), (30, 900));
    assert_eq!(limits.agent_start_seconds, 300);
    assert!(
        limits
            .shown()
            .contains("start 900 s (start_seconds), stop none")
    );
    assert!(own("wait_seconds=0").unwrap().validate().is_err());
    assert!(own("agent_start_seconds=0").unwrap().validate().is_err());
    assert!(own("agent_back_seconds=0").unwrap().validate().is_err());
    assert!(own("wait=1").is_err());
}

const RELEASE: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";

/// A hub's host with one unit staged and its protected directory, and a systemd that does
/// what it is told until the run is cut off.
struct Played {
    dir: OwnedDir,
    name: &'static str,
    apps: Vec<&'static str>,
    active: RefCell<BTreeSet<String>>,
    /// They do not start.
    bad: RefCell<Vec<String>>,
    /// They get ready and end.
    ends: RefCell<Vec<String>>,
    /// How many calls are still answered.
    left: Cell<Option<usize>>,
}

impl Io for Played {
    fn control(&self, args: &[&str], _: Option<Duration>) -> Result<String> {
        self.call()?;
        let service = args.last().unwrap().to_string();
        let verb = args.iter().find(|a| !a.starts_with("--")).unwrap();
        match *verb {
            "show" => {
                let on = self.active.borrow().contains(&service);
                return Ok(if on { "active" } else { "inactive" }.into());
            }
            "enable" => {
                if !enabled(&self.home(), &service) {
                    symlink(self.units().join(&service), self.wants().join(&service))?;
                }
                if args.contains(&"--now") {
                    self.start(&service)?;
                }
            }
            "disable" if enabled(&self.home(), &service) => {
                fs::remove_file(self.wants().join(&service))?;
            }
            "start" => self.start(&service)?,
            "stop" => drop(self.active.borrow_mut().remove(&service)),
            "disable" | "kill" | "reset-failed" | "daemon-reload" => (),
            _ => panic!("{args:?}"),
        }
        Ok(String::new())
    }

    fn helper(&self, _: &Unit, verb: &str) -> Result<String> {
        self.call()?;
        Ok(match verb {
            "status" => format!("installed {RELEASE}\nprevious none\n"),
            "selection" => "a\n".into(),
            "verify" => "ready to roll\n".into(),
            _ => panic!("{verb}"),
        })
    }
}

impl Played {
    fn new(name: &'static str) -> Self {
        let apps = match name {
            ALONE => vec![ALONE, AGENT],
            _ => vec![name],
        };
        let new = Self {
            dir: OwnedDir::new("move").unwrap(),
            name,
            apps,
            active: Default::default(),
            bad: Default::default(),
            ends: Default::default(),
            left: Default::default(),
        };
        let base = new.home().join(".local/share/hgl-v3");
        for dir in [
            new.wants(),
            base.join("bin"),
            base.join("logins"),
            base.join("bridge"),
            base.join("nats"),
            base.join("services"),
            new.root().join(name).join("bin"),
        ] {
            let mut make = fs::DirBuilder::new();
            make.recursive(true).mode(0o700).create(dir).unwrap();
        }
        let put = |path: PathBuf, text: &str| {
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        let conf = "server_name: hgl-v3-1\nhttp: \"127.0.0.1:8323\"\n";
        put(base.join("nats/nats.conf"), conf);
        let agent = format!("services/{AGENT}.toml");
        put(base.join(agent), "[deploy.agent]\nlock='/x/lock'\n");
        let dir = new.root().join(name);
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
        let mut host = new.open();
        host.save(&settings).unwrap();
        host.adopt_program(&new.apps, &new.protected(), &digest(b"one"))
            .unwrap();
        for app in &new.apps {
            new.control(&["enable", "--now", &single(app)], None)
                .unwrap();
        }
        new
    }
    fn home(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("svc")
    }
    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("units")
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
    fn staged(&self, app: &str) -> String {
        let bin = self.home().join(".local/share/hgl-v3/services/bin");
        fs::read_to_string(bin.join(app)).unwrap()
    }
    fn open(&self) -> Host {
        Host::open_at(self.home(), false).unwrap()
    }
    fn call(&self) -> Result<()> {
        if let Some(left) = self.left.get() {
            ensure!(left > 0, "cut off");
            self.left.set(Some(left - 1));
        }
        Ok(())
    }
    fn start(&self, service: &str) -> Result<()> {
        if self.active.borrow().contains(service) {
            return Ok(());
        }
        // The two sides are in `Conflicts=`.
        for app in &self.apps {
            let slot = slot(app, "a");
            for [this, other] in [[&single(app), &slot], [&slot, &single(app)]] {
                if this == service {
                    self.active.borrow_mut().remove(other);
                }
            }
        }
        ensure!(!self.bad.borrow().iter().any(|s| s == service), "failed");
        if !self.ends.borrow().iter().any(|s| s == service) {
            self.active.borrow_mut().insert(service.into());
        }
        Ok(())
    }
    /// Of two enabled sides systemd starts the one that names the other in `Conflicts=`.
    fn boot(&self) {
        self.active.borrow_mut().clear();
        for app in &self.apps {
            for service in [single(app), slot(app, "a")] {
                if enabled(&self.home(), &service) {
                    let _ = self.start(&service);
                }
            }
        }
    }
    fn go(&self, way: Way) -> Result<()> {
        match way {
            Way::There => switch(&self.root(), &self.open(), self.name, None, self),
            Way::Back => super::back(&self.root(), &mut self.open(), self.name, self),
        }
    }
    /// The side of each app that runs. A boot starts that one too.
    fn runs(&self) -> Vec<&'static str> {
        let side = |app: &&str| {
            let sides = [("slot", slot(app, "a")), ("single", single(app))];
            let on = |s: &String| self.active.borrow().contains(s);
            let run: Vec<_> = sides.iter().filter(|(_, s)| on(s)).collect();
            let boot = sides.iter().find(|(_, s)| enabled(&self.home(), s));
            assert_eq!(run, Vec::from_iter(boot), "{app}");
            run[0].0
        };
        self.apps.iter().map(side).collect()
    }
    /// The move is over: every app is on this side, and the other one is not even enabled.
    fn all(&self, side: &str) -> bool {
        let other = |app: &&str| match side {
            "slot" => single(app),
            _ => slot(app, "a"),
        };
        self.runs().iter().all(|s| *s == side)
            && !self
                .apps
                .iter()
                .any(|app| enabled(&self.home(), &other(app)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    There,
    Back,
}

/// hgl-ai#4183: each call to systemd or to the helper is once the last one of a run.
#[test]
fn a_move_that_is_cut_off_anywhere_leaves_a_service_for_the_next_boot() {
    for (name, way) in [
        ("lander", Way::There),
        ("lander", Way::Back),
        (ALONE, Way::There),
        (ALONE, Way::Back),
    ] {
        let (from, to) = match way {
            Way::There => ("single", "slot"),
            Way::Back => ("slot", "single"),
        };
        let mut calls = 0;
        loop {
            let mut whole = false;
            // The host boots or not, and the new side starts then or not.
            for (boots, starts) in [(false, true), (true, true), (false, false), (true, false)] {
                let at = format!("{name} {way:?}, {calls} calls, boot {boots}, starts {starts}");
                let host = Played::new(name);
                if way == Way::Back {
                    host.go(Way::There).unwrap();
                }
                host.left.set(Some(calls));
                whole = host.go(way).is_ok();
                host.left.set(None);
                if whole {
                    break;
                }
                if boots {
                    host.boot();
                }
                let runs = |s: &String| host.active.borrow().contains(s);
                for app in &host.apps {
                    let sides = [single(app), slot(app, "a")];
                    assert!(sides.iter().any(|s| enabled(&host.home(), s)), "{at}");
                    assert!(!boots || sides.iter().any(runs), "{at}");
                }
                let mut ready = true;
                if !starts {
                    let new = |app: &&str| match way {
                        Way::There => slot(app, "a"),
                        Way::Back => single(app),
                    };
                    let new: Vec<_> = host.apps.iter().map(new).collect();
                    ready = new.iter().all(runs);
                    *host.bad.borrow_mut() = new;
                }
                match host.go(way) {
                    Ok(()) => assert!(host.all(to), "{at}"),
                    // The run before had got past the last step but its files.
                    Err(e) if e.to_string().contains("is no pair here") => {
                        assert!(host.all(to), "{at}");
                    }
                    Err(e) => {
                        assert!(!starts && !ready, "{at}: {e:#}");
                        // The apps go together, but for what the run before had enabled.
                        let runs = host.runs();
                        assert!(runs.contains(&from), "{at}: {runs:?}");
                    }
                }
            }
            if whole {
                break;
            }
            calls += 1;
        }
        assert!(calls >= 10, "{name} {way:?}: {calls}");
    }
}

#[test]
fn a_slot_that_gets_ready_and_ends_gives_way_to_the_single_service() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        host.ends.borrow_mut().push(slot(name, "a"));
        let why = format!("{:#}", host.go(Way::There).unwrap_err());
        assert!(why.starts_with("the single service runs again"), "{why}");
        assert!(why.contains("does not run any more"), "{why}");
        assert!(host.all("single"));
        host.ends.borrow_mut().clear();
        host.go(Way::There).unwrap();
        assert!(host.all("slot"));
    }
}

#[test]
fn a_single_service_that_does_not_run_gives_way_to_the_pair() {
    for name in ["lander", ALONE] {
        let host = Played::new(name);
        host.go(Way::There).unwrap();
        let last = single(host.apps.last().unwrap());
        for fault in [&host.bad, &host.ends] {
            fault.borrow_mut().push(last.clone());
            let why = format!("{:#}", host.go(Way::Back).unwrap_err());
            assert!(why.starts_with("the pair runs again"), "{why}");
            assert!(host.all("slot"));
            fault.borrow_mut().clear();
        }
        host.bad.borrow_mut().extend([last, slot(name, "a")]);
        let why = format!("{:#}", host.go(Way::Back).unwrap_err());
        assert!(why.starts_with("GOING BACK FAILED TOO"), "{why}");
        // A boot has the slots.
        host.bad.borrow_mut().clear();
        host.boot();
        assert!(host.all("slot"));
        host.go(Way::Back).unwrap();
        assert!(host.all("single"));
    }
}

/// What a run that was cut off started can have taken work since.
#[test]
fn a_slot_that_an_earlier_run_started_is_not_stopped() {
    let host = Played::new("lander");
    host.go(Way::There).unwrap();
    let (single, slot) = (single("lander"), slot("lander", "a"));
    host.control(&["enable", &single], None).unwrap();
    host.control(&["disable", &slot], None).unwrap();
    // The next run reads the state, writes the services, and its helper refuses `verify`.
    let runs = || host.active.borrow().contains(&slot) && enabled(&host.home(), &single);
    for calls in 0.. {
        host.left.set(Some(calls));
        let done = host.go(Way::There).is_ok();
        host.left.set(None);
        assert!(host.active.borrow().contains(&slot), "{calls} calls");
        if done {
            break;
        }
        assert!(runs() || enabled(&host.home(), &slot), "{calls} calls");
    }
    assert!(host.all("slot"));
}

/// hgl-ai#4183: deploy's two services have one program in two places.
#[test]
fn a_way_back_goes_on_after_each_program_that_it_replaced() {
    use crate::{client::INTERRUPT, managed::CUT};
    for programs in 0..=2 {
        let host = Played::new(ALONE);
        host.go(Way::There).unwrap();
        fs::write(host.protected(), "two").unwrap();
        match programs {
            0 => INTERRUPT.set(Some("services/bin/deploy")),
            1 => INTERRUPT.set(Some("services/bin/deploy-agent")),
            // Both, and not the record of it. Three writes announce them.
            _ => CUT.set(Some(3)),
        }
        assert!(host.go(Way::Back).is_err());
        INTERRUPT.set(None);
        CUT.set(None);
        let has = [ALONE, AGENT].map(|app| host.staged(app));
        let two = has.iter().filter(|text| *text == "two").count();
        assert_eq!(two, programs, "{has:?}");
        assert!(host.all("slot"));

        host.go(Way::Back).unwrap();
        assert_eq!([ALONE, AGENT].map(|app| host.staged(app)), ["two", "two"]);
        assert!(host.all("single"));
        let record = host.home().join(".local/share/hgl-v3/bridge/host.toml");
        assert!(!fs::read_to_string(record).unwrap().contains("next = "));
    }
}
