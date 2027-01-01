//! A command of a Mac's seat home in its place (hgl-ai#7292). Root's step has filled the place, and
//! deploy's agent has the unit already.
use super::*;
use crate::{
    client::mac::home::{Home, SEAT_DIRS},
    sys::Output,
};
use std::cell::{Cell, RefCell};

struct Mac {
    home: Home,
    name: &'static str,
    release: RefCell<String>,
    confined: Cell<bool>,
    /// What deploy does at the next look at the program, or after the next word of the helper.
    meanwhile: Cell<Option<fn(&Mac)>>,
}

impl Io for Mac {
    fn control(&self, args: &[&str], _: Option<Duration>) -> Result<String> {
        panic!("a Mac has no systemd: {args:?}")
    }
    /// The login has the right to no other word that is used here.
    fn helper(&self, _: &Unit, verb: &str) -> Result<String> {
        assert_eq!(verb, "status");
        let said = format!("{}\nprevious none\n", self.release.borrow());
        self.deploy_acts();
        Ok(said)
    }
    fn health(&self, _: &Host, program: &Path) -> Result<Output> {
        assert_eq!(program, self.place());
        self.deploy_acts();
        let said = serde_json::json!({"unit": self.name, "version": "1", "checks": []});
        Ok(Output::success(said.to_string()))
    }
    fn confined(&self, host: &Host, program: &Path, files: &[PathBuf]) -> Result<bool> {
        assert_eq!(program, self.place());
        // The workers have another login, with a cap of its own.
        let runs = command::confined_runs(host.role, files)?;
        assert_eq!(runs.len(), 1);
        let (profile, file) = runs[0];
        assert_eq!(profile, "seat");
        let file: toml::Table = toml::from_str(&fs::read_to_string(file)?)?;
        assert_eq!(file["cap"]["unit_places"].as_str(), self.units().to_str());
        Ok(self.confined.get())
    }
}

impl Mac {
    /// The login has the program `one` that root took.
    fn new(name: &'static str) -> Self {
        let mac = Self {
            home: Home::new(SEAT_DIRS).unwrap(),
            name,
            release: RefCell::new(format!("installed {OLD}")),
            confined: Cell::new(true),
            meanwhile: Cell::new(None),
        };
        let settings = crate::client::Settings::bootstrap("one", USER, "nats://x:1");
        mac.open().save(&settings).unwrap();
        mac.stage("one").unwrap();
        let dir = mac.units().join(name);
        make(&dir.join("bin"));
        put(mac.place(), "one");
        let profile = format!(
            "deploy_user {USER}\nbinary {}\nstage {}\n",
            mac.place().display(),
            dir.join("stage").display()
        );
        put(dir.join("profile"), &profile);
        mac
    }
    fn open(&self) -> Host {
        let mut host = self.home.open().unwrap();
        host.user = || Ok(USER.into());
        host
    }
    fn units(&self) -> PathBuf {
        self.home.path.with_file_name("units")
    }
    fn place(&self) -> PathBuf {
        self.units().join(self.name).join("bin").join(self.name)
    }
    fn stage(&self, program: &str) -> Result<()> {
        let path = self.home.path.with_file_name("staged");
        put(&path, program);
        self.open().stage_command(self.name, &path)
    }
    fn deploy_acts(&self) {
        if let Some(act) = self.meanwhile.take() {
            act(self);
        }
    }
    /// The program in the place becomes another file, as the helper does it.
    fn replace(&self, program: &str, release: &str) {
        let new = self.place().with_extension("new");
        put(&new, program);
        fs::rename(new, self.place()).unwrap();
        *self.release.borrow_mut() = format!("installed {release}");
    }
    fn roll(&self) {
        self.replace("two", NEW);
    }
    /// Deploy's install, which takes the program alone first. Whether it could.
    fn installs(&self) -> bool {
        let program = fs::File::open(self.place()).unwrap();
        let free = program.try_lock().is_ok();
        if free {
            self.roll();
        }
        free
    }
    fn go(&self, release: Option<&str>) -> Result<()> {
        let mut host = self.open();
        switch(&root(&host)?, &mut host, self.name, release, self)
    }
    fn back(&self) -> Result<()> {
        let mut host = self.open();
        crate::pair::back(&root(&host)?, &mut host, self.name, self)
    }
    /// What each file of the login that holds the command is.
    fn files(&self) -> Vec<String> {
        let host = self.open();
        let files = host.settings().unwrap().copies(&host, self.name);
        assert!(!files.is_empty());
        let read = |file| fs::read_to_string(file).unwrap();
        files.into_iter().map(read).collect()
    }
    fn launched(&self) -> bool {
        let host = self.open();
        in_place(&host, &host.settings().unwrap(), self.name, &self.place()).unwrap()
    }
    /// What doctor says of the place.
    fn row(&self) -> hgl_ai_kit::way::Level {
        let host = self.open();
        let rows = crate::client::mac::command_rows(&host, &host.settings().unwrap());
        assert_eq!(rows.len(), 1);
        rows[0].level
    }
}

#[test]
fn a_command_of_a_mac_goes_to_its_place_is_rolled_there_and_comes_back() {
    use hgl_ai_kit::way::Level;
    for name in COMMANDS {
        let mac = Mac::new(name);
        assert_eq!(mac.row(), Level::Warn, "{name}");
        mac.go(None).unwrap();
        assert!(mac.launched(), "{name}");
        assert_eq!(mac.row(), Level::Ok, "{name}");

        // A roll needs nothing of the login, and only a roll replaces the program.
        let before = mac.files();
        mac.roll();
        mac.go(None).unwrap();
        assert_eq!(mac.files(), before, "{name}");
        let why = mac.stage("three").unwrap_err().to_string();
        assert!(why.contains("deploy rolls its program"), "{why}");

        mac.back().unwrap();
        assert!(mac.files().iter().all(|text| text == "two"), "{name}");
        let why = mac.back().unwrap_err().to_string();
        assert!(why.contains("does not run from its place here"), "{why}");
    }
}

#[test]
fn a_place_with_another_program_is_used_once_its_release_is_named() {
    let mac = Mac::new("tree");
    mac.roll();
    let before = mac.files();
    let named = format!("install pair tree --release {NEW}");
    for release in [None, Some(OLD)] {
        let why = mac.go(release).unwrap_err().to_string();
        assert!(why.ends_with(&named), "{why}");
        assert_eq!(mac.files(), before);
    }
    mac.go(Some(NEW)).unwrap();
    assert!(mac.launched());
    assert_eq!(fs::read_to_string(mac.place()).unwrap(), "two");
}

/// The agent runs on, so it can want to roll at any moment.
#[test]
fn no_install_comes_between_the_look_and_the_last_file() {
    let mac = Mac::new("tree");
    let refused: fn(&Mac) = |mac| assert!(!mac.installs(), "the place is not held");
    // At the first word of the helper.
    mac.meanwhile.set(Some(refused));
    mac.go(None).unwrap();
    assert!(mac.meanwhile.take().is_none() && mac.launched());
    mac.meanwhile.set(Some(refused));
    mac.back().unwrap();
    assert!(mac.meanwhile.take().is_none());
    assert!(mac.files().iter().all(|text| text == "one"));
    // Nothing holds it afterwards.
    assert!(mac.installs());

    // And the other way round: an install that is under way is waited for by a person.
    mac.go(Some(NEW)).unwrap();
    let program = fs::File::open(mac.place()).unwrap();
    program.try_lock().unwrap();
    for end in [mac.go(None), mac.back()] {
        let why = end.unwrap_err().to_string();
        assert!(why.contains("a roll of tree is under way"), "{why}");
    }
    assert!(mac.launched());
}

/// Deploy's way back takes no lock.
#[test]
fn a_version_that_deploy_takes_back_meanwhile_is_not_what_the_login_gets() {
    let taken_back: fn(&Mac) = |mac| mac.replace("one", OLD);
    let refused = |end: Result<()>| {
        let why = end.unwrap_err().to_string();
        assert!(why.contains("deploy changed the program of tree"), "{why}");
    };
    let mac = Mac::new("tree");
    mac.roll();
    let before = mac.files();
    // After the helper's word, and then while the program is asked for its health.
    let later: fn(&Mac) = |mac| mac.meanwhile.set(Some(|mac| mac.replace("one", OLD)));
    for act in [taken_back, later] {
        mac.roll();
        mac.meanwhile.set(Some(act));
        refused(mac.go(Some(NEW)));
        assert_eq!(mac.files(), before);
    }
    mac.go(None).unwrap();
    mac.roll();
    let launchers = mac.files();
    // Before the login has the program, and once it has it.
    for act in [taken_back, later] {
        mac.roll();
        mac.meanwhile.set(Some(act));
        refused(mac.back());
        assert!(mac.meanwhile.take().is_none());
        assert_eq!(mac.files(), launchers);
    }
    // The helper has begun to, and the program is still the one that goes.
    mac.roll();
    mac.meanwhile.set(Some(|mac| {
        *mac.release.borrow_mut() = format!("rollback {OLD} over {NEW}");
    }));
    let why = mac.back().unwrap_err().to_string();
    assert!(why.contains("a roll of tree is not finished"), "{why}");
    assert_eq!(mac.files(), launchers);
    taken_back(&mac);
    mac.back().unwrap();
    assert!(mac.files().iter().all(|text| text == "one"));
}

/// Have `act` happen after `writes` more files. False from [`unused`] once it did.
fn after(writes: usize, act: impl FnOnce() -> Result<()> + 'static) {
    crate::managed::MEANWHILE.set(Some((writes, Box::new(act))));
}
fn unused() -> bool {
    crate::managed::MEANWHILE.take().is_some()
}

/// Between any two files that the login gets.
#[test]
fn a_version_that_goes_during_the_writes_is_reported_and_stays_in_no_file() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        Replaced,
        Begun,
        ReplacedAndCut,
    }
    for case in [Case::Replaced, Case::Begun, Case::ReplacedAndCut] {
        for to_place in [true, false] {
            let mut writes = 0;
            loop {
                let mac = std::rc::Rc::new(Mac::new("tree"));
                mac.roll();
                if !to_place {
                    mac.go(Some(NEW)).unwrap();
                }
                let own = mac.clone();
                after(writes, move || {
                    match case {
                        Case::Begun => {
                            *own.release.borrow_mut() = format!("rollback {OLD} over {NEW}");
                        }
                        _ => own.replace("one", OLD),
                    }
                    ensure!(case != Case::ReplacedAndCut, "no write");
                    Ok(())
                });
                let end = if to_place {
                    mac.go(Some(NEW))
                } else {
                    mac.back()
                };
                if unused() {
                    end.unwrap();
                    break;
                }
                let at = format!("{case:?}, {to_place}, {writes}");
                assert!(end.is_err(), "{at}");
                let left = mac.files();
                assert!(
                    left.iter().all(|text| text != "two"),
                    "{at}: {left:?} {end:?}"
                );
                if !to_place {
                    assert!(mac.launched(), "{at}: {left:?}");
                }
                // Deploy ends its way back, and the same command goes on from there.
                mac.replace("one", OLD);
                if to_place {
                    mac.go(None).unwrap();
                    assert!(mac.launched(), "{at}");
                } else {
                    mac.back().unwrap();
                    assert!(mac.files().iter().all(|text| text == "one"), "{at}");
                }
                writes += 1;
            }
            assert!(writes > 3, "{case:?}, {to_place}: {writes}");
        }
    }
}

#[test]
fn a_mac_refuses_a_roll_under_way_a_cap_that_does_not_know_the_place_and_a_service() {
    let mac = Mac::new("roles");
    let before = mac.files();
    let refused = |part: &str| {
        let why = format!("{:#}", mac.go(None).unwrap_err());
        assert!(why.contains(part), "{part}: {why}");
        assert_eq!(mac.files(), before, "{part}");
    };
    *mac.release.borrow_mut() = format!("install {NEW} over {OLD}");
    refused("a roll of roles is not finished");
    *mac.release.borrow_mut() = format!("installed {OLD}");
    mac.confined.set(false);
    refused("does not let a confined turn");
    mac.confined.set(true);
    let mut host = mac.open();
    let why = switch(&mac.units(), &mut host, "bridge", None, &mac).unwrap_err();
    assert!(why.to_string().contains("Root moves the services"), "{why}");
    drop(host);
    mac.go(None).unwrap();
}
