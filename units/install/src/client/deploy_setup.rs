//! `install deploy-setup`: what switches deploy on (hgl-ai#7285). It makes the key that signs
//! deploy's orders, once, and prints the stage table of deploy and its agent from what is on
//! this host: root's directories of `install pairs`, the pairs in use, and what is staged.
//! `--units` and `--observe` say which units the agent rolls and which it only observes
//! (hgl-ai#7332). Without them both stay as they are staged.
use super::{Host, Role, Settings, digest, image, keep_secret, launch, platform, programs, secret};
use crate::{
    hub::{AGENT, APPLICATIONS, DEPLOY},
    pair,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::hub::{cred::Credential, is_host, is_id};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// In the base, outside what a confined turn reads.
const KEY: &str = "deploy/signer.cred";
const LOCK: &str = "deploy-agent.lock";
/// `sudo -n -- PATH reboot` is how the agent asks for a planned restart. Without a rule of
/// root's for just that, sudo refuses it.
const REBOOT: &str = "/usr/bin/systemctl";
/// In place of a list: no unit at all.
const NONE: &str = "none";

#[derive(Default)]
struct Given {
    repo: Option<String>,
    root: Option<PathBuf>,
    /// Root's directories, in place of [`pair::ROOT`].
    places: Option<PathBuf>,
    units: Option<Vec<String>>,
    observe: Option<Vec<String>>,
}

/// `A,B`, or `none`.
fn list(option: &str, value: &str) -> Result<Vec<String>> {
    if value == NONE {
        return Ok(vec![]);
    }
    let mut names: Vec<String> = vec![];
    for name in value.split(',') {
        ensure!(
            is_host(name),
            "{option} takes the names of units, as in A,B, or {NONE}. Other directories than {} \
             go with --places DIR",
            pair::ROOT
        );
        ensure!(
            !names.iter().any(|n| n == name),
            "{option} names {name} twice"
        );
        names.push(name.into());
    }
    Ok(names)
}

/// As [`list`] takes it.
fn shown<'a>(names: impl Iterator<Item = &'a String>) -> String {
    let names: Vec<_> = names.map(String::as_str).collect();
    if names.is_empty() {
        NONE.into()
    } else {
        names.join(",")
    }
}

impl Given {
    fn read(mut args: &[&str]) -> Result<Self> {
        let mut given = Self::default();
        while let [name, rest @ ..] = args {
            let [value, more @ ..] = rest else {
                anyhow::bail!("{name} needs a value, see help install");
            };
            ensure!(
                !value.is_empty() && !value.starts_with("--"),
                "{name} needs a value, see help install"
            );
            let before = match *name {
                "--repo" => given.repo.replace((*value).into()).is_some(),
                "--root" => given.root.replace(value.into()).is_some(),
                "--places" => given.places.replace(value.into()).is_some(),
                "--units" => given.units.replace(list(name, value)?).is_some(),
                "--observe" => given.observe.replace(list(name, value)?).is_some(),
                _ => anyhow::bail!("unknown argument {name}, see help install"),
            };
            ensure!(!before, "repeated {name}");
            args = more;
        }
        Ok(given)
    }
}

pub fn run(args: &[&str]) -> Result<()> {
    let given = Given::read(args)?;
    let host = Host::open()?;
    let table = render(
        &host,
        &host.checked()?,
        &super::identity("uname", "-n")?,
        &given,
    )?;
    report!("{}", table.trim_end());
    Ok(())
}

/// `[deploy]` as it is staged for `app`, without what stage itself sets.
fn staged(host: &Host, settings: &Settings, app: &str) -> Result<Option<toml::Table>> {
    if !settings.program.contains_key(app) {
        return Ok(None);
    }
    let mut file = launch::reader_settings(host, app)?;
    let Some(toml::Value::Table(mut table)) = file.remove(DEPLOY) else {
        anyhow::bail!("the staged {app} has no settings");
    };
    // `replace` would move the reader and leave behind what older versions need.
    let archive = host.base.join("manifests");
    ensure!(
        table
            .get("manifests")
            .is_none_or(|now| now.as_str() == archive.to_str()),
        "the staged {app} has a `manifests` set by hand. First stage its reviewed manifests \
         together with its program and without that setting, see step 4 of the install guide"
    );
    for key in launch::RESERVED {
        table.remove(key);
    }
    Ok(Some(table))
}

fn text<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str> {
    table.get(key).and_then(|v| v.as_str())
}

fn plain(path: &Path) -> Result<toml::Value> {
    Ok(path.to_str().context("a path is not UTF-8")?.into())
}

/// The units that root made a directory for, each this login's.
fn places(units: &Path, user: &str) -> Result<BTreeMap<String, PathBuf>> {
    let mut found = BTreeMap::new();
    let entries = fs::read_dir(units).with_context(|| {
        format!(
            "cannot read {}. Root makes it once: install pairs FILE",
            units.display()
        )
    })?;
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        // One that root's step has not finished.
        if name.starts_with('.') {
            continue;
        }
        let dir = units.join(&name);
        pair::known(&name).with_context(|| format!("unexpected {}", dir.display()))?;
        pair::profile(&dir, &name, user)?;
        found.insert(name, dir);
    }
    ensure!(
        found.contains_key(DEPLOY),
        "{} is not there. Root makes it once: install pairs FILE",
        units.join(DEPLOY).display()
    );
    Ok(found)
}

/// How the agent reaches one unit.
fn place(name: &str, dir: &Path) -> Result<toml::Table> {
    Ok(toml::Table::from_iter([
        ("helper".to_owned(), plain(&dir.join("hgl-ai-deploy"))?),
        ("stage".to_owned(), plain(&dir.join("stage"))?),
        ("binary".to_owned(), plain(&dir.join("bin").join(name))?),
        // The builder packs each program that Cargo made under this name.
        (
            "artifact".to_owned(),
            format!("artifacts/pack/bin/hgl-ai-{name}").into(),
        ),
        ("service".to_owned(), (name != pair::ALONE).into()),
    ]))
}

/// Whether every service of the unit is staged and runs as its pair, and no move is open. Of
/// deploy that is the agent too: `install pair` moves it only while it does not roll deploy.
fn paired(host: &Host, settings: &Settings, name: &str) -> bool {
    let apps = APPLICATIONS.iter().copied();
    let mut apps = apps.filter(|app| pair::unit_of(app) == name);
    apps.all(|app| settings.program.contains_key(app) && pair::moved(&host.home, app))
}

/// The program of `name` that really runs here: that of its pair, or the single one.
fn runs(
    host: &Host,
    settings: &Settings,
    places: &BTreeMap<String, PathBuf>,
    name: &str,
) -> Result<PathBuf> {
    let mut apps = APPLICATIONS.iter().filter(|app| pair::unit_of(app) == name);
    if apps.any(|app| pair::in_use(&host.home, app)) {
        ensure!(
            paired(host, settings, name),
            "{name} is between its single service and its pair, or its pair is down. First: \
             install pair {name}"
        );
        let dir = places
            .get(name)
            .with_context(|| format!("{name} runs as a pair without a directory of root's"))?;
        return Ok(dir.join("bin").join(name));
    }
    let program = (name != AGENT).then(|| settings.program_of(host, name));
    program
        .flatten()
        .with_context(|| format!("{name} has no program on this host that stage put here"))
}

/// Take the table `key` out of the settings of the agent.
fn part(local: &mut toml::Table, key: &str) -> Result<toml::Table> {
    match local.remove(key) {
        Some(toml::Value::Table(part)) => Ok(part),
        None => Ok(toml::Table::new()),
        _ => anyhow::bail!("the staged {AGENT} has invalid {key}"),
    }
}

/// The file of the signing key, its public half, and the text of a new one that is still to
/// be written. A key that is there stays.
fn signer(host: &Host, named: Option<&str>) -> Result<(PathBuf, String, Option<String>)> {
    let path = named.map_or_else(|| host.base.join(KEY), PathBuf::from);
    if let Err(e) = path.symlink_metadata()
        && e.kind() == std::io::ErrorKind::NotFound
    {
        ensure!(
            named.is_none(),
            "the staged signer {} is gone. Put it back from a backup",
            path.display()
        );
        let new = Credential::generate("signer")?;
        return Ok((path, new.public_key(), Some(new.render())));
    }
    let key = Credential::parse(&secret(&host.home, &path)?)
        .map_err(|_| anyhow::anyhow!("{} is no signing key", path.display()))?;
    Ok((path, key.public_key(), None))
}

fn allow(table: &mut toml::Table, key: &str) -> Result<()> {
    let keys = table
        .entry("keys")
        .or_insert_with(|| toml::Table::new().into());
    let keys = keys.as_table_mut().context("deploy setting keys")?;
    let install = keys
        .entry("install")
        .or_insert_with(|| toml::Value::Array(vec![]));
    let install = install
        .as_array_mut()
        .context("deploy setting keys.install")?;
    if !install.iter().any(|k| k.as_str() == Some(key)) {
        install.push(key.into());
    }
    Ok(())
}

fn render(host: &Host, settings: &Settings, machine: &str, given: &Given) -> Result<String> {
    ensure!(
        host.role == Role::Hub,
        "this is for the hub's host. For a Mac see \"The deploy agent of a Mac\" in the README"
    );
    host.whole(settings)?;
    let units = given.places.as_deref().unwrap_or(Path::new(pair::ROOT));
    ensure!(units.is_absolute(), "--places needs an absolute path");
    let places = places(units, &settings.user)?;
    let old = [
        staged(host, settings, DEPLOY)?,
        staged(host, settings, AGENT)?,
    ];
    let [mut service, mut agent] = old.clone().map(Option::unwrap_or_default);

    let known = old.iter().flatten().find_map(|t| text(t, "repo"));
    let repo = given.repo.as_deref().or(known);
    let repo = repo.context("name the repository whose landings deploy rolls: --repo NAME")?;
    ensure!(is_id(repo), "--repo is the name of a repository");

    let mut local = match agent.remove("agent") {
        Some(toml::Value::Table(local)) => local,
        None => toml::Table::new(),
        _ => anyhow::bail!("the staged {AGENT} has invalid settings"),
    };
    let (mut had, watched) = (part(&mut local, "units")?, part(&mut local, "observed")?);
    let mut notes = String::new();
    let mut rolled = toml::Table::new();
    let names = given.units.clone();
    for name in names.unwrap_or_else(|| had.keys().cloned().collect()) {
        let staged = had.remove(&name);
        let dir = places.get(&name).with_context(|| {
            let at = units.join(&name);
            match &staged {
                Some(_) => format!(
                    "the staged {AGENT} rolls {name}, and {} is not there",
                    at.display()
                ),
                None => format!(
                    "{} is not there. Root makes it once: install pairs FILE",
                    at.display()
                ),
            }
        })?;
        // The agent would roll a unit that is no pair yet, and `install pair` refuses one that
        // the agent has. One that it has already stays: its order can be under way.
        let entry = match staged {
            Some(entry) => entry,
            None => {
                let first = if name == DEPLOY && old.iter().any(Option::is_none) {
                    "stage the table without it, then "
                } else {
                    ""
                };
                ensure!(
                    paired(host, settings, &name),
                    "{name} is no pair yet, so the agent must not have it. First: \
                     {first}install pair {name}"
                );
                place(&name, dir)?.into()
            }
        };
        rolled.insert(name, entry);
    }
    if !had.is_empty() {
        notes += &format!(
            "# Taken out: {}. Stage this only while no order for it is under way: `flight` in \
             hgl-ai deploy status.\n",
            shown(had.keys())
        );
    }
    let mut observed = toml::Table::new();
    match &given.observe {
        Some(names) => {
            for name in names {
                let binary = plain(&runs(host, settings, &places, name)?)?;
                let program = toml::Table::from_iter([("binary".to_owned(), binary)]);
                observed.insert(name.clone(), program.into());
            }
        }
        None => observed = watched,
    }
    if let Some(name) = observed.keys().find(|name| rolled.contains_key(*name)) {
        anyhow::bail!(
            "{name} would be rolled and observed. Name both lists, with it in one alone: \
             --units A,B --observe C,D"
        );
    }
    for name in places.keys() {
        if rolled.contains_key(name) || observed.contains_key(name) {
            continue;
        }
        let mut all: Vec<_> = rolled.keys().cloned().collect();
        all.push(name.clone());
        let all = shown(all.iter());
        notes += &if paired(host, settings, name) {
            format!("# Left out: {name} is a pair. To have it rolled: --units {all}\n")
        } else {
            format!(
                "# Left out: {name} is no pair yet. For it: {}install pair {name}, and then \
                 --units {all}\n",
                if name == DEPLOY && old.iter().any(Option::is_none) {
                    "stage this table, then "
                } else {
                    ""
                }
            )
        };
    }
    local.insert("units".into(), rolled.into());
    if !observed.is_empty() {
        local.insert("observed".into(), observed.into());
    }
    for (key, value) in [
        ("platform", platform().into()),
        ("lock", plain(&host.base.join(LOCK))?),
        ("reboot", REBOOT.into()),
    ] {
        local.entry(key).or_insert(value);
    }
    agent.insert("agent".into(), local.into());

    // What is staged stays: deploy alone replaces the program of a pair.
    let mine = |app: &str| host.base.join("services/bin").join(app);
    let is_staged = |app: &&str| settings.program.contains_key(*app);
    let sibling = [DEPLOY, AGENT].into_iter().find(is_staged);
    let program = |app: &str| match sibling {
        Some(_) if is_staged(&app) => mine(app),
        Some(other) => mine(other),
        None => places[DEPLOY].join("bin").join(DEPLOY),
    };
    let own = host.commands().join("units").join(DEPLOY).join("unit.toml");
    let manifest = if is_staged(&DEPLOY) && own.exists() {
        own
    } else {
        let root = match &given.root {
            Some(root) => root.clone(),
            None => programs::package_root(&std::env::current_exe()?)?,
        };
        let path = root.join("units").join(DEPLOY).join("unit.toml");
        path.canonicalize().with_context(|| {
            format!(
                "{} is not there. Name the unpacked release: --root DIR",
                path.display()
            )
        })?
    };
    super::own_manifest(DEPLOY, &fs::read_to_string(&manifest)?)
        .with_context(|| manifest.display().to_string())?;
    let mut programs = toml::Table::new();
    for app in [DEPLOY, AGENT] {
        let path = program(app);
        let bytes = image(&path, Some(settings.limits.program_mib))
            .with_context(|| path.display().to_string())?;
        let mut table = toml::Table::from_iter([
            ("path".to_owned(), plain(&path)?),
            ("sha256".to_owned(), digest(&bytes).into()),
            ("manifest".to_owned(), plain(&manifest)?),
        ]);
        if is_staged(&app) {
            table.insert("replace".into(), true.into());
        }
        programs.insert(app.into(), table.into());
    }

    let (path, key, new) = signer(host, text(&service, "signer"))?;
    service.insert("signer".into(), plain(&path)?);
    for table in [&mut service, &mut agent] {
        table.insert("repo".into(), repo.into());
        allow(table, &key)?;
    }
    launch::check_deploy(&service)?;
    launch::agent_units(&agent, platform())?;
    for (app, table) in [(DEPLOY, service), (AGENT, agent)] {
        let program = programs[app].as_table_mut().expect("made above");
        program.insert("settings".into(), table.into());
    }
    let stage = toml::Table::from_iter([
        ("host".to_owned(), settings.host.clone().into()),
        ("machine".to_owned(), machine.into()),
        ("user".to_owned(), settings.user.clone().into()),
        ("endpoint".to_owned(), settings.endpoint.clone().into()),
        ("program".to_owned(), programs.into()),
    ]);
    let table = notes + &toml::to_string(&stage)?;
    // Last, so that a refusal leaves no key.
    if let Some(text) = new {
        keep_secret(&host.home, &path, &text, false)?;
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Stage;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};

    struct Place {
        _dir: OwnedDir,
        host: Host,
        settings: Settings,
        given: Given,
    }

    fn make(dir: &Path) {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .unwrap();
    }

    fn write(path: &Path, text: &str, mode: u32) {
        make(path.parent().unwrap());
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    impl Place {
        /// A hub's home, with root's directories of these units beside it.
        fn new(units: &[&str]) -> Self {
            let dir = OwnedDir::new("deploy-setup").unwrap();
            let top = dir.path().canonicalize().unwrap();
            let (home, root) = (top.join("home"), top.join("units"));
            for name in ["bin", "logins", "bridge", "nats", "services"] {
                make(&home.join(".local/share/hgl-v3").join(name));
            }
            for name in units {
                let dir = root.join(name);
                let at = dir.display();
                let profile =
                    format!("deploy_user svc\nbinary {at}/bin/{name}\nstage {at}/stage\n");
                write(&dir.join("profile"), &profile, 0o644);
                write(&dir.join("bin").join(name), "of root", 0o755);
            }
            let release = top.join("release");
            let manifest = format!("name='deploy'\njob='x'\nplatforms=['{}']\n", platform());
            write(&release.join("units/deploy/unit.toml"), &manifest, 0o644);
            let host = Host::open_at(home, false).unwrap();
            let mut settings = Settings::bootstrap("one", "svc", "nats://127.0.0.1:4222");
            for name in ["lander", "rules"] {
                settings.program.insert(name.into(), "x".into());
            }
            Self {
                _dir: dir,
                host,
                settings,
                given: Given {
                    repo: Some("demo".into()),
                    root: Some(release),
                    places: Some(root),
                    ..Given::default()
                },
            }
        }

        fn wants(&self, service: &str) -> PathBuf {
            let wants = ".config/systemd/user/default.target.wants";
            self.host.home.join(wants).join(service)
        }

        fn enable(&self, service: &str) {
            let link = self.wants(service);
            make(link.parent().unwrap());
            symlink("x", link).unwrap();
        }

        /// What `--units` and `--observe` say.
        fn choose(&mut self, units: &str, observe: &str) {
            self.given.units = Some(list("--units", units).unwrap());
            self.given.observe = Some(list("--observe", observe).unwrap());
        }

        /// A program that stage put at `path`, below the home.
        fn program(&mut self, path: &str) -> PathBuf {
            let at = self.host.home.join(path);
            write(&at, "single", 0o700);
            let pin = toml::from_str("sha='x'\nexecutable=true").unwrap();
            self.settings.files.insert(path.into(), pin);
            at
        }

        fn print(&self) -> Result<String> {
            render(&self.host, &self.settings, "machine", &self.given)
        }

        fn key(&self) -> PathBuf {
            self.host.base.join(KEY)
        }

        /// The program and settings of `app` as stage leaves them.
        fn staged(&mut self, app: &str, settings: &toml::Table) {
            let mut table = settings.clone();
            for key in launch::RESERVED {
                table.insert(key.into(), "by stage".into());
            }
            let archive = self.host.base.join("manifests");
            table.insert("manifests".into(), plain(&archive).unwrap());
            self.write_staged(app, table);
        }

        fn write_staged(&mut self, app: &str, table: toml::Table) {
            let file = toml::Table::from_iter([(DEPLOY.to_owned(), table.into())]);
            let services = self.host.base.join("services");
            let text = toml::to_string(&file).unwrap();
            write(&services.join(format!("{app}.toml")), &text, 0o600);
            write(&services.join("bin").join(app), "staged", 0o700);
            self.settings.program.insert(app.into(), "x".into());
        }
    }

    fn parsed(text: &str) -> Stage {
        toml::from_str(text).unwrap()
    }

    fn units(stage: &Stage) -> toml::Table {
        let agent = &stage.program[AGENT].settings["agent"];
        agent["units"].as_table().unwrap().clone()
    }

    #[test]
    fn the_key_is_made_once_and_only_its_public_half_is_printed() {
        let p = Place::new(&["deploy"]);
        let first = p.print().unwrap();
        let text = fs::read_to_string(p.key()).unwrap();
        let mode = |path: &Path| path.metadata().unwrap().mode() & 0o7777;
        assert_eq!(mode(&p.key()), 0o600);
        assert_eq!(mode(p.key().parent().unwrap()), 0o700);
        let seed = text.split("seed = \"").nth(1).unwrap();
        let seed = seed.split('"').next().unwrap();
        assert!(seed.starts_with("SU") && !first.contains(seed));
        let public = Credential::parse(&text).unwrap().public_key();

        assert_eq!(p.print().unwrap(), first);
        assert_eq!(fs::read_to_string(p.key()).unwrap(), text);
        let stage = parsed(&first);
        for app in [DEPLOY, AGENT] {
            let keys = stage.program[app].settings["keys"]["install"].as_array();
            assert_eq!(keys.unwrap(), &[public.as_str().into()]);
        }
        let named = text_of(&stage.program[DEPLOY].settings, "signer");
        assert_eq!(Path::new(&named), p.key());
        assert!(!stage.program[AGENT].settings.contains_key("signer"));

        // One that others can read is no secret any more, and nothing takes its place.
        fs::set_permissions(p.key(), fs::Permissions::from_mode(0o644)).unwrap();
        let why = format!("{:#}", p.print().unwrap_err());
        assert!(why.contains("mode is 0644"), "{why}");
        assert_eq!(fs::read_to_string(p.key()).unwrap(), text);
    }

    fn text_of(table: &toml::Table, key: &str) -> String {
        text(table, key).unwrap().to_owned()
    }

    #[test]
    fn the_agent_gets_the_pairs_that_are_named_and_no_other_unit() {
        let mut p = Place::new(&["deploy", "lander", "rules"]);
        p.enable("hgl-v3-lander-b.service");
        assert!(units(&parsed(&p.print().unwrap())).is_empty());
        p.choose("lander", "none");
        // In the middle of its move.
        p.enable("hgl-v3-rules-a.service");
        p.enable("hgl-v3-rules.service");
        let text = p.print().unwrap();
        let stage = parsed(&text);
        assert_eq!((stage.host.as_str(), stage.user.as_str()), ("one", "svc"));
        let root = p.given.places.as_ref().unwrap();
        for app in [DEPLOY, AGENT] {
            let program = &stage.program[app];
            assert_eq!(program.path, root.join("deploy/bin/deploy"));
            assert_eq!(program.sha256, digest(b"of root"));
            assert!(!program.replace);
        }
        let units = units(&stage);
        assert_eq!(units.keys().collect::<Vec<_>>(), ["lander"]);
        let lander = units["lander"].as_table().unwrap();
        for (key, below) in [
            ("helper", "lander/hgl-ai-deploy"),
            ("stage", "lander/stage"),
            ("binary", "lander/bin/lander"),
        ] {
            assert_eq!(Path::new(&text_of(lander, key)), root.join(below));
        }
        assert_eq!(
            text_of(lander, "artifact"),
            "artifacts/pack/bin/hgl-ai-lander"
        );
        assert_eq!(lander["service"].as_bool(), Some(true));
        for note in [
            "# Left out: rules is no pair yet. For it: install pair rules, and then --units lander,rules",
            "# Left out: deploy is no pair yet. For it: stage this table, then install pair deploy,",
        ] {
            assert!(text.contains(note), "{text}");
        }
        for (units, part) in [
            ("lander,rules", "First: install pair rules"),
            (
                "deploy,lander",
                "stage the table without it, then install pair",
            ),
            ("lander,usage", "install pairs FILE"),
        ] {
            p.choose(units, "none");
            let why = p.print().unwrap_err().to_string();
            assert!(why.contains(part), "{why}");
        }

        fs::remove_file(p.wants("hgl-v3-rules.service")).unwrap();
        p.choose("lander", "none");
        let text = p.print().unwrap();
        let note = "# Left out: rules is a pair. To have it rolled: --units lander,rules";
        assert!(text.contains(note), "{text}");
        p.choose("rules,lander", "none");
        let after = self::units(&parsed(&p.print().unwrap()));
        assert_eq!(after.keys().collect::<Vec<_>>(), ["lander", "rules"]);
    }

    #[test]
    fn what_is_staged_stays_and_deploy_itself_comes_once_it_has_its_helper() {
        let mut p = Place::new(&["deploy", "lander"]);
        p.enable("hgl-v3-lander-a.service");
        p.choose("lander", "none");
        let first = parsed(&p.print().unwrap());
        let mut service = first.program[DEPLOY].settings.clone();
        let other = Credential::generate("signer").unwrap().public_key();
        let restart = Credential::generate("signer").unwrap().public_key();
        let keys = service["keys"].as_table_mut().unwrap();
        keys["install"]
            .as_array_mut()
            .unwrap()
            .insert(0, other.clone().into());
        keys.insert(
            "restart".into(),
            toml::Value::Array(vec![restart.clone().into()]),
        );
        let mut agent = first.program[AGENT].settings.clone();
        agent["agent"]["lock"] = "/by/hand.lock".into();
        agent["agent"]["units"]["lander"]["artifact"] = "by/hand".into();
        p.staged(DEPLOY, &service);
        p.staged(AGENT, &agent);
        p.enable("hgl-v3-deploy-a.service");
        p.enable("hgl-v3-deploy-agent-a.service");
        // Its pair is down for now. An order for it can be open.
        fs::remove_file(p.wants("hgl-v3-lander-a.service")).unwrap();
        p.given.repo = None;
        p.choose("deploy,lander", "none");

        let text = p.print().unwrap();
        assert!(!text.contains("# "), "{text}");
        let next = parsed(&text);
        for app in [DEPLOY, AGENT] {
            let program = &next.program[app];
            assert!(program.replace);
            assert_eq!(program.path, p.host.base.join("services/bin").join(app));
            assert_eq!(program.sha256, digest(b"staged"));
        }
        assert_eq!(next.program[DEPLOY].settings, service);
        let mut now = next.program[AGENT].settings.clone();
        let units = now["agent"]["units"].as_table_mut().unwrap();
        let own = units.remove("deploy").unwrap();
        assert_eq!(own["service"].as_bool(), Some(false));
        assert_eq!(now, agent);

        // A unit of the agent without its directory, and a signer that is gone.
        let root = p.given.places.clone().unwrap();
        fs::rename(root.join("lander"), root.join(".lander")).unwrap();
        let why = p.print().unwrap_err().to_string();
        assert!(why.contains("rolls lander"), "{why}");
        fs::rename(root.join(".lander"), root.join("lander")).unwrap();
        fs::remove_file(p.key()).unwrap();
        let why = p.print().unwrap_err().to_string();
        assert!(why.contains("is gone"), "{why}");
        assert!(!p.key().exists());
    }

    #[test]
    fn deploy_is_no_unit_of_an_agent_that_has_not_moved() {
        let mut p = Place::new(&["deploy"]);
        let first = parsed(&p.print().unwrap());
        p.staged(DEPLOY, &first.program[DEPLOY].settings);
        p.enable("hgl-v3-deploy-a.service");
        let left_out = |p: &Place, note: &str| {
            let text = p.print().unwrap();
            assert!(units(&parsed(&text)).is_empty(), "{text}");
            assert!(text.contains(note), "{text}");
        };
        left_out(&p, "stage this table, then install pair deploy,");
        p.staged(AGENT, &first.program[AGENT].settings);
        left_out(&p, "For it: install pair deploy,");
        p.enable("hgl-v3-deploy-agent-a.service");
        p.choose("deploy", "none");
        assert!(units(&parsed(&p.print().unwrap())).contains_key(DEPLOY));
    }

    fn observed(stage: &Stage) -> BTreeMap<String, PathBuf> {
        let agent = &stage.program[AGENT].settings["agent"];
        let units = agent.get("observed").and_then(|v| v.as_table());
        let binary = |(name, unit): (&String, &toml::Value)| {
            let unit = unit.as_table().unwrap();
            (name.clone(), text_of(unit, "binary").into())
        };
        units.into_iter().flatten().map(binary).collect()
    }

    #[test]
    fn an_observed_unit_has_the_program_that_runs() {
        let mut p = Place::new(&["deploy", "lander", "rules"]);
        let commands = ".local/bin/v3";
        let services = ".local/share/hgl-v3/services/bin";
        // The launcher of roles and the copy that a pair had before its move do not count.
        p.program(".local/share/hgl-v3/bin/roles");
        p.program(&format!("{services}/lander"));
        p.enable("hgl-v3-lander-b.service");
        let place = p.given.places.clone().unwrap();
        let mut wanted = BTreeMap::from([("lander".to_owned(), place.join("lander/bin/lander"))]);
        for (name, path) in [
            ("rules", format!("{services}/rules")),
            ("roles", format!("{services}/roles")),
            (
                "checks",
                format!("{commands}/units/checks/bin/hgl-ai-checks"),
            ),
            // Behind its script for shared places.
            ("tree", format!("{commands}/units/tree/bin/tree")),
            ("seat-claude", format!("{commands}/bin/seat-claude")),
            ("cli", format!("{commands}/bin/hgl-ai")),
        ] {
            wanted.insert(name.into(), p.program(&path));
        }
        p.program(&format!("{commands}/units/tree/bin/hgl-ai-tree"));
        p.program(&format!("{commands}/units/cli/bin/hgl-ai-cli"));
        p.choose("none", &shown(wanted.keys()));
        assert_eq!(observed(&parsed(&p.print().unwrap())), wanted);

        // In the middle of its move, not here, and no unit.
        p.enable("hgl-v3-rules-a.service");
        p.enable("hgl-v3-rules.service");
        for (name, part) in [
            ("rules", "First: install pair rules"),
            ("usage", "usage has no program"),
            (AGENT, "has no program"),
        ] {
            p.choose("none", name);
            let why = p.print().unwrap_err().to_string();
            assert!(why.contains(part), "{why}");
        }
    }

    #[test]
    fn a_second_run_changes_nothing_and_a_unit_goes_in_and_out() {
        let mut p = Place::new(&["deploy", "lander", "rules"]);
        p.enable("hgl-v3-lander-a.service");
        p.enable("hgl-v3-rules-a.service");
        p.program(".local/share/hgl-v3/services/bin/roles");
        let stage = |p: &mut Place| {
            let next = parsed(&p.print().unwrap());
            for app in [DEPLOY, AGENT] {
                p.staged(app, &next.program[app].settings);
            }
        };
        p.choose("lander", "roles,rules");
        stage(&mut p);
        // With the options, and without them.
        let table = p.print().unwrap();
        (p.given.units, p.given.observe, p.given.repo) = (None, None, None);
        assert_eq!(p.print().unwrap(), table);
        stage(&mut p);
        assert_eq!(p.print().unwrap(), table);
        let now = parsed(&table);
        assert_eq!(units(&now).keys().collect::<Vec<_>>(), ["lander"]);
        assert_eq!(
            observed(&now).keys().collect::<Vec<_>>(),
            ["roles", "rules"]
        );

        // In neither list twice, also where one list is not given.
        p.given.units = Some(vec!["lander".into(), "rules".into()]);
        let why = p.print().unwrap_err().to_string();
        assert!(why.contains("rules would be rolled and observed"), "{why}");
        p.choose("lander,rules", "roles");
        stage(&mut p);
        let both = parsed(&p.print().unwrap());
        assert_eq!(units(&both).keys().collect::<Vec<_>>(), ["lander", "rules"]);

        // The way back.
        p.choose("lander", "roles,rules");
        let back = p.print().unwrap();
        assert!(
            back.contains("# Taken out: rules. Stage this only"),
            "{back}"
        );
        stage(&mut p);
        assert_eq!(p.print().unwrap(), table);
        p.choose("none", "none");
        let none = parsed(&p.print().unwrap());
        assert!(units(&none).is_empty() && observed(&none).is_empty());
    }

    #[test]
    fn a_reader_of_another_archive_is_not_moved() {
        for app in [DEPLOY, AGENT] {
            let mut p = Place::new(&["deploy"]);
            let mut table = parsed(&p.print().unwrap()).program[app].settings.clone();
            // One from before the archive has no such setting, and moves.
            p.write_staged(app, table.clone());
            p.print().unwrap();
            table.insert("manifests".into(), "/elsewhere".into());
            p.write_staged(app, table);
            let why = p.print().unwrap_err().to_string();
            assert!(why.contains(app) && why.contains("set by hand"), "{why}");
        }
    }

    #[test]
    fn doctor_wants_the_archive_directory_and_no_file_in_it() {
        let mut p = Place::new(&["deploy"]);
        let archive = p.host.base.join("manifests");
        p.host.check_manifests(&p.settings).unwrap();
        let table = parsed(&p.print().unwrap()).program[AGENT].settings.clone();
        p.staged(AGENT, &table);
        let why = p.host.check_manifests(&p.settings).unwrap_err().to_string();
        assert!(
            why.contains("directory of deploy-agent is missing"),
            "{why}"
        );
        make(&archive);
        p.host.check_manifests(&p.settings).unwrap();
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(p.host.check_manifests(&p.settings).is_err());
    }

    #[test]
    fn a_refusal_makes_no_key() {
        let refused = |p: &Place, part: &str| {
            let why = format!("{:#}", p.print().unwrap_err());
            assert!(why.contains(part), "{part}: {why}");
            assert!(!p.key().exists());
        };
        refused(&Place::new(&["lander"]), "install pairs FILE");
        let mut p = Place::new(&["deploy"]);
        p.given.repo = None;
        refused(&p, "--repo NAME");
        let mut p = Place::new(&["deploy"]);
        p.given.root = Some("/nowhere".into());
        refused(&p, "--root DIR");
        let mut p = Place::new(&["deploy"]);
        p.settings.user = "another".into();
        refused(&p, "another login");

        // As late as a refusal can come: the settings of an agent staged for another platform.
        let mut p = Place::new(&["deploy"]);
        let mut agent = parsed(&p.print().unwrap()).program[AGENT].settings.clone();
        fs::remove_file(p.key()).unwrap();
        agent["agent"]["platform"] = "linux-riscv".into();
        p.staged(AGENT, &agent);
        refused(&p, "agent platform is not");

        for (args, part) in [
            (&["--repo"][..], "needs a value"),
            (&["--repo", "--root"], "needs a value"),
            (&["--repo", "a", "--repo", "b"], "repeated --repo"),
            (&["--force", "a"], "unknown argument"),
            (&["--units", "a", "--units", "b"], "repeated --units"),
            (&["--units", "a,b,a"], "names a twice"),
            (&["--observe", "a,"], "names of units"),
            (&["--units", "/opt/units"], "--places DIR"),
        ] {
            let why = Given::read(args).err().unwrap().to_string();
            assert!(why.contains(part), "{why}");
        }
    }
}
