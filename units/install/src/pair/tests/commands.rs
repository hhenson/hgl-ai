//! A unit without a service in its place: install, replace and back (hgl-ai#7287).
use super::*;
use crate::{client::launch::worker_cap, managed::CUT, requests::WORKERS, sys::Output};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

/// A hub's host with one such unit staged and in root's directory, and its helper.
struct Played {
    place: Place,
    /// What the helper's `status` begins with.
    journal: RefCell<String>,
    health: RefCell<Output>,
    confined: Cell<bool>,
    /// How often cap was asked.
    asked: Cell<usize>,
}

impl std::ops::Deref for Played {
    type Target = Place;
    fn deref(&self) -> &Place {
        &self.place
    }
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
        assert_eq!(program, self.protected());
        Ok(self.health.borrow().clone())
    }

    /// It takes the staged cap as the real one does, and does not start it.
    fn confined(&self, host: &Host, program: &Path, files: &[PathBuf]) -> Result<bool> {
        assert_eq!(program, self.protected());
        assert_eq!(command::staged_cap(host)?.is_some(), self.name == "cap");
        // Cap reads these files itself.
        let runs = command::confined_runs(host.role, files)?;
        let profiles: Vec<_> = runs.iter().map(|(profile, _)| *profile).collect();
        assert_eq!(profiles, ["seat", "build", "test"]);
        for (_, file) in runs {
            let file: toml::Table = toml::from_str(&fs::read_to_string(file)?)?;
            assert_eq!(file["cap"]["unit_places"].as_str(), self.root().to_str());
        }
        self.asked.set(self.asked.get() + 1);
        Ok(self.confined.get())
    }
}

const WORKER: &str = "[hub]\nurl = \"nats://x:1\"\n";

fn report(unit: &str, level: &str) -> Output {
    let check = serde_json::json!({"name": "settings", "level": level, "detail": "no host"});
    let said = serde_json::json!({"unit": unit, "version": "1", "checks": [check]});
    Output::success(said.to_string())
}

impl Played {
    /// The login has the program that root installed.
    fn new(name: &'static str, shared: bool) -> Self {
        let new = Self {
            place: Place::new("repo#1-place", name),
            journal: RefCell::new(format!("installed {OLD}")),
            health: RefCell::new(report(name, "ok")),
            confined: Cell::new(true),
            asked: Cell::new(0),
        };
        let mut host = new.open();
        if shared {
            let table = format!("work_root = {:?}", crate::places::ROOT);
            host.tables
                .insert("tree".into(), table.parse::<toml::Table>().unwrap().into());
        }
        let mut settings = crate::client::Settings::bootstrap("one", USER, "nats://x:1");
        for worker in WORKERS {
            settings.program.insert(worker.into(), digest(b"launcher"));
        }
        host.save(&settings).unwrap();
        let files = host.worker_files(&settings).into_iter();
        let files = files.map(|file| (file, WORKER.into()));
        host.put_settings(host.tables.clone(), files.collect())
            .unwrap();
        drop(host);
        new.stage("one").unwrap();
        new
    }
    fn stage(&self, program: &str) -> Result<()> {
        let path = self.top().join("staged");
        put(&path, program);
        self.open().stage_command(self.name, &path)
    }
    fn go(&self, release: Option<&str>) -> Result<()> {
        let root = self.root();
        switch(&root, &mut self.open(), self.name, release, self)
    }
    fn back(&self) -> Result<()> {
        let root = self.root();
        crate::pair::back(&root, &mut self.open(), self.name, self)
    }
    /// Deploy rolls it.
    fn roll(&self) {
        put(self.protected(), "two");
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
    /// The files with `cap.unit_places`.
    fn with_places(&self) -> Vec<PathBuf> {
        let files = self.files().into_iter();
        files
            .filter(|(p, t)| {
                p.file_name().and_then(|name| name.to_str()) != Some(".host-recorded")
                    && t.contains("unit_places")
            })
            .map(|(p, _)| p)
            .collect()
    }
    /// As it was before any of them had it.
    fn without_places(&self) {
        let mut host = self.open();
        let mut tables = host.tables.clone();
        tables.remove("cap");
        let files = host.worker_files(&host.settings().unwrap()).into_iter();
        let files = files.map(|file| (file, WORKER.into())).collect();
        host.put_settings(tables, files).unwrap();
        drop(host);
        assert!(self.with_places().is_empty());
    }
    /// The files of the login that are the program `text`.
    fn with(&self, text: &str) -> Vec<PathBuf> {
        let files = self.files().into_iter();
        files.filter(|(_, t)| t == text).map(|(p, _)| p).collect()
    }
    /// Those that start the program in its place.
    fn launchers(&self) -> Vec<PathBuf> {
        let exec = format!("exec '{}' \"$@\"\n", self.protected().display());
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
    assert_eq!(fs::read_to_string(host.protected()).unwrap(), "two");
    assert_eq!(host.launchers(), copies);
}

/// Each write and each word of the helper is once the last one of the run.
fn moves_through_any_stop(name: &'static str) {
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

/// It has the most files.
#[test]
fn a_command_moves_through_any_stop() {
    moves_through_any_stop("checks");
}

/// The next try starts the cap that is staged, whichever side of the move that is.
#[test]
fn cap_moves_through_any_stop() {
    moves_through_any_stop("cap");
}

/// Its files are open too, and no launcher is or was to be among them.
#[test]
fn a_stage_that_was_cut_off_is_no_move() {
    let mut open = 0;
    for cuts in 0.. {
        let host = Played::new("checks", false);
        CUT.set(Some(cuts));
        let end = host.stage("two");
        CUT.set(None);
        let Err(why) = end else { break };
        assert!(format!("{why:#}").contains("cut off"), "{cuts}: {why:#}");
        let settings = host.open().settings().unwrap();
        if host.open().whole(&settings).is_ok() {
            continue;
        }
        open += 1;
        let before = host.files();
        let why = host.back().unwrap_err().to_string();
        assert!(why.contains("does not run from its place here"), "{why}");
        for release in [None, Some(NEW)] {
            let why = host.go(release).unwrap_err().to_string();
            assert!(why.contains("Repeat its stage first"), "{why}");
        }
        assert!(host.files() == before, "{cuts}");
        assert_eq!(fs::read_to_string(host.protected()).unwrap(), "one");
        host.stage("two").unwrap();
        host.go(Some(NEW)).unwrap();
    }
    assert!(open > 3, "{open}");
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
    // Deploy's agent takes an answer only below 128 KiB.
    let long = |bytes: usize| {
        let said = report("tree", "ok").stdout;
        let rest = " ".repeat(bytes - said.len());
        Output::success(said + &rest)
    };
    *host.health.borrow_mut() = long(128 * 1024);
    refused(&host, "too long: 131072 bytes");
    *host.health.borrow_mut() = long(128 * 1024 - 1);
    host.confined.set(false);
    refused(&host, "does not let a confined turn");
    *host.health.borrow_mut() = report("tree", "warn");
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

/// Cap grants a confined run what is in the places by this setting alone (hgl-ai#7341).
#[test]
fn the_first_place_is_written_into_the_host_file_once() {
    let cap = |host: &Played| host.open().tables.get("cap").cloned();
    let set = |host: &Played, table: &str| {
        let mut open = host.open();
        let table = table.parse::<toml::Table>().unwrap();
        open.tables.insert("cap".into(), table.into());
        let settings = open.settings().unwrap();
        open.save(&settings).unwrap();
    };
    let host = Played::new("tree", false);
    assert_eq!(cap(&host), None);
    host.go(None).unwrap();
    let wanted = |host: &Played, rest: &str| {
        let table = format!("unit_places = {:?}\n{rest}", host.root());
        Some(table.parse::<toml::Table>().unwrap().into())
    };
    assert_eq!(cap(&host), wanted(&host, ""));
    // The next move finds it, and it outlasts the way back.
    host.back().unwrap();
    assert_eq!(cap(&host), wanted(&host, ""));
    host.go(None).unwrap();
    assert_eq!(cap(&host), wanted(&host, ""));

    // The other keys stay, and a refusal writes nothing.
    let own = "total_gib = 64\nrecheck = \"5s\"\n";
    let host = Played::new("tree", false);
    set(&host, own);
    let others = |host: &Played| {
        let mut tables = host.open().tables.clone();
        tables.retain(|name, _| !matches!(name, "cap" | "install"));
        tables
    };
    let (before, rest) = (host.files(), others(&host));
    host.confined.set(false);
    host.go(None).unwrap_err();
    assert!(host.files() == before);
    host.confined.set(true);
    host.go(None).unwrap();
    assert_eq!(cap(&host), wanted(&host, own));
    assert_eq!(others(&host), rest);

    // Each worker's file has what a stage of that worker would give it, and its own tables.
    let open = host.open();
    let places = worker_cap(&open.tables).unwrap();
    for file in open.worker_files(&open.settings().unwrap()) {
        let file: toml::Table = toml::from_str(&fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(file["cap"], places.clone().into());
        assert_eq!(file["hub"]["url"].as_str(), Some("nats://x:1"));
    }
    drop(open);

    // A unit that is in its place already gets the setting too, if cap then starts it.
    set(&host, own);
    let (copies, before) = (host.launchers(), host.files());
    host.confined.set(false);
    let why = host.go(None).unwrap_err().to_string();
    assert!(why.contains("does not let a confined turn"), "{why}");
    assert!(host.files() == before);
    host.confined.set(true);
    host.go(None).unwrap();
    let asked = host.asked.get();
    host.go(None).unwrap();
    assert_eq!(host.asked.get(), asked);
    assert_eq!(cap(&host), wanted(&host, own));
    assert_eq!(host.launchers(), copies);
}

/// A cap that is staged after a cut and refuses the program finds no setting that an asked one
/// had not agreed to, and gets none.
#[test]
fn a_refusal_after_any_stop_adds_no_places() {
    for moved in [false, true] {
        let mut partly = 0;
        for cuts in 0.. {
            let host = Played::new("tree", false);
            if moved {
                host.go(None).unwrap();
                host.without_places();
            }
            let asked = host.asked.get();
            CUT.set(Some(cuts));
            let end = host.go(None);
            CUT.set(None);
            if end.is_ok() {
                break;
            }
            let at = format!("{moved}, {cuts}");
            let (places, launchers) = (host.with_places(), host.launchers());
            assert!(places.is_empty() || host.asked.get() > asked, "{at}");
            partly += usize::from((1..3).contains(&places.len()));

            host.confined.set(false);
            let again = host.go(None);
            // Only a move that had ended, settings and all, is not asked about.
            assert!(
                again.is_err() || launchers.len() == 2 && places.len() == 3,
                "{at}"
            );
            assert_eq!(host.with_places(), places, "{at}");
            assert_eq!(host.launchers(), launchers, "{at}");
            host.confined.set(true);
            host.go(None).unwrap();
            assert_eq!(host.with_places().len(), 3, "{at}");
        }
        assert!(partly > 1, "{moved}: {partly}");
    }
}

/// Its record has the two digests of that stage alone.
#[test]
fn a_worker_file_of_a_stage_that_was_cut_off_is_left_alone() {
    let mut open = 0;
    for cuts in 0.. {
        let host = Played::new("tree", false);
        host.go(None).unwrap();
        host.without_places();
        let mut held = host.open();
        let file = held.worker_files(&held.settings().unwrap()).remove(0);
        let other = vec![(file, WORKER.replace("x:1", "x:2"))];
        let tables = held.tables.clone();
        CUT.set(Some(cuts));
        let end = held.put_settings(tables, other.clone());
        CUT.set(None);
        drop(held);
        if end.is_ok() {
            break;
        }
        let settings = host.open().settings().unwrap();
        if host.open().whole(&settings).is_ok() {
            continue;
        }
        open += 1;
        let before = host.files();
        let why = host.go(None).unwrap_err().to_string();
        assert!(why.contains("Repeat its stage first"), "{cuts}: {why}");
        let mut held = host.open();
        let tables = held.tables.clone();
        let why = held.put_settings(tables, other).unwrap_err().to_string();
        assert!(why.contains("Repeat its stage first"), "{cuts}: {why}");
        drop(held);
        assert!(host.files() == before, "{cuts}");
        host.open();
    }
    assert!(open > 1, "{open}");
}

#[test]
fn another_directory_of_places_is_refused_before_anything_changes() {
    for bad in ["\"/elsewhere\"", "5"] {
        let host = Played::new("tree", false);
        host.stage("two").unwrap();
        let mut open = host.open();
        let table = format!("unit_places = {bad}\n").parse::<toml::Table>();
        open.tables.insert("cap".into(), table.unwrap().into());
        let settings = open.settings().unwrap();
        open.save(&settings).unwrap();
        drop(open);
        let before = host.files();
        let why = host.go(Some(NEW)).unwrap_err().to_string();
        assert!(why.contains(&format!("is {bad}, and")), "{why}");
        assert!(why.contains(host.root().to_str().unwrap()), "{why}");
        assert!(host.files() == before, "{bad}");
        assert_eq!(fs::read_to_string(host.protected()).unwrap(), "one");
    }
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
