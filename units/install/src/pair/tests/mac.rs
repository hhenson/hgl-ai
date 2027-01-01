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
}

impl Io for Mac {
    fn control(&self, args: &[&str], _: Option<Duration>) -> Result<String> {
        panic!("a Mac has no systemd: {args:?}")
    }
    /// The login has the right to no other word that is used here.
    fn helper(&self, _: &Unit, verb: &str) -> Result<String> {
        assert_eq!(verb, "status");
        Ok(format!("{}\nprevious none\n", self.release.borrow()))
    }
    fn health(&self, _: &Host, program: &Path) -> Result<Output> {
        assert_eq!(program, self.place());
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
    fn roll(&self) {
        put(self.place(), "two");
        *self.release.borrow_mut() = format!("installed {NEW}");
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
