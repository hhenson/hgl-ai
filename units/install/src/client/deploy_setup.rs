//! `install deploy-setup`: what switches deploy on (hgl-ai#7285). It makes the key that signs
//! deploy's orders, once, and prints the stage table of deploy and its agent from what is on
//! this host: root's directories of `install pairs`, the pairs in use, and what is staged.
//! `--units` and `--observe` say which units the agent rolls and which it only observes
//! (hgl-ai#7332). Without them both stay as they are staged.
//!
//! A Mac has the agent alone, and it is staged before root makes those directories
//! (hgl-ai#7306). So its table comes from the staged services of both homes, and the public
//! half of the key from the hub's host. There `--units` names the commands of the seat home that
//! the agent rolls too (hgl-ai#7292).
use super::{
    Host, Role, Settings, digest, image, keep_secret, launch, mac, platform, programs, secret,
};
use crate::{
    hub::{AGENT, APPLICATIONS, DEPLOY, agent_on},
    mac_pairs, pair,
    requests::WORKERS,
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
pub(super) struct Given {
    repo: Option<String>,
    root: Option<PathBuf>,
    /// Root's directories, in place of [`pair::ROOT`].
    places: Option<PathBuf>,
    units: Option<Vec<String>>,
    observe: Option<Vec<String>>,
    /// On a Mac: the public half of the key that signs deploy's orders.
    key: Option<String>,
    /// On a Mac: what `install mac-pairs --build` printed in the build home.
    build: Option<PathBuf>,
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
            "{option} takes the names of units, as in A,B, or {NONE}"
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
    pub(super) fn read(mut args: &[&str]) -> Result<Self> {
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
                // The form from before the lists, for the same directories.
                "--units" if value.starts_with('/') => given.places.replace(value.into()).is_some(),
                "--units" => given.units.replace(list(name, value)?).is_some(),
                "--observe" => given.observe.replace(list(name, value)?).is_some(),
                "--key" => given.key.replace((*value).into()).is_some(),
                "--build" => given.build.replace(value.into()).is_some(),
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
        ("service".to_owned(), pair::slotted(name).into()),
    ]))
}

/// Whether deploy can roll the unit from here on.
fn ready(host: &Host, settings: &Settings, name: &str, dir: &Path) -> Result<bool> {
    if pair::COMMANDS.contains(&name) {
        return pair::in_place(host, settings, name, &dir.join("bin").join(name));
    }
    Ok(paired(host, settings, name))
}

fn not_ready(name: &str) -> &'static str {
    if pair::COMMANDS.contains(&name) {
        "does not run from its place"
    } else {
        "is no pair"
    }
}

/// Whether every service of the unit is staged and runs as its pair, and no move is open. Of
/// deploy that is the agent too: `install pair` moves it only while it does not roll deploy.
fn paired(host: &Host, settings: &Settings, name: &str) -> bool {
    let apps = APPLICATIONS.iter().copied();
    let mut apps = apps.filter(|app| pair::unit_of(app) == name);
    apps.all(|app| settings.program.contains_key(app) && pair::moved(&host.home, app))
}

/// The program of `name` that really runs here: that of its pair or in its place, or the one
/// that stage put here.
fn runs(host: &Host, settings: &Settings, name: &str) -> Result<PathBuf> {
    // A launcher stays the same file over a roll, and the agent would not look again.
    if let Some(file) = pair::launcher(host, settings, name)? {
        // They say so, whatever directories this run was given.
        return pair::launched(host, settings, name)?.with_context(|| {
            format!(
                "{} is a launcher, and not every file of {name} here starts the same program: its \
                 move is not over. First: install pair {name}",
                file.display()
            )
        });
    }
    let mut apps = APPLICATIONS.iter().filter(|app| pair::unit_of(app) == name);
    if let Some(app) = apps.find(|app| pair::in_use(&host.home, app)) {
        ensure!(
            paired(host, settings, name),
            "{name} is between its single service and its pair, or its pair is down. First: \
             install pair {name}"
        );
        // Its service says so, whatever directories this run was given.
        return launch::pair_program(host, app);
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
        _ => anyhow::bail!("the staged agent of deploy has invalid {key}"),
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

/// The repository that is named, or else the staged one.
fn repo<'a>(given: &'a Given, known: Option<&'a str>) -> Result<&'a str> {
    let repo = given.repo.as_deref().or(known);
    let repo = repo.context("name the repository whose landings deploy rolls: --repo NAME")?;
    ensure!(is_id(repo), "--repo is the name of a repository");
    Ok(repo)
}

/// The host's part of the agent's settings, and in it the units that it rolls. Both are taken out.
fn take_units(agent: &mut toml::Table) -> Result<(toml::Table, toml::Table)> {
    let mut local = match agent.remove("agent") {
        Some(toml::Value::Table(local)) => local,
        None => toml::Table::new(),
        _ => anyhow::bail!("the staged agent of deploy has invalid settings"),
    };
    let rolled = part(&mut local, "units")?;
    Ok((local, rolled))
}

/// Put the units back into the host's part. One that the agent rolls is no longer one that it
/// only observes, or its health fails.
fn put_units(local: &mut toml::Table, rolled: toml::Table) {
    if let Some(toml::Value::Table(observed)) = local.get_mut("observed") {
        observed.retain(|name, _| !rolled.contains_key(name));
    }
    local.insert("units".into(), rolled.into());
}

/// A file of deploy in the unpacked release.
fn released(given: &Given, name: &str) -> Result<PathBuf> {
    let root = match &given.root {
        Some(root) => root.clone(),
        None => programs::package_root(&std::env::current_exe()?)?,
    };
    let path = root.join("units").join(DEPLOY).join(name);
    path.canonicalize().with_context(|| {
        format!(
            "{} is not there. Name the unpacked release: --root DIR",
            path.display()
        )
    })
}

fn own_manifest(path: &Path) -> Result<()> {
    super::own_manifest(DEPLOY, &fs::read_to_string(path)?)
        .with_context(|| path.display().to_string())
}

/// The program of deploy as stage takes it.
fn program(settings: &Settings, path: &Path, manifest: &Path, staged: bool) -> Result<toml::Table> {
    let bytes = image(path, Some(settings.limits.program_mib))
        .with_context(|| path.display().to_string())?;
    let mut table = toml::Table::from_iter([
        ("path".to_owned(), plain(path)?),
        ("sha256".to_owned(), digest(&bytes).into()),
        ("manifest".to_owned(), plain(manifest)?),
    ]);
    if staged {
        table.insert("replace".into(), true.into());
    }
    Ok(table)
}

fn stage_table(settings: &Settings, machine: &str, programs: toml::Table) -> Result<String> {
    let stage = toml::Table::from_iter([
        ("host".to_owned(), settings.host.clone().into()),
        ("machine".to_owned(), machine.into()),
        ("user".to_owned(), settings.user.clone().into()),
        ("endpoint".to_owned(), settings.endpoint.clone().into()),
        ("program".to_owned(), programs.into()),
    ]);
    Ok(toml::to_string(&stage)?)
}

pub(super) fn render(
    host: &Host,
    settings: &Settings,
    machine: &str,
    given: &Given,
) -> Result<String> {
    match host.role {
        Role::Hub => render_hub(host, settings, machine, given),
        Role::Seat => render_mac(host, settings, machine, given),
        Role::Build | Role::Single => anyhow::bail!(
            "deploy's agent runs on the hub's host and in the seat home of a Mac, not in this home"
        ),
    }
}

/// Put the commands that `--units` names into what the agent of a Mac rolls, and no others. Without
/// it they stay as they are staged. What is staged and left out is said.
fn mac_commands(
    host: &Host,
    settings: &Settings,
    given: &Given,
    units: &Path,
    handed_over: bool,
    rolled: &mut toml::Table,
) -> Result<String> {
    let is_command = |name: &str| pair::COMMANDS.contains(&name);
    let is_staged = |name: &str| !settings.copies(host, name).is_empty();
    if let Some(named) = &given.units {
        for name in named {
            ensure!(
                is_command(name),
                "--units names the commands that deploy rolls on a Mac, and {name} is none of {}. \
                 Its services come from what is staged",
                pair::COMMANDS.join(", ")
            );
            ensure!(is_staged(name), "{name} is not staged in this home");
        }
        let had = rolled.keys().filter(|name| is_command(name));
        let had: std::collections::BTreeSet<_> = had.cloned().collect();
        ensure!(
            !handed_over || had == named.iter().cloned().collect(),
            "root's step was for the commands {}. For others go back first (install mac-pairs, back)",
            shown(had.iter())
        );
        rolled.retain(|name, _| !is_command(name) || named.iter().any(|n| n == name));
        for name in named {
            if !rolled.contains_key(name) {
                rolled.insert(name.clone(), place(name, &units.join(name))?.into());
            }
        }
    }
    let left = pair::COMMANDS.into_iter();
    let left = left.filter(|name| is_staged(name) && !rolled.contains_key(*name));
    let left: Vec<_> = left.map(String::from).collect();
    if left.is_empty() {
        return Ok(String::new());
    }
    let back = if handed_over {
        "go back first (install mac-pairs, back), then "
    } else {
        ""
    };
    Ok(format!(
        "# Left out: the commands {}. To have some rolled, {back}name all of those: --units A,B\n",
        shown(left.iter())
    ))
}

/// The agent of a Mac. Its home has no signer and makes no key.
fn render_mac(host: &Host, settings: &Settings, machine: &str, given: &Given) -> Result<String> {
    ensure!(
        given.places.is_none() && given.observe.is_none(),
        "--observe and --places are for the hub's host. On a Mac the units are beside the home"
    );
    host.whole(settings)?;
    let units = mac::units(&host.home)?;
    let old = staged(host, settings, DEPLOY)?;
    let is_staged = old.is_some();
    let mut agent = old.unwrap_or_default();
    let repo = repo(given, text(&agent, "repo"))?.to_owned();
    let (mut local, mut rolled) = take_units(&mut agent)?;

    let mut known = vec![];
    if settings.program.contains_key("bridge") {
        known.push("bridge".to_owned());
    }
    if let Some(file) = &given.build {
        let part = fs::read_to_string(file).with_context(|| file.display().to_string())?;
        known.extend(
            mac_pairs::staged_workers(host, settings, &part)
                .with_context(|| file.display().to_string())?,
        );
    }
    // Root's step made the helpers and rights of just the units that the agent had then.
    let handed_over = mac::handed_over(host, DEPLOY)?;
    let mut notes = String::new();
    for name in mac_pairs::SERVICES {
        if rolled.contains_key(name) {
            continue;
        }
        let is_known = known.iter().any(|k| k == name);
        if is_known && !handed_over {
            rolled.insert(name.into(), place(name, &units.join(name))?.into());
            continue;
        }
        let worker = WORKERS.contains(&name);
        let why = match (is_known, worker) {
            (true, _) => "root's step was without it",
            (false, true) => "not known to be staged in the build home",
            (false, false) => "not staged in this home",
        };
        let back = if handed_over {
            "go back first (install mac-pairs, back), then "
        } else {
            ""
        };
        let stage = match (is_known, worker) {
            (true, _) => "",
            (false, true) => "stage it there and ",
            (false, false) => "stage it and ",
        };
        let build = if worker {
            " with --build FILE, what install mac-pairs --build prints in the build home"
        } else {
            ""
        };
        notes += &format!(
            "# Left out: {name}, {why}. To have it rolled, {back}{stage}run this again{build}.\n"
        );
    }
    notes += &mac_commands(host, settings, given, &units, handed_over, &mut rolled)?;
    if !handed_over && !rolled.contains_key(DEPLOY) {
        rolled.insert(DEPLOY.into(), place(DEPLOY, &units.join(DEPLOY))?.into());
    }
    put_units(&mut local, rolled);
    for (key, value) in [
        ("platform", platform().into()),
        ("lock", plain(&host.base.join(LOCK))?),
    ] {
        local.entry(key).or_insert(value);
    }
    // Root's step and its sudo rule are for this helper alone, so another one is put right.
    let reboot = mac_pairs::reboot_helper(units.to_str().context("a path is not UTF-8")?);
    if let Some(old) = local.insert("reboot".into(), reboot.clone().into())
        && old.as_str() != Some(&reboot)
    {
        notes += &format!(
            "# Changed: agent.reboot was {:?}. Root's step allows its own helper alone.\n",
            old.as_str().unwrap_or_default()
        );
    }
    agent.insert("agent".into(), local.into());
    agent.insert("repo".into(), repo.into());
    if let Some(key) = &given.key {
        allow(&mut agent, key)?;
    }
    ensure!(
        agent.contains_key("keys"),
        "name the public half of the key that signs deploy's orders: --key KEY. On the hub's \
         host install deploy-setup prints it, as keys.install"
    );
    launch::agent_units(&agent, platform())?;
    let whole = toml::Table::from_iter([(DEPLOY.to_owned(), agent.clone().into())]);
    // Root's step refuses other places than its own.
    mac_pairs::places(host, &whole)?;

    // Stage keeps no manifest of the agent, so it is the release's each time.
    let manifest = released(given, "unit.toml")?;
    own_manifest(&manifest)?;
    let path = if is_staged {
        host.base.join("services/bin").join(DEPLOY)
    } else {
        released(given, "bin/hgl-ai-deploy")?
    };
    let mut table = program(settings, &path, &manifest, is_staged)?;
    table.insert("settings".into(), agent.into());
    let programs = toml::Table::from_iter([(agent_on(&settings.host), table.into())]);
    Ok(notes + &stage_table(settings, machine, programs)?)
}

fn render_hub(host: &Host, settings: &Settings, machine: &str, given: &Given) -> Result<String> {
    ensure!(
        given.key.is_none() && given.build.is_none(),
        "--key and --build are for a Mac"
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
    let repo = repo(given, known)?.to_owned();

    let (mut local, mut had) = take_units(&mut agent)?;
    let watched = part(&mut local, "observed")?;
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
                    ready(host, settings, &name, dir)?,
                    "{name} {} yet, so the agent must not have it. First: \
                     {first}install pair {name}",
                    not_ready(&name)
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
                let binary = plain(&runs(host, settings, name)?)?;
                let program = toml::Table::from_iter([("binary".to_owned(), binary)]);
                observed.insert(name.clone(), program.into());
            }
        }
        None => observed = watched,
    }
    // One that `--units` alone names is taken out of what the agent observes.
    if given.observe.is_some()
        && let Some(name) = observed.keys().find(|name| rolled.contains_key(*name))
    {
        anyhow::bail!(
            "{name} would be rolled and observed. Name both lists, with it in one alone: \
             --units A,B --observe C,D"
        );
    }
    for (name, dir) in &places {
        if rolled.contains_key(name) || observed.contains_key(name) {
            continue;
        }
        let mut all: Vec<_> = rolled.keys().cloned().collect();
        all.push(name.clone());
        let all = shown(all.iter());
        notes += &if ready(host, settings, name, dir)? {
            format!("# Left out: {name} is ready for deploy. To have it rolled: --units {all}\n")
        } else {
            let first = if name == DEPLOY && old.iter().any(Option::is_none) {
                "stage this table, then "
            } else {
                ""
            };
            format!(
                "# Left out: {name} {} yet. For it: {first}install pair {name}, and then --units {all}\n",
                not_ready(name)
            )
        };
    }
    observed.retain(|name, _| !rolled.contains_key(name));
    if !observed.is_empty() {
        local.insert("observed".into(), observed.into());
    }
    put_units(&mut local, rolled);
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
    let path_of = |app: &str| match sibling {
        Some(_) if is_staged(&app) => mine(app),
        Some(other) => mine(other),
        None => places[DEPLOY].join("bin").join(DEPLOY),
    };
    let own = host.commands().join("units").join(DEPLOY).join("unit.toml");
    let manifest = if is_staged(&DEPLOY) && own.exists() {
        own
    } else {
        released(given, "unit.toml")?
    };
    own_manifest(&manifest)?;
    let mut programs = toml::Table::new();
    for app in [DEPLOY, AGENT] {
        let table = program(settings, &path_of(app), &manifest, is_staged(&app))?;
        programs.insert(app.into(), table.into());
    }

    let (path, key, new) = signer(host, text(&service, "signer"))?;
    service.insert("signer".into(), plain(&path)?);
    for table in [&mut service, &mut agent] {
        table.insert("repo".into(), repo.clone().into());
        allow(table, &key)?;
    }
    launch::check_deploy(&service)?;
    launch::agent_units(&agent, platform())?;
    for (app, table) in [(DEPLOY, service), (AGENT, agent)] {
        let program = programs[app].as_table_mut().expect("made above");
        program.insert("settings".into(), table.into());
    }
    let table = notes + &stage_table(settings, machine, programs)?;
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

        /// The service as `install pair` writes it.
        fn service(&self, name: &str, program: &Path) {
            let at = self.host.home.join(".config/systemd/user").join(name);
            let text = format!("[Service]\nExecStart={}\n", program.display());
            write(&at, &text, 0o600);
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
        let note = "# Left out: rules is ready for deploy. To have it rolled: --units lander,rules";
        assert!(text.contains(note), "{text}");
        p.choose("rules,lander", "none");
        let after = self::units(&parsed(&p.print().unwrap()));
        assert_eq!(after.keys().collect::<Vec<_>>(), ["lander", "rules"]);
    }

    /// hgl-ai#7287
    #[test]
    fn a_unit_without_a_service_is_the_agents_once_it_runs_from_its_place() {
        let mut p = Place::new(&["deploy", "tree"]);
        write(
            &p.host.base.join("nats/nats.conf"),
            "http: \"127.0.0.1:1\"\n",
            0o600,
        );
        p.host.user = || Ok("svc".into());
        let settings = Settings::bootstrap("one", "svc", "nats://127.0.0.1:4222");
        p.host.save(&settings).unwrap();
        let staged = p.host.home.join("tree");
        write(&staged, "program", 0o700);
        p.host.stage_command("tree", &staged).unwrap();
        let left_out = |p: &mut Place, why: &str| {
            p.settings = p.host.settings().unwrap();
            let text = p.print().unwrap();
            assert!(units(&parsed(&text)).is_empty(), "{why}: {text}");
            let note =
                "# Left out: tree does not run from its place yet. For it: install pair tree,";
            assert!(text.contains(note), "{why}: {text}");
            p.choose("tree", "none");
            let refused = p.print().unwrap_err().to_string();
            let part = "tree does not run from its place yet, so the agent must not";
            assert!(refused.contains(part), "{why}: {refused}");
            (p.given.units, p.given.observe) = (None, None);
        };
        left_out(&mut p, "a program");

        let copies = p.settings.copies(&p.host, "tree");
        assert!(copies.len() > 1);
        let root = p.given.places.clone().unwrap();
        let launcher = |root: &Path| {
            let program = root.join("tree/bin/tree");
            let program = crate::sys::shell_quote(program.to_str().unwrap());
            format!("#!/bin/sh\n# Written by hgl-ai install pair\nset -eu\nexec {program} \"$@\"\n")
        };
        let head = "#!/bin/sh\n# Written by hgl-ai install pair\n";
        p.host.put_launchers(&copies, head).unwrap();
        left_out(&mut p, "a launcher of nothing");
        let unsettled = |p: &mut Place| {
            p.choose("none", "tree");
            let why = p.print().unwrap_err().to_string();
            assert!(why.contains("its move is not over"), "{why}");
            (p.given.units, p.given.observe) = (None, None);
        };
        unsettled(&mut p);
        // The agent would roll these places, and each call would start the one in others.
        let elsewhere = p.host.home.join("root's own");
        p.host
            .put_launchers(&copies, &launcher(&elsewhere))
            .unwrap();
        left_out(&mut p, "a launcher of another place");
        // To observe it, what its launchers start counts, and not the directories of this run.
        p.choose("none", "tree");
        let program = observed(&parsed(&p.print().unwrap()))["tree"].clone();
        assert_eq!(program, elsewhere.join("tree/bin/tree"));
        (p.given.units, p.given.observe) = (None, None);
        p.host
            .put_launchers(&copies[..1], &launcher(&root))
            .unwrap();
        left_out(&mut p, "one of its launchers");
        unsettled(&mut p);
        p.host.put_launchers(&copies, &launcher(&root)).unwrap();
        p.settings = p.host.settings().unwrap();
        // Its program is the one to look at, and no launcher.
        p.choose("none", "tree");
        let program = observed(&parsed(&p.print().unwrap()))["tree"].clone();
        assert_eq!(program, root.join("tree/bin/tree"));
        p.choose("tree", "none");
        let tree = units(&parsed(&p.print().unwrap()))["tree"].clone();
        assert_eq!(tree["service"].as_bool(), Some(false));
        assert_eq!(
            tree["artifact"].as_str(),
            Some("artifacts/pack/bin/hgl-ai-tree")
        );
    }

    /// Deploy's health fails with a unit in both tables.
    #[test]
    fn a_unit_that_the_agent_gets_is_no_longer_one_that_it_observes() {
        let mut p = Place::new(&["deploy", "lander", "rules"]);
        let first = parsed(&p.print().unwrap());
        let mut agent = first.program[AGENT].settings.clone();
        let observed = "[lander]\nbinary = '/x/lander'\n[rules]\nbinary = '/x/rules'\n";
        let observed: toml::Table = observed.parse().unwrap();
        let local = agent["agent"].as_table_mut().unwrap();
        local.insert("observed".into(), observed.clone().into());
        p.staged(DEPLOY, &first.program[DEPLOY].settings);
        p.staged(AGENT, &agent);
        let now = |p: &Place| {
            let stage = parsed(&p.print().unwrap());
            let agent = &stage.program[AGENT].settings["agent"];
            (units(&stage), agent["observed"].as_table().unwrap().clone())
        };
        assert_eq!(now(&p), (toml::Table::new(), observed.clone()));
        p.enable("hgl-v3-lander-a.service");
        // Only once it is named.
        assert_eq!(now(&p), (toml::Table::new(), observed.clone()));
        p.given.units = Some(vec!["lander".into()]);
        let (rolled, left) = now(&p);
        assert_eq!(rolled.keys().collect::<Vec<_>>(), ["lander"]);
        assert_eq!(left.keys().collect::<Vec<_>>(), ["rules"]);
        assert_eq!(left["rules"], observed["rules"]);
    }

    /// The agent asks tree for its health with its own file (hgl-ai#7287).
    #[test]
    fn the_agents_file_has_the_table_of_tree() {
        let mut p = Place::new(&["deploy"]);
        let stage = parsed(&p.print().unwrap());
        let tree = toml::Table::from_iter([("host".to_owned(), "one".into())]);
        p.host.tables.insert("tree".into(), tree.clone().into());
        for app in [DEPLOY, AGENT] {
            let mut bundle = launch::Bundle::default();
            let program = &stage.program[app];
            let settings = &mut p.settings;
            let staged = bundle.service(&p.host, &stage, app, DEPLOY, program, settings);
            staged.unwrap();
            let ready = bundle.check(&p.host, settings).unwrap();
            ready.publish(&p.host).unwrap();
            let file = launch::reader_settings(&p.host, app).unwrap();
            let has = file.get("tree").and_then(|t| t.as_table());
            assert_eq!(has, (app == AGENT).then_some(&tree), "{app}");
        }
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
        // Its service counts, and not the directories that this run was given.
        let place = p.host.home.join("by-root");
        p.service("hgl-v3-lander-b.service", &place.join("lander/bin/lander"));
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
        let rules = p.given.places.clone().unwrap().join("rules/bin/rules");
        p.service("hgl-v3-rules-a.service", &rules);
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

        // In neither list twice. Without `--observe` it leaves what is observed.
        p.given.units = Some(vec!["lander".into(), "rules".into()]);
        let moved = parsed(&p.print().unwrap());
        assert_eq!(
            units(&moved).keys().collect::<Vec<_>>(),
            ["lander", "rules"]
        );
        assert_eq!(observed(&moved).keys().collect::<Vec<_>>(), ["roles"]);
        p.choose("lander,rules", "roles,rules");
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
    fn units_takes_names_and_still_a_directory() {
        let read = |args: &[&str]| Given::read(args).unwrap();
        let names = |given: &Given| given.units.clone().unwrap();
        assert_eq!(names(&read(&["--units", "rules"])), ["rules"]);
        assert_eq!(
            names(&read(&["--units", "rules,lander"])),
            ["rules", "lander"]
        );
        assert!(names(&read(&["--units", "none"])).is_empty());
        let given = read(&["--units", "/by/root"]);
        assert_eq!(given.places.as_deref(), Some(Path::new("/by/root")));
        assert!(given.units.is_none());
        let both = read(&["--units", "/by/root", "--units", "rules"]);
        assert!(both.places.is_some() && names(&both) == ["rules"]);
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

        for given in [
            Given::read(&["--key", "U"]).unwrap(),
            Given::read(&["--build", "x"]).unwrap(),
        ] {
            let mut p = Place::new(&["deploy"]);
            p.given = given;
            refused(&p, "are for a Mac");
        }

        for (args, part) in [
            (&["--repo"][..], "needs a value"),
            (&["--repo", "--root"], "needs a value"),
            (&["--repo", "a", "--repo", "b"], "repeated --repo"),
            (&["--force", "a"], "unknown argument"),
            (&["--units", "a", "--units", "b"], "repeated --units"),
            (&["--units", "a,b,a"], "names a twice"),
            (&["--observe", "a,"], "names of units"),
            (&["--units", "/a", "--places", "/b"], "repeated --places"),
            (&["--units", "a/b"], "names of units"),
        ] {
            let why = Given::read(args).err().unwrap().to_string();
            assert!(why.contains(part), "{why}");
        }
    }

    /// The seat home of a Mac before root's step, with a release beside it.
    struct Mac {
        home: mac::home::Home,
        host: Host,
        settings: Settings,
        given: Given,
    }

    impl Mac {
        fn new(staged: &[&str]) -> Self {
            let home = mac::home::Home::new(mac::home::SEAT_DIRS).unwrap();
            let release = home.path.with_file_name("release/units/deploy");
            let manifest = format!("name='deploy'\njob='x'\nplatforms=['{}']\n", platform());
            write(&release.join("unit.toml"), &manifest, 0o644);
            write(&release.join("bin/hgl-ai-deploy"), "of the release", 0o755);
            let host = home.open().unwrap();
            let mut settings = Settings::bootstrap("one", "_seat", "nats://hub.invalid:4222");
            for name in staged {
                settings.program.insert((*name).into(), "x".into());
            }
            let given = Given {
                repo: Some("demo".into()),
                root: Some(home.path.with_file_name("release")),
                key: Some(Credential::generate("signer").unwrap().public_key()),
                ..Given::default()
            };
            Self {
                home,
                host,
                settings,
                given,
            }
        }

        fn units(&self) -> PathBuf {
            self.home.path.with_file_name("units")
        }

        /// What the build home prints, with these programs.
        fn build(&mut self, programs: &[&str]) {
            let home = self.home.path.with_file_name("build");
            let uid = unsafe { libc::geteuid() } + 1;
            let mut text = format!(
                "[build]\nuser='_build'\nuid={uid}\nhome='{}'\n[build.programs]\n",
                home.display()
            );
            for name in programs {
                text += &format!("{name}='{}'\n", digest(name.as_bytes()));
            }
            let file = self.home.path.with_file_name("build.toml");
            write(&file, &text, 0o644);
            self.given.build = Some(file);
        }

        fn print(&self) -> Result<String> {
            render(&self.host, &self.settings, "machine", &self.given)
        }

        /// The agent as stage leaves it.
        fn stage(&mut self, table: &str) {
            let mut settings = agent_of(table).settings;
            for key in launch::RESERVED {
                settings.insert(key.into(), "by stage".into());
            }
            let archive = self.host.base.join("manifests");
            settings.insert("manifests".into(), plain(&archive).unwrap());
            let file = toml::Table::from_iter([(DEPLOY.to_owned(), settings.into())]);
            let services = self.host.base.join("services");
            let text = toml::to_string(&file).unwrap();
            write(&services.join("deploy.toml"), &text, 0o600);
            write(&services.join("bin/deploy"), "staged", 0o700);
            self.settings.program.insert(DEPLOY.into(), "x".into());
        }
    }

    fn agent_of(text: &str) -> crate::client::Program {
        let mut stage = parsed(text);
        assert_eq!(stage.program.len(), 1, "{text}");
        stage.program.remove("deploy-agent.one").unwrap()
    }

    fn rolled(text: &str) -> Vec<String> {
        let units = agent_of(text).settings["agent"]["units"].clone();
        units.as_table().unwrap().keys().cloned().collect()
    }

    #[test]
    fn a_mac_gets_the_agent_of_the_services_staged_in_both_homes() {
        let mut p = Mac::new(&["bridge", "bridge.one"]);
        p.build(&["builder", "tester"]);
        // Root has made nothing yet, and the table needs none of it.
        assert!(!p.units().exists());
        let text = p.print().unwrap();
        assert!(!text.contains("# Left out"), "{text}");
        assert_eq!(rolled(&text), ["bridge", "builder", "deploy", "tester"]);
        let agent = agent_of(&text);
        let release = p.home.path.with_file_name("release/units/deploy");
        assert_eq!(agent.path, release.join("bin/hgl-ai-deploy"));
        assert_eq!(agent.manifest, release.join("unit.toml"));
        assert_eq!(agent.sha256, digest(b"of the release"));
        assert!(!agent.replace);
        let settings = &agent.settings;
        let key = p.given.key.clone().unwrap();
        assert_eq!(
            settings["keys"]["install"].as_array().unwrap(),
            &[key.into()]
        );
        for (key, wanted) in [
            ("lock", p.home.path.join(LOCK)),
            ("reboot", p.units().join("deploy/hgl-ai-reboot")),
        ] {
            assert_eq!(settings["agent"][key].as_str(), wanted.to_str());
        }
        for (name, service) in [("tester", true), ("deploy", false)] {
            let unit = &settings["agent"]["units"][name];
            let dir = p.units().join(name);
            assert_eq!(unit["helper"].as_str(), dir.join("hgl-ai-deploy").to_str());
            assert_eq!(unit["service"].as_bool(), Some(service));
        }
        // The key that signs stays on the hub's host.
        assert!(!settings.contains_key("signer") && !p.home.path.join("deploy").exists());
    }

    #[test]
    fn a_mac_names_what_it_leaves_out_and_takes_it_until_roots_step() {
        let mut p = Mac::new(&["bridge"]);
        let first = p.print().unwrap();
        assert_eq!(rolled(&first), ["bridge", "deploy"]);
        for name in WORKERS {
            assert!(
                first.contains(&format!("# Left out: {name}, not known")),
                "{first}"
            );
        }
        p.stage(&first);
        let key = p.given.key.take();
        p.given.repo = None;
        p.build(&["builder"]);
        let next = p.print().unwrap();
        assert_eq!(rolled(&next), ["bridge", "builder", "deploy"]);
        assert!(next.contains("# Left out: tester"), "{next}");
        let agent = agent_of(&next);
        assert!(agent.replace);
        assert_eq!(agent.path, p.host.base.join("services/bin/deploy"));
        assert_eq!(agent.sha256, digest(b"staged"));
        let keys = &agent.settings["keys"]["install"];
        assert_eq!(keys.as_array().unwrap(), &[key.unwrap().into()]);

        // From root's step on the units stay, as stage refuses any other.
        make(&p.units().join("deploy"));
        let last = p.print().unwrap();
        assert_eq!(rolled(&last), ["bridge", "deploy"]);
        assert!(
            last.contains("# Left out: builder, root's step was without it"),
            "{last}"
        );
        // Each with the way back first, also where nothing is known of it.
        assert!(last.contains("# Left out: tester, not known"), "{last}");
        assert_eq!(last.matches("rolled, go back first").count(), 2, "{last}");
        p.given.build = None;
        p.stage(&next);
        let kept = p.print().unwrap();
        assert_eq!(rolled(&kept), ["bridge", "builder", "deploy"]);
        assert_eq!(kept.matches("# Left out").count(), 1, "{kept}");
        assert!(kept.contains("# Left out: tester"), "{kept}");
        p.settings.program.remove("bridge");
        let kept = p.print().unwrap();
        assert!(!kept.contains("# Left out: bridge"), "{kept}");
    }

    /// hgl-ai#7292
    #[test]
    fn a_mac_rolls_the_commands_that_are_named_until_roots_step() {
        let mut p = Mac::new(&["bridge"]);
        for name in ["roles", "tree"] {
            let pin: launch::Pin = toml::from_str("sha='x'\nexecutable=true").unwrap();
            let at = p.host.home.join("bin").join(name);
            let at = match name {
                "roles" => p.host.base.join("services/bin/roles"),
                _ => at,
            };
            let key = at.strip_prefix(&p.host.home).unwrap().to_str().unwrap();
            p.settings.files.insert(key.into(), pin);
        }
        let units = |text: &str| Some(list("--units", text).unwrap());
        // Nobody gets one without asking: its launchers are a step of their own.
        let text = p.print().unwrap();
        assert_eq!(rolled(&text), ["bridge", "deploy"]);
        let note = "# Left out: the commands roles,tree. To have some rolled, name all";
        assert!(text.contains(note), "{text}");

        p.given.units = units("tree");
        let text = p.print().unwrap();
        assert_eq!(rolled(&text), ["bridge", "deploy", "tree"]);
        assert!(text.contains("# Left out: the commands roles."), "{text}");
        let tree = agent_of(&text).settings["agent"]["units"]["tree"].clone();
        assert_eq!(tree["service"].as_bool(), Some(false));
        let program = p.units().join("tree/bin/tree");
        assert_eq!(tree["binary"].as_str(), program.to_str());
        for (named, part) in [
            ("bridge", "its services come from what is staged"),
            ("cap", "cap is not staged in this home"),
        ] {
            p.given.units = units(named);
            let why = p.print().unwrap_err().to_string().to_lowercase();
            assert!(why.contains(part), "{why}");
        }

        // They stay without the list, and another list is another set.
        p.stage(&text);
        p.given.units = None;
        assert_eq!(rolled(&p.print().unwrap()), ["bridge", "deploy", "tree"]);
        p.given.units = units("roles");
        assert_eq!(rolled(&p.print().unwrap()), ["bridge", "deploy", "roles"]);
        // Root made the helpers and rights of just these.
        make(&p.units().join("deploy"));
        let why = p.print().unwrap_err().to_string();
        assert!(
            why.contains("for the commands tree. For others go back first"),
            "{why}"
        );
        p.given.units = units("tree");
        let text = p.print().unwrap();
        assert_eq!(rolled(&text), ["bridge", "deploy", "tree"]);
        assert!(text.contains("rolled, go back first"), "{text}");
    }

    /// Root's step is for the file as it is printed, so the table is there only for tree's health.
    #[test]
    fn the_agents_file_of_a_mac_has_the_table_of_tree_where_it_rolls_tree() {
        let mut p = Mac::new(&["bridge"]);
        let tree = toml::Table::from_iter([("host".to_owned(), "one".into())]);
        p.host.tables.insert("tree".into(), tree.clone().into());
        let text = p.print().unwrap();
        let dir = p.units().join("tree");
        for rolls in [false, true] {
            let mut stage = parsed(&text);
            let role = "deploy-agent.one";
            let program = stage.program.get_mut(role).unwrap();
            if rolls {
                let units = program.settings["agent"]["units"].as_table_mut().unwrap();
                units.insert("tree".into(), place("tree", &dir).unwrap().into());
            }
            let mut bundle = launch::Bundle::default();
            bundle.replacing(true);
            let program = &stage.program[role];
            let settings = &mut p.settings;
            let staged = bundle.service(&p.host, &stage, role, DEPLOY, program, settings);
            staged.unwrap();
            let ready = bundle.check(&p.host, settings).unwrap();
            ready.publish(&p.host).unwrap();
            let file = launch::reader_settings(&p.host, DEPLOY).unwrap();
            let has = file.get("tree").and_then(|t| t.as_table());
            assert_eq!(has, rolls.then_some(&tree));
        }
    }

    #[test]
    fn a_mac_agent_staged_by_hand_gets_the_reboot_helper_of_roots_step() {
        let mut p = Mac::new(&["bridge"]);
        let first = p.print().unwrap();
        assert!(!first.contains("# Changed"), "{first}");
        let own = p.units().join("deploy/hgl-ai-reboot");
        let own = own.to_str().unwrap();
        p.stage(&first.replace(own, "/fixture/reboot"));
        let next = p.print().unwrap();
        assert!(
            next.contains("# Changed: agent.reboot was \"/fixture/reboot\"."),
            "{next}"
        );
        let settings = agent_of(&next).settings;
        assert_eq!(settings["agent"]["reboot"].as_str(), Some(own));
        let whole = toml::Table::from_iter([(DEPLOY.to_owned(), settings.into())]);
        mac_pairs::calls_reboot(&whole, p.units().to_str().unwrap()).unwrap();
    }

    #[test]
    fn a_mac_is_refused_what_its_agent_cannot_have() {
        let refused = |p: &Mac, part: &str| {
            let why = format!("{:#}", p.print().unwrap_err());
            assert!(why.contains(part), "{part}: {why}");
        };
        let mut p = Mac::new(&["bridge"]);
        p.given.key = None;
        refused(&p, "--key KEY");
        // The seed instead of its public half, which the refusal does not repeat.
        let seed = Credential::generate("signer").unwrap().render();
        let seed = seed.split("seed = \"").nth(1).unwrap();
        let seed = seed.split('"').next().unwrap().to_owned();
        p.given.key = Some(seed.clone());
        refused(&p, "public user keys");
        assert!(!format!("{:#}", p.print().unwrap_err()).contains(&seed));

        let mut p = Mac::new(&["bridge"]);
        p.given.repo = None;
        refused(&p, "--repo NAME");
        let mut p = Mac::new(&["bridge"]);
        p.given.places = Some("/elsewhere".into());
        refused(&p, "are for the hub's host");
        let mut p = Mac::new(&["bridge"]);
        p.given.root = Some("/nowhere".into());
        refused(&p, "--root DIR");

        let mut p = Mac::new(&["bridge"]);
        p.build(&["bridge"]);
        refused(&p, "not of the build home");
        p.build(&["builder"]);
        let file = p.given.build.clone().unwrap();
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace(&digest(b"builder"), "x")).unwrap();
        refused(&p, "builder.sha256 must be 64 lowercase hex digits");
        fs::write(&file, text.replace("/build'", "/elsewhere/build'")).unwrap();
        refused(&p, "with its home beside this one");
        fs::write(&file, "builder='x'\n").unwrap();
        refused(&p, "mac-pairs --build");

        let home = mac::home::Home::new(mac::home::BUILD_DIRS).unwrap();
        p.host = home.open().unwrap();
        refused(&p, "not in this home");
    }
}
