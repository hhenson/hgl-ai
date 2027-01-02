//! `install mac-pairs < FILE`: print root's one step on a Mac, for a review (hgl-ai#2777). It
//! makes the protected directories of units/deploy, "The helper of a Mac", for deploy itself
//! and for the services that FILE names (hgl-ai#6172), from what is staged, and moves them
//! there from the jobs of the bootstrap. The home of the build role cannot be read here, so
//! `install mac-pairs --build` prints its part there. Nothing here changes the host or asks
//! for a right.
//!
//! A command of the seat home gets such a directory too, without a pair (hgl-ai#7292). The login
//! starts it from there once `install pair` has made its launchers, see `pair/command.rs`.
//!
//! The definitions and their place in the script come from v2's `write_plist_function` and
//! `pair_config` (`crates/install/src/client/`).
use crate::{
    client::{
        Host, Policy, Role, SYSTEM_PATH, Settings, digest, installed_program, mac, service_path,
    },
    hub::{AGENT, DEPLOY},
    pair::{self, COMMANDS, arguments, is_release},
    requests::WORKERS,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt::Write as _, path::Path};

const BRIDGE: &str = "bridge";
/// What can be a pair on a Mac, in the order in which root moves them.
pub(crate) const SERVICES: [&str; 3] = [BRIDGE, "builder", "tester"];
pub(crate) const OWN: &str = "org.hgl-ai.v3";

/// A turn, a build or a test run that is under way may end.
fn work_seconds() -> u32 {
    86400
}
fn agent_exit_seconds() -> u32 {
    300
}
fn manager_seconds() -> u32 {
    540
}
pub(crate) fn verify_seconds() -> u32 {
    60
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// As in the profile of the bootstrap.
    git_dir: String,
    /// `COMMIT.BUILD` of the program that is staged now, the start of its journal. A service
    /// without one stays as it is.
    deploy: String,
    bridge: Option<String>,
    builder: Option<String>,
    tester: Option<String>,
    /// The same for each command of this home that deploy shall roll.
    #[serde(default)]
    commands: BTreeMap<String, String>,
    /// How long launchd lets each end its work, before it kills it.
    #[serde(default = "work_seconds")]
    bridge_exit_seconds: u32,
    #[serde(default = "work_seconds")]
    builder_exit_seconds: u32,
    #[serde(default = "work_seconds")]
    tester_exit_seconds: u32,
    /// The same for deploy's agent.
    #[serde(default = "agent_exit_seconds")]
    agent_exit_seconds: u32,
    /// How long one verb of a service's helper may wait for launchd.
    #[serde(default = "manager_seconds")]
    manager_seconds: u32,
    /// How long the script waits for the word that a unit is ready to roll.
    #[serde(default = "verify_seconds")]
    verify_seconds: u32,
    /// What `--build` printed in the home of the build role.
    build: Option<Part>,
    /// The reviewed `hgl-ai-deploy-mac`, which the seat login can read.
    helper: Policy,
    /// The same for `hgl-ai-reboot-mac`.
    reboot: Policy,
}

/// What the home of the build role says of itself.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    user: String,
    uid: u32,
    home: String,
    /// The digests of the staged programs.
    programs: BTreeMap<String, String>,
}

fn is_digest(name: &str, sha: &str) -> Result<()> {
    ensure!(
        sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{name}.sha256 must be 64 lowercase hex digits"
    );
    Ok(())
}

impl Part {
    fn login(&self) -> Login {
        Login {
            user: self.user.clone(),
            uid: self.uid,
            home: self.home.clone(),
        }
    }

    /// It says nothing of a program of the seat home, which is measured there.
    fn check(&self) -> Result<()> {
        for (name, sha) in &self.programs {
            ensure!(
                WORKERS.contains(&name.as_str()),
                "build.programs has {name}, which is not of the build home"
            );
            is_digest(name, sha)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Login {
    user: String,
    uid: u32,
    home: String,
}

/// What the staged homes say.
struct Facts {
    seat: Login,
    build: Option<Login>,
    units: String,
    /// `lock` of `[deploy.agent]`.
    lock: String,
    /// The digest of the agent's settings, which name that lock.
    settings: String,
    /// The digests of the staged programs.
    programs: BTreeMap<String, String>,
    /// By command, the files of the seat home that hold its program, from that home.
    files: BTreeMap<String, Vec<String>>,
}

impl Facts {
    /// The login that runs `unit`.
    fn role(&self, unit: &str) -> Result<&Login> {
        if WORKERS.contains(&unit) {
            self.build.as_ref().context("missing [build]")
        } else {
            Ok(&self.seat)
        }
    }
}

/// A path that means the same to the shell, launchd, sudo and the helper.
pub(crate) fn plain(path: &str) -> Result<&str> {
    let part = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    let parts = path.strip_prefix('/');
    ensure!(
        parts.is_some_and(|parts| parts.split('/').all(part)),
        "{path} must be an absolute path of letters, digits and ._-"
    );
    Ok(path)
}

fn text(path: &Path) -> Result<&str> {
    plain(path.to_str().context("invalid path")?)
}

/// The staged agent rolls deploy itself, and services and commands of this Mac, each from the
/// place that the script makes. Its lock, and those units in the order of their names.
fn agent_lock(settings: &toml::Table, home: &str, units: &str) -> Result<(String, Vec<String>)> {
    let agent = settings.get(DEPLOY).and_then(|d| d.get("agent"));
    let agent = agent.context("the staged deploy has no agent settings")?;
    let named = agent.get("units").and_then(|u| u.as_table());
    let named = named.context("missing agent units")?;
    let known = |name: &str| SERVICES.contains(&name) || COMMANDS.contains(&name);
    ensure!(
        named.contains_key(DEPLOY) && named.keys().all(|name| name == DEPLOY || known(name)),
        "agent.units of the staged agent must be {DEPLOY} and any of {}, {}",
        SERVICES.join(", "),
        COMMANDS.join(", ")
    );
    for (name, unit) in named {
        let dir = format!("{units}/{name}");
        for (key, wanted) in [
            ("helper", format!("{dir}/hgl-ai-deploy")),
            ("stage", format!("{dir}/stage")),
            ("binary", format!("{dir}/bin/{name}")),
        ] {
            ensure!(
                unit.get(key).and_then(|v| v.as_str()) == Some(wanted.as_str()),
                "agent.units.{name}.{key} of the staged agent must be {wanted}"
            );
        }
        let service = SERVICES.contains(&name.as_str());
        ensure!(
            unit.get("service").and_then(|v| v.as_bool()) == Some(service),
            "agent.units.{name}.service of the staged agent must be {service}"
        );
    }
    let lock = agent.get("lock").and_then(|v| v.as_str());
    let lock = plain(lock.context("missing agent lock")?)?;
    ensure!(
        lock.strip_prefix(home).is_some_and(|l| l.starts_with('/')),
        "agent.lock of the staged agent belongs under this home"
    );
    let mut units: Vec<_> = named.keys().filter(|n| *n != DEPLOY).cloned().collect();
    units.sort();
    Ok((lock.into(), units))
}

/// Where the script puts the helper of a planned restart.
pub(crate) fn reboot_helper(units: &str) -> String {
    format!("{units}/{DEPLOY}/hgl-ai-reboot")
}

/// The staged agent calls that helper and no other one: sudo refuses it any other path.
pub(crate) fn calls_reboot(settings: &toml::Table, units: &str) -> Result<()> {
    let agent = settings.get(DEPLOY).and_then(|d| d.get("agent"));
    let named = agent.and_then(|a| a.get("reboot")).and_then(|v| v.as_str());
    let wanted = reboot_helper(units);
    ensure!(
        named == Some(wanted.as_str()),
        "agent.reboot of the staged agent must be {wanted}"
    );
    Ok(())
}

/// What root's step rests on in the settings of the agent in the seat home of `host`: its lock,
/// and the units that it rolls beside deploy.
pub fn places(host: &Host, settings: &toml::Table) -> Result<(String, Vec<String>)> {
    let units = mac::units(&host.home)?;
    agent_lock(settings, text(&host.home)?, text(&units)?)
}

/// This login, by the names that go into the script.
fn login(host: &Host, user: String) -> Result<Login> {
    let login = Login {
        user,
        uid: unsafe { libc::geteuid() },
        home: text(&host.home)?.into(),
    };
    login.check()?;
    Ok(login)
}

impl Login {
    fn check(&self) -> Result<()> {
        ensure!(
            self.uid != 0
                && !self.user.is_empty()
                && self
                    .user
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c)),
            "invalid account"
        );
        plain(&self.home)?;
        Ok(())
    }

    /// Whether this can be the build role beside `seat`.
    fn beside(&self, seat: &Login) -> Result<()> {
        self.check()?;
        let parent = |home: &str| Path::new(home).parent().map(Path::to_owned);
        ensure!(
            self.uid != seat.uid
                && self.user != seat.user
                && self.home != seat.home
                && parent(&self.home) == parent(&seat.home),
            "[build] must be another login, with its home beside this one"
        );
        Ok(())
    }
}

fn staged(host: &Host, name: &str) -> Result<String> {
    let program = host.base.join("services/bin").join(name);
    Ok(digest(&installed_program(&program)?))
}

/// What the login starts as the command `name`, and its files that hold it, from the home. Once
/// they are launchers it is the program in the place, which deploy can have rolled since.
fn command(host: &Host, settings: &Settings, units: &str, name: &str) -> Result<Staged> {
    let files = settings.copies(host, name);
    ensure!(!files.is_empty(), "stage {name} here first");
    let program = if pair::launcher(host, settings, name)?.is_some() {
        let program = Path::new(units).join(name).join("bin").join(name);
        ensure!(
            pair::in_place(host, settings, name, &program)?,
            "the move of {name} is not over. First: install pair {name}"
        );
        // Root's file, not one that stage put into this home.
        std::fs::read(&program).with_context(|| program.display().to_string())?
    } else {
        let program = installed_program(&files[0])?;
        for file in &files[1..] {
            ensure!(
                installed_program(file)? == program,
                "{name} has two programs here. Stage them from one build first"
            );
        }
        program
    };
    let below = |file: &std::path::PathBuf| -> Result<String> {
        text(file)?;
        let file = file.strip_prefix(&host.home)?;
        Ok(file.to_str().context("invalid path")?.to_owned())
    };
    Ok(Staged {
        sha256: digest(&program),
        files: files.iter().map(below).collect::<Result<_>>()?,
    })
}

struct Staged {
    sha256: String,
    files: Vec<String>,
}

/// The part of the build role, for the input of [`script`].
pub fn build_part(host: &Host) -> Result<String> {
    ensure!(
        host.role == Role::Build,
        "mac-pairs --build is for the build home of a Mac"
    );
    let settings = host.settings()?;
    host.whole(&settings)?;
    let mut programs = BTreeMap::new();
    for name in WORKERS {
        if settings.program.contains_key(name) {
            programs.insert(name.to_owned(), staged(host, name)?);
        }
    }
    ensure!(
        !programs.is_empty(),
        "stage the builder or the tester here first"
    );
    let Login { user, uid, home } = login(host, settings.user)?;
    let part = Part {
        user,
        uid,
        home,
        programs,
    };
    Ok(toml::to_string(&BTreeMap::from([("build", part)]))?)
}

/// The services that `text`, printed by [`build_part`], has for the seat home of `host`.
pub(crate) fn staged_workers(host: &Host, settings: &Settings, text: &str) -> Result<Vec<String>> {
    let mut file: BTreeMap<String, Part> = toml::from_str(text)
        .map_err(|_| anyhow::anyhow!("not what install mac-pairs --build prints"))?;
    let part = file.remove("build").context("missing [build]")?;
    ensure!(file.is_empty(), "[build] alone is expected");
    part.check()?;
    part.login().beside(&login(host, settings.user.clone())?)?;
    Ok(part.programs.into_keys().collect())
}

pub fn script(host: &Host, plan: &Plan) -> Result<String> {
    ensure!(
        host.role == Role::Seat,
        "mac-pairs is for the seat home of a Mac"
    );
    let settings = host.settings()?;
    host.whole(&settings)?;
    let units = mac::units(&host.home)?;
    let units = text(&units)?;
    let mut programs = BTreeMap::new();
    let mut files = BTreeMap::new();
    for (name, _) in plan.units() {
        if WORKERS.contains(&name) {
            continue;
        }
        if plan.commands.contains_key(name) {
            let staged = command(host, &settings, units, name)?;
            programs.insert(name.to_owned(), staged.sha256);
            files.insert(name.to_owned(), staged.files);
            continue;
        }
        ensure!(
            settings.program.contains_key(name),
            "stage {name} here first"
        );
        programs.insert(name.to_owned(), staged(host, name)?);
    }
    let build = plan.build.as_ref();
    if let Some(build) = build {
        programs.extend(plan.of_build(build)?);
    }
    let file = host.base.join("services").join(format!("{DEPLOY}.toml"));
    let file = host.managed.read(&file)?.context("missing service file")?;
    let table = toml::from_str(&file).map_err(|_| anyhow::anyhow!("invalid service file"))?;
    calls_reboot(&table, units)?;
    let seat = login(host, settings.user)?;
    let (lock, rolled) = agent_lock(&table, &seat.home, units)?;
    let mut named: Vec<_> = plan.units().into_iter().map(|(name, _)| name).collect();
    named.retain(|name| *name != DEPLOY);
    named.sort();
    ensure!(
        named == rolled,
        "the input names {named:?}, and agent.units of the staged agent {rolled:?}"
    );
    plan.render(&Facts {
        lock,
        settings: digest(file.as_bytes()),
        units: units.into(),
        seat,
        build: build.map(Part::login),
        programs,
        files,
    })
}

/// The same definitions, grants, checks and handover as a migration, but
/// neither direction runs an intermediate bootstrap job on a new Mac.
pub(crate) fn fresh(
    parent: &str,
    roles: [(&str, u32); 2],
    agent: &toml::Table,
    releases: &BTreeMap<String, String>,
    programs: BTreeMap<String, String>,
    helpers: (&str, &str),
    (exit, verify_seconds): (u32, u32),
) -> Result<String> {
    let login = |(user, uid): (&str, u32), role: &str| Login {
        user: user.to_owned(),
        uid,
        home: format!("{parent}/{role}"),
    };
    let seat = login(roles[0], "deploy");
    seat.check()?;
    let units = format!("{parent}/units");
    calls_reboot(agent, &units)?;
    let (lock, services) = agent_lock(agent, &seat.home, &units)?;
    let policy = |name: &str, hash: &str| Policy {
        path: Path::new(parent).join(name),
        sha256: hash.to_owned(),
    };
    let plan = Plan {
        git_dir: "/usr/bin".into(),
        bridge: releases.get(BRIDGE).cloned(),
        builder: releases.get("builder").cloned(),
        tester: releases.get("tester").cloned(),
        commands: BTreeMap::new(),
        deploy: releases
            .get(DEPLOY)
            .context("missing deploy release")?
            .clone(),
        bridge_exit_seconds: exit,
        builder_exit_seconds: exit,
        tester_exit_seconds: exit,
        manager_seconds: manager_seconds(),
        verify_seconds,
        agent_exit_seconds: agent_exit_seconds(),
        build: None,
        helper: policy("helper", helpers.0),
        reboot: policy("reboot", helpers.1),
    };
    ensure!(
        plan.services()
            .iter()
            .map(|(name, _)| *name)
            .eq(services.iter().map(String::as_str)),
        "unexpected agent service set"
    );
    plan.render_for(
        &Facts {
            seat,
            build: Some(login(roles[1], "build")),
            units,
            lock,
            settings: digest(toml::to_string(agent)?.as_bytes()),
            programs,
            files: BTreeMap::new(),
        },
        true,
    )
}

/// One definition for launchd. All values are plain words, so none needs an escape.
fn plist(role: &Login, label: &str, args: &[&str], more: &[(&str, &str)], exit: u32) -> String {
    let args: String = args
        .iter()
        .map(|a| format!("<string>{a}</string>"))
        .collect();
    let first = [("HOME", role.home.as_str())];
    let env: String = first
        .iter()
        .chain(more)
        .map(|(key, value)| format!("    <key>{key}</key><string>{value}</string>\n"))
        .collect();
    // As the bootstrap has it for the bridge.
    let session = if label.contains(".bridge-") {
        "  <key>SessionCreate</key><true/>\n"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <plist version=\"1.0\"><dict>\n\
         \x20 <key>Label</key><string>{label}</string>\n\
         \x20 <key>UserName</key><string>{user}</string>\n\
         \x20 <key>Umask</key><integer>63</integer>\n\
         {session}\
         \x20 <key>WorkingDirectory</key><string>{home}</string>\n\
         \x20 <key>ProgramArguments</key><array>{args}</array>\n\
         \x20 <key>EnvironmentVariables</key><dict>\n{env}  </dict>\n\
         \x20 <key>RunAtLoad</key><true/>\n\
         \x20 <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
         \x20 <key>ExitTimeOut</key><integer>{exit}</integer>\n\
         </dict></plist>\n",
        user = role.user,
        home = role.home,
    )
}

/// The words of the helpers that the agent uses. Each line is one whole command.
fn rules(facts: &Facts, services: &[&str], commands: &[&str]) -> String {
    let all = [
        "--supervised status",
        "--supervised check",
        "--reserved install",
        "rollback",
    ];
    let pair = ["selection", "start-a", "start-b", "drain", "abandon"];
    let none: &[&str] = &[];
    let mut out = String::from("# Written by the script of hgl-ai install mac-pairs.\n");
    let services = services.iter().map(|name| (*name, &pair[..]));
    let alone = commands.iter().copied().chain([DEPLOY]);
    for (name, more) in services.chain(alone.map(|name| (name, none))) {
        for words in all.iter().chain(more) {
            writeln!(
                out,
                "#{} ALL=(root) NOPASSWD: NOSETENV: {}/{name}/hgl-ai-deploy {words}",
                facts.seat.uid, facts.units
            )
            .unwrap();
        }
    }
    writeln!(
        out,
        "#{} ALL=(root) NOPASSWD: NOSETENV: {} reboot",
        facts.seat.uid,
        reboot_helper(&facts.units)
    )
    .unwrap();
    out
}

impl Plan {
    /// The services that become a pair, each with its release.
    fn services(&self) -> Vec<(&'static str, &str)> {
        let given = [&self.bridge, &self.builder, &self.tester];
        SERVICES
            .into_iter()
            .zip(given)
            .filter_map(|(name, release)| Some((name, release.as_deref()?)))
            .collect()
    }

    /// In the order of root's work.
    fn units(&self) -> Vec<(&str, &str)> {
        let mut units: Vec<(&str, &str)> = self.services();
        let commands = self.commands.iter();
        units.extend(commands.map(|(name, release)| (name.as_str(), release.as_str())));
        units.push((DEPLOY, &self.deploy));
        units
    }

    /// The digests that `part` has for the workers of this plan.
    fn of_build(&self, part: &Part) -> Result<BTreeMap<String, String>> {
        part.check()?;
        let asked = self.services();
        let asked = asked.iter().map(|(name, _)| *name);
        Ok(asked
            .filter_map(|name| Some((name.to_owned(), part.programs.get(name)?.clone())))
            .collect())
    }

    fn exit_seconds(&self, service: &str) -> u32 {
        match service {
            BRIDGE => self.bridge_exit_seconds,
            "builder" => self.builder_exit_seconds,
            _ => self.tester_exit_seconds,
        }
    }

    fn check(&self, facts: &Facts) -> Result<()> {
        for name in self.commands.keys() {
            ensure!(
                COMMANDS.contains(&name.as_str()),
                "commands has {name}, and can have any of {}",
                COMMANDS.join(", ")
            );
        }
        for (name, release) in self.units() {
            ensure!(
                is_release(release),
                "{name} must be COMMIT.BUILD, 40 hex digits and the builder's ID"
            );
        }
        for (name, seconds) in [
            ("bridge_exit_seconds", self.bridge_exit_seconds),
            ("builder_exit_seconds", self.builder_exit_seconds),
            ("tester_exit_seconds", self.tester_exit_seconds),
            ("agent_exit_seconds", self.agent_exit_seconds),
            ("verify_seconds", self.verify_seconds),
        ] {
            ensure!(seconds > 0, "{name} must be at least 1");
        }
        // What the helper takes.
        ensure!(
            (1..=99999).contains(&self.manager_seconds),
            "manager_seconds must be 1 to 99999"
        );
        for (name, sha) in [
            ("helper", &self.helper.sha256),
            ("reboot", &self.reboot.sha256),
        ]
        .into_iter()
        .chain(
            facts
                .programs
                .iter()
                .map(|(name, sha)| (name.as_str(), sha)),
        ) {
            is_digest(name, sha)?;
        }
        let workers = self.services().iter().any(|(n, _)| WORKERS.contains(n));
        ensure!(
            workers == facts.build.is_some(),
            "give the builder or the tester together with [build], which install mac-pairs --build prints in their home"
        );
        if let Some(build) = &facts.build {
            build.beside(&facts.seat)?;
        }
        Ok(())
    }

    /// The definition of one slot, which starts the program with what its launcher sets.
    fn slot(&self, facts: &Facts, unit: &str, label: &str) -> Result<String> {
        let role = facts.role(unit)?;
        let git = plain(&self.git_dir)?;
        let home = &role.home;
        let program = format!("{}/{unit}/bin/{unit}", facts.units);
        let args: Vec<_> = [program.as_str()]
            .into_iter()
            .chain(arguments(unit).split_whitespace())
            .collect();
        let exit = self.exit_seconds(unit);
        if unit == BRIDGE {
            let file = format!("{home}/host.toml");
            let path = format!(
                "{home}/.local/bin/v3/bin:{git}:{SYSTEM_PATH}:{home}/.local/bin:{home}/toolchain/bin:{home}/.cargo/bin"
            );
            let env = [("HGL_AI_HOST_FILE", &*file), ("PATH", &*path)];
            return Ok(plist(role, label, &args, &env, exit));
        }
        let file = format!("{home}/services/{unit}.toml");
        let cap = format!("{home}/.local/bin/v3/bin/cap");
        let cargo = format!("{home}/cargo");
        let path = mac::worker_path(home, git);
        let env = [
            ("HGL_AI_HOST_FILE", &*file),
            ("HGL_AI_CAP", &*cap),
            ("CARGO_HOME", &*cargo),
            ("PATH", &*path),
        ];
        Ok(plist(role, label, &args, &env, exit))
    }

    fn render(&self, facts: &Facts) -> Result<String> {
        self.render_for(facts, false)
    }

    fn render_for(&self, facts: &Facts, fresh: bool) -> Result<String> {
        self.check(facts)?;
        let helper = text(&self.helper.path)?;
        let reboot = text(&self.reboot.path)?;
        let (seat, units) = (&facts.seat, &facts.units);
        let sha = |unit: &str| {
            let sha = facts.programs.get(unit);
            sha.with_context(|| format!("stage {unit} first"))
        };
        let mut texts = String::new();
        let mut text = |name: &str, text: &str| -> Result<()> {
            // No here-document: the shell of a Mac writes each to a shared temporary directory.
            ensure!(!text.contains('\''), "{name} has a quote");
            writeln!(texts, "    {name}) printf %s '{text}'\n        ;;")?;
            Ok(())
        };
        let mut staged = String::new();
        for (unit, release) in self.units() {
            let service = SERVICES.contains(&unit);
            let dir = format!("{units}/{unit}");
            // The agent's login stages each program, whoever runs it.
            let mut profile = format!(
                "deploy_user {}\nbinary {dir}/bin/{unit}\nstage {dir}/stage\n",
                seat.user
            );
            if service {
                profile += "manager launchd-pair\nhands_over yes\n";
            }
            let digests = format!(
                "{}  {dir}/profile\n{}  {dir}/bin/{unit}\n",
                digest(profile.as_bytes()),
                sha(unit)?
            );
            text(&format!("{unit}/profile"), &profile)?;
            text(&format!("{unit}/digests"), &digests)?;
            // Without a service the home has no fixed place for it.
            let files = match self.commands.contains_key(unit) {
                true => facts.files.get(unit).filter(|files| !files.is_empty()),
                false => Some(&vec![format!("services/bin/{unit}")]),
            };
            let files = files.with_context(|| format!("stage {unit} first"))?;
            for file in files {
                plain(&format!("/{file}"))?;
            }
            writeln!(
                staged,
                "    {unit}) sha={} release={release} held='{}' ;;",
                sha(unit)?,
                files.join(" ")
            )?;
            if !service {
                continue;
            }
            let role = facts.role(unit)?;
            let labels = ["a", "b"].map(|slot| format!("{OWN}.{unit}-{slot}"));
            text(
                &format!("{unit}/labels"),
                &format!("{}\n", labels.join(" ")),
            )?;
            let user = format!("{} {}\n", role.user, role.uid);
            text(&format!("{unit}/service-user"), &user)?;
            let seconds = format!("{}\n", self.manager_seconds);
            text(&format!("{unit}/manager_seconds"), &seconds)?;
            for (slot, label) in ["a", "b"].iter().zip(&labels) {
                text(
                    &format!("{unit}/{slot}.plist"),
                    &self.slot(facts, unit, label)?,
                )?;
            }
        }
        // The agent notes a roll of itself there.
        let marker = format!("{}.rolling", facts.lock);
        let agent = {
            let helper = format!("{units}/{DEPLOY}/hgl-ai-deploy");
            let file = format!("{}/services/{DEPLOY}.toml", seat.home);
            let path = service_path(Path::new(&seat.home));
            let env = [("HGL_AI_HOST_FILE", &*file), ("PATH", &*path)];
            let args = [&*helper, "guard", &*marker];
            let label = format!("{OWN}.{AGENT}");
            plist(seat, &label, &args, &env, self.agent_exit_seconds)
        };
        text("guard", &agent)?;
        let services: Vec<_> = self.services().into_iter().map(|(name, _)| name).collect();
        let commands: Vec<_> = self.commands.keys().map(String::as_str).collect();
        text("rules", &rules(facts, &services, &commands))?;
        let none = Login {
            user: String::new(),
            uid: 0,
            home: String::new(),
        };
        let build = facts.build.as_ref().unwrap_or(&none);
        Ok(include_str!("mac-pairs.sh")
            .replace("@FRESH@", if fresh { "yes" } else { "no" })
            .replace("@SERVICES@", &services.join(" "))
            .replace("@COMMANDS@", &commands.join(" "))
            .replace("@USER@", &seat.user)
            .replace("@UID@", &seat.uid.to_string())
            .replace("@HOME@", &seat.home)
            .replace("@BUILD_USER@", &build.user)
            .replace("@BUILD_UID@", &build.uid.to_string())
            .replace("@BUILD_HOME@", &build.home)
            .replace("@UNITS@", units)
            .replace("@MARKER@", &marker)
            .replace("@HELPER@", helper)
            .replace("@HELPER_SHA@", &self.helper.sha256)
            .replace("@REBOOT@", reboot)
            .replace("@REBOOT_SHA@", &self.reboot.sha256)
            .replace("@SETTINGS_SHA@", &facts.settings)
            .replace("@VERIFY_SECONDS@", &self.verify_seconds.to_string())
            .replace("@STAGED@\n", &staged)
            .replace("@TEXTS@\n", &texts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const ONE: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";

    pub(super) fn plan(helper: &str, sha256: &str) -> Plan {
        let reboot = digest(b"reboot 1");
        toml::from_str(&format!(
            "git_dir='/opt/git/bin'\nbridge='{ONE}'\ndeploy='{ONE}'\n[helper]\npath='{helper}'\nsha256='{sha256}'\n\
             [reboot]\npath='/srv/reviewed/reboot'\nsha256='{reboot}'\n"
        ))
        .unwrap()
    }

    pub(super) fn facts(parent: &str, bridge: &str, deploy: &str) -> Facts {
        let of = |(name, text): (&str, &str)| (name.to_owned(), digest(text.as_bytes()));
        Facts {
            seat: Login {
                user: "_seat".into(),
                uid: 471,
                home: format!("{parent}/seat"),
            },
            build: None,
            units: format!("{parent}/units"),
            lock: format!("{parent}/seat/work/agent.lock"),
            settings: digest(b"lock"),
            programs: [(BRIDGE, bridge), (DEPLOY, deploy)].map(of).into(),
            files: BTreeMap::new(),
        }
    }

    /// The builder and the tester beside them, in the home of the build role.
    pub(super) fn with_workers(plan: &mut Plan, facts: &mut Facts) {
        let home = Path::new(&facts.seat.home).with_file_name("build");
        (plan.builder, plan.tester) = (Some(ONE.into()), Some(ONE.into()));
        facts.build = Some(Login {
            user: "_build".into(),
            uid: 472,
            home: home.to_str().unwrap().into(),
        });
        for name in WORKERS {
            let sha = digest(format!("{name} 1").as_bytes());
            facts.programs.insert(name.into(), sha);
        }
    }

    /// Two commands of the seat home.
    pub(super) fn with_commands(plan: &mut Plan, facts: &mut Facts) {
        for (name, files) in [
            ("roles", ["services/bin/roles", "units/roles"]),
            ("tree", ["bin/tree", "units/tree"]),
        ] {
            plan.commands.insert(name.into(), ONE.into());
            let sha = digest(format!("{name} 1").as_bytes());
            facts.programs.insert(name.into(), sha);
            facts
                .files
                .insert(name.into(), files.map(String::from).into());
        }
    }

    fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
        let (_, rest) = text.split_once(from).unwrap();
        rest.split_once(to).unwrap().0
    }

    #[test]
    fn root_gets_what_the_helper_of_a_mac_reads_and_no_wider_grant() {
        let facts = facts("/srv/v3", "bridge 1", "deploy 1");
        let sha = digest(b"helper");
        let script = plan("/srv/reviewed/helper", &sha).render(&facts).unwrap();
        assert!(!script.contains("=@") && !script.contains(" @"), "{script}");
        assert!(!script.contains("<<"), "{script}");
        let text = |name: &str| {
            let from = format!("    {name}) printf %s '");
            between(&script, &from, "'\n        ;;\n").to_owned()
        };
        let profile = "deploy_user _seat\nbinary /srv/v3/units/bridge/bin/bridge\n\
                       stage /srv/v3/units/bridge/stage\nmanager launchd-pair\nhands_over yes\n";
        assert_eq!(text("bridge/profile"), profile);
        // Deploy itself is no pair.
        assert!(!text("deploy/profile").contains("manager"));
        let digests = format!(
            "{}  /srv/v3/units/bridge/profile\n{}  /srv/v3/units/bridge/bin/bridge\n",
            digest(profile.as_bytes()),
            facts.programs[BRIDGE]
        );
        assert_eq!(text("bridge/digests"), digests);
        assert_eq!(text("bridge/service-user"), "_seat 471\n");
        let labels = "org.hgl-ai.v3.bridge-a org.hgl-ai.v3.bridge-b\n";
        assert_eq!(text("bridge/labels"), labels);
        for (name, label, program, exit) in [
            (
                "bridge/a.plist",
                "bridge-a",
                "<string>/srv/v3/units/bridge/bin/bridge</string>",
                86400,
            ),
            (
                "bridge/b.plist",
                "bridge-b",
                "<string>/srv/v3/units/bridge/bin/bridge</string>",
                86400,
            ),
            (
                "guard",
                "deploy-agent",
                "<string>/srv/v3/units/deploy/hgl-ai-deploy</string><string>guard</string>\
                 <string>/srv/v3/seat/work/agent.lock.rolling</string>",
                300,
            ),
        ] {
            let plist = text(name);
            for part in [
                format!("<key>Label</key><string>org.hgl-ai.v3.{label}</string>"),
                "<key>UserName</key><string>_seat</string>".into(),
                format!("<key>ProgramArguments</key><array>{program}</array>"),
                "<key>RunAtLoad</key><true/>".into(),
                "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>".into(),
                format!("<key>ExitTimeOut</key><integer>{exit}</integer>"),
            ] {
                assert!(plist.contains(&part), "{name}: {part}\n{plist}");
            }
        }
        let file = "<key>HGL_AI_HOST_FILE</key><string>/srv/v3/seat/";
        assert!(text("bridge/a.plist").contains(&format!("{file}host.toml<")));
        assert!(text("guard").contains(&format!("{file}services/deploy.toml<")));
        for slot in ["a", "b"] {
            let plist = text(&format!("bridge/{slot}.plist"));
            assert!(plist.contains(":/srv/v3/seat/toolchain/bin:/srv/v3/seat/.cargo/bin<"));
        }

        let rules = text("rules");
        let (restart, grants): (Vec<_>, Vec<_>) = rules
            .lines()
            .filter(|l| !l.starts_with("# "))
            .partition(|l| l.contains("reboot"));
        // The agent calls `/usr/bin/sudo -n -- PATH reboot`.
        let line = "#471 ALL=(root) NOPASSWD: NOSETENV: /srv/v3/units/deploy/hgl-ai-reboot reboot";
        assert_eq!(restart, [line]);
        assert_eq!(grants.len(), 9 + 4);
        for line in grants {
            let command = line
                .strip_prefix("#471 ALL=(root) NOPASSWD: NOSETENV: /srv/v3/units/")
                .unwrap();
            let (_, words) = command.split_once("/hgl-ai-deploy ").unwrap();
            assert!(!words.contains(['*', '/', ',']) && !words.is_empty());
        }
    }

    #[test]
    fn the_workers_run_as_the_build_login_with_what_their_launchers_set() {
        let mut facts = facts("/srv/v3", "bridge 1", "deploy 1");
        let mut plan = plan("/srv/reviewed/helper", &digest(b"helper"));
        with_workers(&mut plan, &mut facts);
        plan.builder_exit_seconds = 7200;
        let script = plan.render(&facts).unwrap();
        assert!(!script.contains("=@") && !script.contains(" @"), "{script}");
        let text = |name: &str| {
            let from = format!("    {name}) printf %s '");
            between(&script, &from, "'\n        ;;\n").to_owned()
        };
        assert!(script.contains("services='bridge builder tester'\n"));
        // The agent's login stages, the build login runs.
        assert!(text("builder/profile").starts_with("deploy_user _seat\n"));
        assert!(text("builder/profile").ends_with("launchd-pair\nhands_over yes\n"));
        assert_eq!(text("builder/service-user"), "_build 472\n");
        assert_eq!(text("bridge/service-user"), "_seat 471\n");
        for (unit, args, exit) in [
            ("builder", ["builder", "serve"], 7200),
            ("tester", ["test", "serve"], 86400),
        ] {
            let plist = text(&format!("{unit}/b.plist"));
            let path = "/srv/v3/build/.local/bin/v3/bin:/srv/v3/build/toolchain/bin:/opt/git/bin:\
                        /usr/bin:/bin:/usr/sbin:/sbin:/srv/v3/build/.local/bin:/srv/v3/build/cargo/bin";
            let [group, verb] = args;
            for part in [
                format!("<string>org.hgl-ai.v3.{unit}-b</string>"),
                "<key>UserName</key><string>_build</string>".into(),
                "<key>WorkingDirectory</key><string>/srv/v3/build</string>".into(),
                format!(
                    "<array><string>/srv/v3/units/{unit}/bin/{unit}</string>\
                     <string>{group}</string><string>{verb}</string></array>"
                ),
                format!("<string>/srv/v3/build/services/{unit}.toml</string>"),
                "<key>HGL_AI_CAP</key><string>/srv/v3/build/.local/bin/v3/bin/cap</string>".into(),
                "<key>CARGO_HOME</key><string>/srv/v3/build/cargo</string>".into(),
                format!("<key>PATH</key><string>{path}</string>"),
                format!("<key>ExitTimeOut</key><integer>{exit}</integer>"),
            ] {
                assert!(plist.contains(&part), "{unit}: {part}\n{plist}");
            }
            assert!(!plist.contains("SessionCreate"));
        }
        // The part of the build home gives the digests of the plan's workers, and no other.
        let part = |names: &[&str]| Part {
            user: "_build".into(),
            uid: 472,
            home: "/srv/v3/build".into(),
            programs: names
                .iter()
                .map(|n| (n.to_string(), digest(b"1")))
                .collect(),
        };
        let given = |plan: &Plan, names: &[&str]| {
            let programs = plan.of_build(&part(names)).map_err(|e| e.to_string())?;
            Ok::<_, String>(programs.into_keys().collect::<Vec<_>>())
        };
        assert_eq!(given(&plan, &WORKERS).unwrap(), ["builder", "tester"]);
        plan.tester = None;
        assert_eq!(given(&plan, &WORKERS).unwrap(), ["builder"]);
        for name in [DEPLOY, BRIDGE] {
            let e = given(&plan, &["builder", name]).unwrap_err();
            assert!(e.contains(&format!("build.programs has {name}")), "{e}");
        }

        // No right for the login that runs builds.
        let rules = text("rules");
        let rows = rules.lines().filter(|l| !l.starts_with("# "));
        assert_eq!(rows.clone().count(), 3 * 9 + 4 + 1);
        assert!(rows.into_iter().all(|l| l.starts_with("#471 ALL=(root)")));

        type Change = fn(&mut Plan, &mut Facts);
        let cases: [(Change, &str); 6] = [
            (|_, f| f.build = None, "together with [build]"),
            (
                |p, _| (p.builder, p.tester) = (None, None),
                "together with [build]",
            ),
            (|_, f| f.build.as_mut().unwrap().uid = 471, "another login"),
            (
                |_, f| f.build.as_mut().unwrap().home = "/srv/other/build".into(),
                "beside this one",
            ),
            (
                |_, f| f.build.as_mut().unwrap().user = "$(id)".into(),
                "invalid account",
            ),
            (
                |_, f| drop(f.programs.remove("tester")),
                "stage tester first",
            ),
        ];
        for (change, why) in cases {
            let mut facts = super::tests::facts("/srv/v3", "bridge 1", "deploy 1");
            let mut plan = super::tests::plan("/srv/reviewed/helper", &digest(b"helper"));
            with_workers(&mut plan, &mut facts);
            change(&mut plan, &mut facts);
            let e = plan.render(&facts).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    /// hgl-ai#7292
    #[test]
    fn a_command_gets_a_place_without_a_pair_and_the_words_for_one() {
        let mut facts = facts("/srv/v3", "bridge 1", "deploy 1");
        let mut plan = plan("/srv/reviewed/helper", &digest(b"helper"));
        with_commands(&mut plan, &mut facts);
        let script = plan.render(&facts).unwrap();
        assert!(!script.contains("=@") && !script.contains(" @"), "{script}");
        assert!(script.contains("services='bridge'\ncommands='roles tree'\n"));
        let text = |name: &str| {
            let from = format!("    {name}) printf %s '");
            between(&script, &from, "'\n        ;;\n").to_owned()
        };
        let profile = "deploy_user _seat\nbinary /srv/v3/units/tree/bin/tree\n\
                       stage /srv/v3/units/tree/stage\n";
        assert_eq!(text("tree/profile"), profile);
        for name in ["labels", "service-user", "manager_seconds", "a.plist"] {
            assert!(!script.contains(&format!("    tree/{name})")), "{name}");
        }
        let held = "release=0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d \
                    held='bin/tree units/tree' ;;";
        assert!(script.contains(held), "{script}");
        let rules = text("rules");
        let of = |name: &str| {
            let helper = format!("/{name}/hgl-ai-deploy ");
            let words = rules.lines().filter_map(|l| Some(l.split_once(&helper)?.1));
            words.map(str::to_owned).collect::<Vec<_>>()
        };
        assert_eq!(of("tree"), of(DEPLOY));
        assert_eq!(of("tree").len(), 4);
        assert_eq!(of(BRIDGE).len(), 9);

        plan.commands.insert("usage".into(), ONE.into());
        let why = plan.render(&facts).unwrap_err().to_string();
        assert!(why.contains("commands has usage"), "{why}");
        plan.commands.remove("usage");
        facts.files.remove("tree");
        let why = plan.render(&facts).unwrap_err().to_string();
        assert!(why.contains("stage tree first"), "{why}");
    }

    #[test]
    fn a_plan_with_a_wrong_figure_path_or_release_prints_nothing() {
        let facts = facts("/srv/v3", "", "");
        let sha = digest(b"helper");
        type Change = fn(&mut Plan);
        let cases: [(Change, &str); 9] = [
            (|p| p.bridge = Some("1.2".into()), "COMMIT.BUILD"),
            (|p| p.git_dir = "/opt/$(id)".into(), "absolute path"),
            (|p| p.helper.path = "/srv/../x".into(), "absolute path"),
            (|p| p.helper.sha256 = "0".into(), "helper.sha256"),
            (|p| p.reboot.path = "reboot".into(), "absolute path"),
            (|p| p.reboot.sha256 = "0".into(), "reboot.sha256"),
            (|p| p.bridge_exit_seconds = 0, "bridge_exit_seconds"),
            (|p| p.verify_seconds = 0, "verify_seconds"),
            (|p| p.manager_seconds = 100_000, "manager_seconds"),
        ];
        for (change, why) in cases {
            let mut plan = plan("/srv/reviewed/helper", &sha);
            change(&mut plan);
            let e = plan.render(&facts).unwrap_err().to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn the_staged_agent_has_to_know_the_places_that_root_makes() {
        let unit = |name: &str, service: bool| {
            let dir = format!("/srv/v3/units/{name}");
            format!(
                "[deploy.agent.units.{name}]\nhelper='{dir}/hgl-ai-deploy'\nstage='{dir}/stage'\n\
                 binary='{dir}/bin/{name}'\nartifact='x'\nservice={service}\n"
            )
        };
        let head = "[deploy.agent]\nlock='/srv/v3/seat/work/agent.lock'\n";
        let good = format!("{head}{}{}", unit("bridge", true), unit("deploy", false));
        let lock = |text: &str| {
            let settings = toml::from_str(text).unwrap();
            agent_lock(&settings, "/srv/v3/seat", "/srv/v3/units").map_err(|e| e.to_string())
        };
        let at = "/srv/v3/seat/work/agent.lock";
        assert_eq!(lock(&good).unwrap(), (at.into(), vec!["bridge".into()]));
        // A Mac without a bridge, and one with the workers.
        let alone = format!("{head}{}", unit("deploy", false));
        assert_eq!(lock(&alone).unwrap().1, Vec::<String>::new());
        let all = format!("{good}{}{}", unit("builder", true), unit("tester", true));
        assert_eq!(lock(&all).unwrap().1, ["bridge", "builder", "tester"]);
        let commands = format!("{good}{}{}", unit("tree", false), unit("seat-agy", false));
        assert_eq!(lock(&commands).unwrap().1, ["bridge", "seat-agy", "tree"]);
        for (text, why) in [
            (
                format!("{head}{}", unit("bridge", true)),
                "must be deploy and any of",
            ),
            (
                format!("{good}{}", unit("usage", false)),
                "must be deploy and any of",
            ),
            (
                format!("{good}{}", unit("tree", true)),
                "units.tree.service",
            ),
            (
                format!("{good}{}", unit("builder", false)),
                "units.builder.service",
            ),
            (
                good.replace("bin/bridge", "bin/other"),
                "units.bridge.binary",
            ),
            (
                good.replace("service=false", "service=true"),
                "units.deploy.service",
            ),
            (
                good.replace("seat/work", "seats/work"),
                "belongs under this home",
            ),
        ] {
            let e = lock(&text).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
        }
        let reboot = |line: &str| {
            let settings = toml::from_str(&format!("[deploy.agent]\n{line}")).unwrap();
            calls_reboot(&settings, "/srv/v3/units").map_err(|e| e.to_string())
        };
        let wanted = "/srv/v3/units/deploy/hgl-ai-reboot";
        reboot(&format!("reboot='{wanted}'")).unwrap();
        for line in ["", "reboot='/srv/v3/units/deploy/other'"] {
            let e = reboot(line).unwrap_err();
            assert!(e.contains(&format!("must be {wanted}")), "{e}");
        }
    }
}

crate::integration_items!("src_mac_pairs.rs");
