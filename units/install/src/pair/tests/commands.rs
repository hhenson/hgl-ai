//! A unit without a service in its place: install, replace and back (hgl-ai#7287).
use super::*;
use crate::{managed::CUT, sys::Output};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};

const OLD: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";
const NEW: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b.20261219-161000-2b3c4d";

/// A hub's host with one such unit staged and in root's directory, and its helper.
struct Played {
    dir: OwnedDir,
    name: &'static str,
    /// What the helper's `status` begins with.
    journal: RefCell<String>,
    health: RefCell<Output>,
    confined: Cell<bool>,
}

impl Io for Played {
    fn control(&self, args: &[&str], _: Option<Duration>) -> Result<String> {
        // Of deploy's agent alone, which is down. The unit has no service.
        assert!(args[0] == "show" && args.last().unwrap().contains(AGENT));
        Ok("inactive".into())
    }

    /// As one without a manager answers.
    fn helper(&self, unit: &Unit, verb: &str) -> Result<String> {
        crate::managed::cut()?;
        let journal = self.journal.borrow().clone();
        let stage = |name| fs::read_to_string(unit.dir.join("stage").join(name)).unwrap();
        Ok(match verb {
            "status" => format!("{journal}\nprevious none\n"),
            "verify" => {
                ensure!(journal.starts_with("installed"), "incomplete");
                "ready to roll\n".into()
            }
            "check" => {
                let now = journal.strip_prefix("installed ").context("incomplete")?;
                let sum = digest(stage("program").as_bytes());
                format!("{sum}\nchecked {} over {now}\n", stage("commit").trim())
            }
            "install" => {
                *self.journal.borrow_mut() = format!("install {NEW} over {OLD}");
                crate::managed::cut()?;
                put(&unit.program, &stage("program"));
                crate::managed::cut()?;
                *self.journal.borrow_mut() = format!("installed {NEW}");
                String::new()
            }
            "rollback" => {
                assert!(journal.starts_with("install "), "{journal}");
                put(&unit.program, "one");
                *self.journal.borrow_mut() = format!("installed {OLD}");
                String::new()
            }
            _ => panic!("{verb}"),
        })
    }

    fn health(&self, _: &Host, program: &Path) -> Result<Output> {
        assert_eq!(program, self.place());
        Ok(self.health.borrow().clone())
    }

    fn confined(&self, _: &Host, program: &Path) -> Result<bool> {
        assert_eq!(program, self.place());
        Ok(self.confined.get())
    }
}

fn put(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn report(unit: &str, level: &str) -> Output {
    let check = serde_json::json!({"name": "settings", "level": level, "detail": "no host"});
    let said = serde_json::json!({"unit": unit, "version": "1", "checks": [check]});
    Output::success(said.to_string())
}

impl Played {
    /// The login has the program that root installed.
    fn new(name: &'static str, shared: bool) -> Self {
        let new = Self {
            dir: OwnedDir::new("repo#1-place").unwrap(),
            name,
            journal: RefCell::new(format!("installed {OLD}")),
            health: RefCell::new(report(name, "ok")),
            confined: Cell::new(true),
        };
        let (base, dir) = (new.base(), new.top().join("units").join(name));
        for dir in [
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
        put(&base.join("nats/nats.conf"), conf);
        put(&new.place(), "one");
        let user = crate::client::identity("id", "-un").unwrap();
        let profile = format!(
            "deploy_user {user}\nbinary {}\nstage {}\n",
            new.place().display(),
            dir.join("stage").display()
        );
        put(&dir.join("profile"), &profile);
        let mut host = new.open();
        if shared {
            let table = format!("work_root = {:?}", crate::places::ROOT);
            host.tables
                .insert("tree".into(), table.parse::<toml::Table>().unwrap().into());
        }
        let settings = crate::client::Settings::bootstrap("one", &user, "nats://x:1");
        host.save(&settings).unwrap();
        drop(host);
        new.stage("one").unwrap();
        new
    }
    fn top(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }
    fn home(&self) -> PathBuf {
        self.top().join("svc")
    }
    fn base(&self) -> PathBuf {
        self.home().join(".local/share/hgl-v3")
    }
    fn place(&self) -> PathBuf {
        let unit = self.top().join("units").join(self.name);
        unit.join("bin").join(self.name)
    }
    /// Each open also proves that every staged file is as it is recorded.
    fn open(&self) -> Host {
        Host::open_at(self.home(), false).unwrap()
    }
    fn stage(&self, program: &str) -> Result<()> {
        let path = self.top().join("staged");
        put(&path, program);
        self.open().stage_command(self.name, &path)
    }
    fn go(&self, release: Option<&str>) -> Result<()> {
        let root = self.top().join("units");
        switch(&root, &mut self.open(), self.name, release, self)
    }
    fn back(&self) -> Result<()> {
        let root = self.top().join("units");
        crate::pair::back(&root, &mut self.open(), self.name, self)
    }
    /// Deploy rolls it.
    fn roll(&self) {
        put(&self.place(), "two");
        *self.journal.borrow_mut() = format!("installed {NEW}");
    }
    fn files(&self) -> BTreeMap<PathBuf, String> {
        fn walk(dir: &Path, found: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else {
                    let text = fs::read_to_string(&path).unwrap();
                    found.insert(path, text);
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(&self.home(), &mut found);
        found
    }
    /// The files of the login that are the program `text`.
    fn with(&self, text: &str) -> Vec<PathBuf> {
        let files = self.files().into_iter();
        files.filter(|(_, t)| t == text).map(|(p, _)| p).collect()
    }
    /// Those that start the program in its place.
    fn launchers(&self) -> Vec<PathBuf> {
        let exec = format!("exec '{}' \"$@\"\n", self.place().display());
        let files = self.files().into_iter();
        files
            .filter(|(_, t)| t.starts_with("#!/bin/sh\n") && t.ends_with(&exec))
            .map(|(p, _)| p)
            .collect()
    }
}

#[test]
fn a_command_goes_to_its_place_is_replaced_there_and_comes_back() {
    let all = COMMANDS.map(|name| (name, false)).into_iter();
    for (name, shared) in all.chain([("tree", true), ("roles", true)]) {
        let host = Played::new(name, shared);
        let copies = host.with("one");
        assert!(!copies.is_empty(), "{name}");

        host.go(None).unwrap();
        assert_eq!(host.launchers(), copies, "{name}");
        assert!(
            host.with("one").is_empty(),
            "{name}: an old program is left"
        );
        // The record knows the launcher, or nothing of this login could start it.
        let open = host.open();
        let settings = open.settings().unwrap();
        let key = if name == "cli" { "hgl-ai" } else { name };
        open.command(&settings, key).unwrap();
        assert!(launcher(&open, &settings, name).unwrap().is_some());
        drop(open);
        let root = format!("HGL_AI_ROOT='{}'", host.open().commands().display());
        let text = fs::read_to_string(&copies[0]).unwrap();
        assert_eq!(text.contains(&root), name == "cli", "{text}");

        // A roll needs nothing of the login, and the same command changes nothing.
        let before = host.files();
        host.roll();
        host.go(None).unwrap();
        assert!(host.files() == before, "{name}");
        host.go(Some(NEW)).unwrap();
        let why = host.go(Some(OLD)).unwrap_err().to_string();
        assert!(why.contains("from its place already"), "{why}");

        host.back().unwrap();
        assert_eq!(host.with("two"), copies, "{name}");
        assert!(host.launchers().is_empty(), "{name}");
        let why = host.back().unwrap_err().to_string();
        assert!(why.contains("does not run from its place here"), "{why}");
    }
}

#[test]
fn a_newer_staged_program_goes_to_the_place_with_its_release() {
    let host = Played::new("tree", false);
    host.stage("two").unwrap();
    let copies = host.with("two");
    let why = host.go(None).unwrap_err().to_string();
    assert!(why.ends_with("install pair tree --release COMMIT.BUILD"));
    assert_eq!(host.with("two"), copies);
    host.go(Some(NEW)).unwrap();
    assert_eq!(fs::read_to_string(host.place()).unwrap(), "two");
    assert_eq!(host.launchers(), copies);
}

/// Each write and each word of the helper is once the last one of the run.
#[test]
fn a_command_moves_through_any_stop() {
    // It has the most files.
    let name = "checks";
    for (to_place, newer) in [(true, false), (true, true), (false, true)] {
        for onward in [true, false] {
            let mut cuts = 0;
            loop {
                let host = Played::new(name, false);
                let copies = host.with("one");
                if !to_place {
                    host.go(None).unwrap();
                    host.roll();
                } else if newer {
                    host.stage("two").unwrap();
                }
                let release = (to_place && newer).then_some(NEW);
                let go = |place: bool, release| {
                    if place { host.go(release) } else { host.back() }
                };
                let at = format!("{name}, {to_place}, {newer}, {onward}, {cuts}");
                CUT.set(Some(cuts));
                let end = go(to_place, release).map_err(|e| format!("{e:#}"));
                CUT.set(None);
                let done = end.is_ok();
                if let Err(why) = end {
                    assert!(why.contains("cut off"), "{at}: {why}");
                    // Each file starts a version, the staged one or the one in the place.
                    let program = if newer { "two" } else { "one" };
                    let has = [host.with(program), host.launchers()].concat();
                    assert_eq!(has.len(), copies.len(), "{at}");
                    let then = to_place == onward;
                    match go(then, release.filter(|_| then)) {
                        Ok(()) => (),
                        // Nothing had changed yet.
                        Err(e) => assert!(
                            !then && e.to_string().contains("does not run from its place"),
                            "{at}: {e:#}"
                        ),
                    }
                    let ends = if then {
                        host.launchers()
                    } else {
                        host.with(program)
                    };
                    assert_eq!(ends, copies, "{at}");
                    let settings = host.open().settings().unwrap();
                    host.open().whole(&settings).unwrap();
                }
                if done {
                    break;
                }
                cuts += 1;
            }
            assert!(cuts > 3, "{name}: {cuts}");
        }
    }
}

#[test]
fn a_program_that_a_roll_or_a_turn_could_not_use_stays_where_it_is() {
    let refused = |host: &Played, part: &str| {
        let before = host.files();
        let why = format!("{:#}", host.go(None).unwrap_err());
        assert!(why.contains(part), "{part}: {why}");
        assert!(host.files() == before, "{part}");
    };
    // As the front command answers until it has a health of its own.
    let host = Played::new("cli", false);
    *host.health.borrow_mut() = Output {
        code: Some(1),
        ..Output::success(r#"{"error":"unknown group"}"#)
    };
    refused(&host, "gives no health report");

    let host = Played::new("tree", false);
    for (said, part) in [
        (report("tree", "fail"), "settings: no host"),
        (report("cap", "ok"), "gives no health report"),
        (
            Output {
                code: Some(1),
                ..report("tree", "warn")
            },
            "health command failed",
        ),
    ] {
        *host.health.borrow_mut() = said;
        refused(&host, part);
    }
    *host.health.borrow_mut() = report("tree", "warn");
    host.confined.set(false);
    refused(&host, "does not let a confined turn");
    host.confined.set(true);
    let agent = "[deploy.agent]\nlock='/x'\n";
    let file = host.base().join(format!("services/{AGENT}.toml"));
    put(&file, &format!("{agent}[deploy.agent.units.tree]\n"));
    refused(&host, "rolls tree already");
    put(&file, agent);
    host.go(None).unwrap();
    put(&file, &format!("{agent}[deploy.agent.units.tree]\n"));
    let why = host.back().unwrap_err().to_string();
    assert!(why.contains("Take tree out of its settings first"), "{why}");
}

#[test]
fn a_stage_replaces_no_program_that_runs_from_its_place() {
    for name in COMMANDS {
        let host = Played::new(name, false);
        host.go(None).unwrap();
        let before = host.files();
        let why = host.stage("two").unwrap_err().to_string();
        assert!(why.contains("deploy rolls its program"), "{why}");
        assert!(host.files() == before, "{name}");
        // The launcher that it names stands for the program.
        let named = PathBuf::from(why.rsplit(": ").next().unwrap());
        host.open().stage_command(name, &named).unwrap();
        assert!(host.files() == before, "{name}");
        host.back().unwrap();
        host.stage("two").unwrap();
    }
}
