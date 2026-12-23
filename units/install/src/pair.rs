//! `install pair UNIT [--back]`: move one unit from its single service to the pair that
//! deploy rolls, and back (hgl-ai#4069). Root has made the unit's protected directory
//! (`install pairs FILE`). All here is done by the service login: its own services, and
//! the fixed words of the helper that sudo lets it use.
use crate::client::{Host, Role, digest, installed_program, service_path};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// Each unit's protected directory is here, by its name.
pub const ROOT: &str = "/opt/hgl-v3/units";
pub const SLOTS: [&str; 2] = ["a", "b"];
/// Their old process works on beside the new one, for as long as its work takes.
pub const HANDS_OVER: [&str; 3] = ["bridge", "builder", "tester"];
/// It restarts by itself once its program is replaced, so it has a helper and no pair.
pub const ALONE: &str = "deploy";
const AGENT: &str = "deploy-agent";
const BACK: &str = "hgl-v3-deploy-agent-back.service";
/// What deploy's programs end with when they saw that they were replaced.
const REPLACED: i32 = 75;

/// `[limits.pair]` of a stage. The services have them from the next `install pair`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// How long a service of a pair may take until it is ready. 0: no limit.
    pub start_seconds: u32,
    /// How long one that hands over may take to end its work. 0: no limit.
    pub stop_seconds: u32,
    /// How long a service of deploy, which no helper starts, may take until it is ready.
    pub agent_start_seconds: u32,
    /// How long `install pair` waits for the service that it starts.
    pub wait_seconds: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}
impl Limits {
    pub const DEFAULT: Self = Self {
        start_seconds: 0,
        stop_seconds: 0,
        agent_start_seconds: 300,
        wait_seconds: 120,
    };
    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }
    pub fn validate(&self) -> Result<()> {
        for (name, figure) in [
            ("agent_start_seconds", self.agent_start_seconds),
            ("wait_seconds", self.wait_seconds),
        ] {
            ensure!(figure > 0, "limits.pair.{name} must be at least 1");
        }
        Ok(())
    }
    pub fn shown(&self) -> String {
        let or_none = |n: u32| match n {
            0 => "none".into(),
            n => format!("{n} s"),
        };
        format!(
            "start {} (start_seconds), stop {} (stop_seconds), deploy's own start {} s \
             (agent_start_seconds), wait {} s (wait_seconds), of [limits.pair]",
            or_none(self.start_seconds),
            or_none(self.stop_seconds),
            self.agent_start_seconds,
            self.wait_seconds
        )
    }
}
/// The figures that a stage names. The others stay as they are.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Figures {
    start_seconds: Option<u32>,
    stop_seconds: Option<u32>,
    agent_start_seconds: Option<u32>,
    wait_seconds: Option<u32>,
}
impl Figures {
    pub fn over(self, now: Limits) -> Limits {
        Limits {
            start_seconds: self.start_seconds.unwrap_or(now.start_seconds),
            stop_seconds: self.stop_seconds.unwrap_or(now.stop_seconds),
            agent_start_seconds: self.agent_start_seconds.unwrap_or(now.agent_start_seconds),
            wait_seconds: self.wait_seconds.unwrap_or(now.wait_seconds),
        }
    }
}

pub fn single(app: &str) -> String {
    format!("hgl-v3-{app}.service")
}
pub fn slot(app: &str, slot: &str) -> String {
    format!("hgl-v3-{app}-{slot}.service")
}

/// The words that a service's program gets.
pub fn arguments(app: &str) -> &'static str {
    match app {
        "builder" => " builder serve",
        "tester" => " test serve",
        "deploy" => " serve",
        AGENT => " agent",
        _ => "",
    }
}

fn unit_dir(home: &Path) -> PathBuf {
    home.join(".config/systemd/user")
}
fn there(path: PathBuf) -> bool {
    path.symlink_metadata().is_ok()
}
fn enabled(home: &Path, service: &str) -> bool {
    there(unit_dir(home).join("default.target.wants").join(service))
}

/// The service in which `app` runs here: the enabled slot of its pair, or its single
/// service. Of a pair that is down it is slot a.
pub fn label(home: &Path, app: &str) -> String {
    let slots = SLOTS.map(|s| slot(app, s));
    if let Some(slot) = slots.iter().find(|s| enabled(home, s)) {
        return slot.clone();
    }
    let single = single(app);
    let [a, _] = slots;
    if !enabled(home, &single) && there(unit_dir(home).join(&a)) {
        a
    } else {
        single
    }
}

pub fn in_use(home: &Path, app: &str) -> bool {
    label(home, app) != single(app)
}

/// Whether a slot of `app` is enabled, runs or is about to.
pub fn busy(home: &Path, app: &str, control: impl Fn(&[&str]) -> Result<String>) -> Result<bool> {
    if !in_use(home, app) {
        return Ok(false);
    }
    for slot in SLOTS.map(|s| slot(app, s)) {
        if enabled(home, &slot)
            || !idle(&control(&["show", "-p", "ActiveState", "--value", &slot])?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn idle(state: &str) -> bool {
    matches!(state, "inactive" | "failed")
}

/// To start `name`, which is enabled or not. A pair that is down needs its helper's word
/// on which slot is selected.
pub fn to_start(home: &Path, name: &str) -> Result<String> {
    let label = label(home, name);
    ensure!(
        label == single(name) || enabled(home, &label),
        "{name} is a pair that is down. Start it with: install pair {}",
        unit_of(name)
    );
    Ok(label)
}

pub fn unit_of(app: &str) -> &str {
    if app == AGENT { ALONE } else { app }
}

/// Which units can have a protected directory.
pub fn known(unit: &str) -> Result<()> {
    ensure!(
        !crate::hub::APART.contains(&unit),
        "{unit} has a login of its own, under which no agent runs. A helper that the hub's \
         login may use would end that. Its program stays with: install {unit} FILE"
    );
    ensure!(
        crate::hub::APPLICATIONS.contains(&unit) && unit != AGENT,
        "{unit} is no unit with a service"
    );
    Ok(())
}

/// `COMMIT.BUILD`, as the helper's journal has it.
pub fn is_release(text: &str) -> bool {
    let Some((commit, build)) = text.split_once('.') else {
        return false;
    };
    let digits = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let hex = |s: &str, n| {
        s.len() == n
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    hex(commit, 40)
        && matches!(build.split('-').collect::<Vec<_>>()[..],
            [day, time, id] if digits(day, 8) && digits(time, 6) && hex(id, 6))
}

/// What the service login does on its host.
pub trait Io {
    /// The login's user manager. No answer within `limit` is an error.
    fn control(&self, args: &[&str], limit: Option<Duration>) -> Result<String>;
    /// A verb of the unit's helper, as root.
    fn helper(&self, unit: &Unit, verb: &str) -> Result<String>;
}

pub struct Real<'a>(pub &'a Path);
impl Io for Real<'_> {
    fn control(&self, args: &[&str], limit: Option<Duration>) -> Result<String> {
        use crate::sys::{RealSystem, System};
        let out = RealSystem.run(&crate::linux::user_manager(self.0, args).time_limit(limit))?;
        ensure!(
            !out.timed_out,
            "systemctl --user {}: no end within {} s",
            args.join(" "),
            limit.unwrap_or_default().as_secs()
        );
        ensure!(out.ok(), "systemctl --user {} failed", args.join(" "));
        Ok(out.stdout.trim().to_owned())
    }

    /// Each verb has a limit of its own (`manager_seconds`), and `check` ends with us.
    fn helper(&self, unit: &Unit, verb: &str) -> Result<String> {
        let mut cmd = Command::new("/usr/bin/sudo");
        cmd.arg("-n")
            .arg("--")
            .arg(unit.helper())
            .stdin(Stdio::null());
        let mut held = None;
        match verb {
            "status" | "check" => {
                let (ours, theirs) = UnixStream::pair()?;
                cmd.arg("--supervised").stdin(OwnedFd::from(theirs));
                held = Some(ours);
            }
            "install" | "install-idle" => {
                let program = fs::File::open(&unit.program)?;
                program
                    .try_lock()
                    .map_err(|_| anyhow::anyhow!("the program of {} is in use", unit.name))?;
                cmd.arg("--reserved").stdin(program);
            }
            _ => (),
        }
        let out = cmd.arg(verb).output().context("cannot run sudo")?;
        drop(held);
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.lines().filter(|l| *l != "deploy: supervised");
        ensure!(
            out.status.success(),
            "the helper of {} refused `{verb}`: {}",
            unit.name,
            said.collect::<Vec<_>>().join(" ")
        );
        Ok(String::from_utf8(out.stdout)?)
    }
}

/// A unit's protected directory, and its services that are staged here.
pub struct Unit {
    pub name: String,
    pub dir: PathBuf,
    pub program: PathBuf,
    apps: Vec<&'static str>,
    hands_over: bool,
    home: PathBuf,
}

impl Unit {
    fn open(root: &Path, host: &Host, name: &str) -> Result<Self> {
        ensure!(
            host.role == Role::Hub,
            "a pair needs systemd, on the hub's host"
        );
        known(name)?;
        let settings = host.settings()?;
        let apps = crate::hub::APPLICATIONS.iter().copied();
        let apps: Vec<_> = apps
            .filter(|app| unit_of(app) == name && settings.program.contains_key(*app))
            .collect();
        ensure!(!apps.is_empty(), "{name} is not staged");
        for app in &apps {
            crate::plan::check_app(&host.home, &host.managed, app, true)?;
        }
        let dir = root.join(name);
        let profile = fs::read_to_string(dir.join("profile")).with_context(|| {
            format!(
                "{} is not there. Root makes it once: install pairs FILE",
                dir.display()
            )
        })?;
        let unit = Self {
            name: name.into(),
            program: dir.join("bin").join(name),
            dir,
            apps,
            hands_over: profile.lines().any(|l| l == "hands_over yes"),
            home: host.home.clone(),
        };
        let says = |key: &str, path: &Path| {
            let wanted = format!("{key} {}", path.display());
            profile.lines().any(|l| l == wanted)
        };
        ensure!(
            says("binary", &unit.program)
                && says("stage", &unit.dir.join("stage"))
                && profile
                    .lines()
                    .any(|l| l == format!("deploy_user {}", settings.user)),
            "the profile in {} is for another login or program",
            unit.dir.display()
        );
        Ok(unit)
    }

    fn helper(&self) -> PathBuf {
        self.dir.join("hgl-ai-deploy")
    }

    fn slots(&self) -> &'static [&'static str] {
        if self.name == ALONE {
            &SLOTS[..1]
        } else {
            &SLOTS
        }
    }

    fn base(&self) -> PathBuf {
        self.home.join(".local/share/hgl-v3")
    }

    fn settings(&self, app: &str) -> PathBuf {
        match app {
            "bridge" => self.base().join("bridge/host.toml"),
            _ => self.base().join(format!("services/{app}.toml")),
        }
    }

    /// The service file of one slot. It starts the protected program itself, so it states
    /// what the launcher of the single service sets.
    fn service(&self, app: &str, slot: &str, limits: &Limits) -> String {
        let within = |seconds| match seconds {
            0 => "infinity".to_owned(),
            n => n.to_string(),
        };
        let (mut head, mut more, mut env) = (String::new(), String::new(), String::new());
        let mut start = within(limits.start_seconds);
        if HANDS_OVER.contains(&app) || self.hands_over {
            // By default the stop signal also ends all that the service started, and
            // systemd kills what is left after 90 s.
            let stop = within(limits.stop_seconds);
            more += &format!("KillMode=mixed\nTimeoutStopSec={stop}\n");
        }
        if crate::requests::WORKERS.contains(&app) {
            let cap = self.home.join(".local/bin/v3/bin/cap");
            env += &format!("Environment=HGL_AI_CAP={}\n", cap.display());
        }
        if self.name == ALONE {
            // No helper starts it, so only systemd can end a start that takes too long.
            start = limits.agent_start_seconds.to_string();
            // Its own exit for a new program is no failure, or it would be put back.
            more += &format!("SuccessExitStatus={REPLACED}\nRestartForceExitStatus={REPLACED}\n");
        }
        if app == AGENT {
            head += &format!("OnFailure={BACK}\n");
        }
        let program = self.program.display();
        let of = match self.name.as_str() {
            ALONE => String::new(),
            _ => format!(", slot {slot} of its pair"),
        };
        format!(
            "# Written by hgl-ai install pair\n\
             [Unit]\nDescription=HGL v3 {app}{of}\nAfter=hgl-v3-nats.service\n\
             Conflicts={}\nConditionFileIsExecutable={program}\n{head}\n\
             [Service]\nType=notify\nUMask=0077\n\
             Environment=HGL_AI_HOST_FILE={}\n{env}Environment=PATH={}\n\
             ExecStart={program}{}\nTimeoutStartSec={start}\n{more}\
             Restart=on-failure\nRestartSec=10\n\
             StandardOutput=append:%h/.local/state/hgl-v3/logs/{app}.log\n\
             StandardError=append:%h/.local/state/hgl-v3/logs/{app}.log\n\n\
             [Install]\nWantedBy=default.target\n",
            single(app),
            self.settings(app).display(),
            service_path(&self.home),
            arguments(app),
        )
    }

    /// Started by systemd when deploy's agent failed. It puts the program back only if the
    /// agent was about to roll to the version that the helper now has. The agent writes
    /// that version beside its lock before it installs it, and removes the file.
    fn back(&self, lock: &Path) -> String {
        let agent = slot(AGENT, SLOTS[0]);
        let ctl = "/usr/bin/systemctl --user";
        let sudo = "/usr/bin/sudo -n --";
        let script = format!(
            "to=; read -r to 2>/dev/null <\"$$1\" || [ -n \"$$to\" ] || exit 0; \
             now=$$({sudo} \"$$2\" status) || exit 1; set -- \"$$2\" $$now; \
             case $$2 in installed|install) has=$$3 ;; rollback) has=$$5 ;; *) exit 1 ;; esac; \
             [ \"$$has\" = \"$$to\" ] || exit 0; {ctl} stop {agent}; \
             {sudo} \"$$1\" rollback || echo \"cannot put back $$to\"; {ctl} start --no-block {agent}"
        );
        format!(
            "# Written by hgl-ai install pair\n\
             [Unit]\nDescription=HGL v3 deploy: put back an agent that does not start\n\n\
             [Service]\nType=oneshot\nUMask=0077\n\
             ExecStart=/bin/sh -uc '{script}' back {}.rolling {}\n\
             StandardOutput=append:%h/.local/state/hgl-v3/logs/{AGENT}.log\n\
             StandardError=append:%h/.local/state/hgl-v3/logs/{AGENT}.log\n",
            lock.display(),
            self.helper().display(),
        )
    }

    /// Each service of the pair with its text.
    fn files(&self, host: &Host, limits: &Limits) -> Result<Vec<(String, String)>> {
        let mut files = vec![];
        for app in &self.apps {
            for s in self.slots() {
                files.push((slot(app, s), self.service(app, s, limits)));
            }
            if *app == AGENT {
                let lock = agent(host)?.context("deploy's agent has no settings")?;
                let lock = lock.get("lock").and_then(|v| v.as_str());
                let lock = lock.context("deploy's agent has no lock")?;
                let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
                ensure!(
                    lock.starts_with('/') && lock.bytes().all(plain),
                    "the path of the agent's lock has a character that a service cannot take"
                );
                files.push((BACK.into(), self.back(Path::new(lock))));
            }
        }
        Ok(files)
    }

    /// Write what differs. True if anything did.
    fn write(&self, host: &Host, limits: &Limits) -> Result<bool> {
        let mut changed = false;
        for (name, text) in self.files(host, limits)? {
            let path = unit_dir(&self.home).join(&name);
            ensure!(
                !there(path.with_extension("service.d")),
                "{name} has overrides, which this command does not know"
            );
            let old = host.managed.read(&path)?;
            if old.as_ref() != Some(&text) {
                host.managed.write(&path, &text, old.as_deref())?;
                changed = true;
            }
        }
        Ok(changed)
    }

    /// The release that the helper has, once no roll is under way.
    fn installed(&self, io: &impl Io) -> Result<String> {
        let said = io.helper(self, "status")?;
        let release = said
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("installed "));
        let release = release.filter(|r| is_release(r));
        Ok(release
            .with_context(|| format!("a roll of {} is not finished: {}", self.name, said.trim()))?
            .to_owned())
    }

    fn selected(&self, io: &impl Io) -> Result<&'static str> {
        if self.name == ALONE {
            return Ok(SLOTS[0]);
        }
        let said = io.helper(self, "selection")?;
        let said = said.trim();
        SLOTS
            .into_iter()
            .find(|s| *s == said)
            .with_context(|| format!("a roll of {} is under way: {said}", self.name))
    }

    /// The agent reads the helper's journal while it serves the unit, so it serves it only
    /// while the pair is in use.
    fn unserved(&self, host: &Host, when: &str) -> Result<()> {
        let served = agent(host)?
            .and_then(|a| a.get("units")?.as_table().cloned())
            .is_some_and(|units| units.contains_key(&self.name));
        ensure!(
            !served,
            "deploy's agent rolls {0} already. Take {0} out of its settings {when}, and restart it",
            self.name
        );
        Ok(())
    }

    fn staged(&self) -> Result<Vec<u8>> {
        let mut found: Option<Vec<u8>> = None;
        for app in &self.apps {
            let bytes = installed_program(&self.base().join("services/bin").join(app))?;
            ensure!(
                found.as_ref().is_none_or(|old| *old == bytes),
                "the services of {} have two programs. Stage them from one build first",
                self.name
            );
            found = Some(bytes);
        }
        found.context("nothing is staged")
    }

    /// Bring the protected program to the staged one, while nothing runs from it.
    fn fill(&self, io: &impl Io, release: Option<&str>) -> Result<()> {
        let program = self.staged()?;
        let has = fs::read(&self.program)?;
        let now = self.installed(io)?;
        if program == has && release.is_none_or(|r| r == now) {
            return Ok(());
        }
        let release = release.with_context(|| {
            format!(
                "the staged program of {} is not the one that root installed ({now}). Name its \
                 commit and build: install pair {} --release COMMIT.BUILD",
                self.name, self.name
            )
        })?;
        ensure!(
            release != now,
            "{release} is installed already, with another program than the staged one"
        );
        let stage = self.dir.join("stage");
        for (name, bytes) in [
            ("program", &program[..]),
            ("commit", format!("{release}\n").as_bytes()),
        ] {
            // The helper takes one owner's plain file, and never a link.
            let tmp = stage.join(format!(".{name}"));
            fs::write(&tmp, bytes)?;
            fs::rename(&tmp, stage.join(name))?;
        }
        let said = io.helper(self, "check")?;
        ensure!(
            said.lines().next() == Some(&digest(&program))
                && said.lines().nth(1) == Some(&format!("checked {release} over {now}")),
            "the helper checked something else"
        );
        // Nothing starts deploy's program before the switch, so it needs no idle pair.
        io.helper(
            self,
            if self.name == ALONE {
                "install"
            } else {
                "install-idle"
            },
        )?;
        ensure!(
            self.installed(io)? == release,
            "the helper installed something else"
        );
        report!("{}: {release} is installed over {now}", self.name);
        Ok(())
    }

    fn state(&self, io: &impl Io, service: &str) -> Result<String> {
        io.control(&["show", "-p", "ActiveState", "--value", service], None)
    }

    fn stop(&self, io: &impl Io, service: &str) -> Result<()> {
        io.control(&["disable", "--now", service], None)?;
        // One that ended with an error is no idle slot.
        if self.state(io, service)? == "failed" {
            io.control(&["reset-failed", service], None)?;
        }
        Ok(())
    }

    /// Start what `install pair` found. What it started is not ready, so it has no work
    /// that is worth a wait, and one that hands over has no limit for its end.
    fn restore(&self, io: &impl Io, apps: &[&str], ran: &[&str]) -> Result<()> {
        for app in apps {
            for s in self.slots() {
                let service = slot(app, s);
                io.control(&["--no-block", "stop", &service], None)?;
                // It fails if nothing is left to kill.
                let kill = ["kill", "--signal=SIGKILL", "--kill-whom=all", &service];
                let _ = io.control(&kill, None);
                self.stop(io, &service)?;
            }
        }
        for app in ran {
            io.control(&["enable", "--now", &single(app)], None)?;
        }
        Ok(())
    }
}

/// `[deploy.agent]` of the staged agent.
fn agent(host: &Host) -> Result<Option<toml::Table>> {
    let path = host.base.join(format!("services/{AGENT}.toml"));
    if !there(path.clone()) {
        return Ok(None);
    }
    let text = host.managed.read(&path)?.unwrap_or_default();
    let table: toml::Table = toml::from_str(&text)
        .map_err(|_| anyhow::anyhow!("the settings of deploy's agent are no TOML"))?;
    let agent = table.get("deploy").and_then(|d| d.get("agent"));
    Ok(agent.and_then(|a| a.as_table()).cloned())
}

/// Move `name` to its pair, or bring a pair up to date with its settings.
pub fn switch(
    root: &Path,
    host: &Host,
    name: &str,
    release: Option<&str>,
    io: &impl Io,
) -> Result<()> {
    ensure!(
        release.is_none_or(is_release),
        "a release is COMMIT.BUILD, 40 hex digits and the builder's ID of the build"
    );
    let unit = Unit::open(root, host, name)?;
    let limits = host.limits().pair;
    report!("{name}: {}", limits.shown());
    let home = &host.home;
    // An interrupted run can have moved some of its services, or enabled one and no more.
    let mut todo = vec![];
    for app in &unit.apps {
        let label = label(home, app);
        if !enabled(home, &label) || label == single(app) || idle(&unit.state(io, &label)?) {
            todo.push(*app);
        }
    }
    if todo.is_empty() {
        ensure!(
            release.is_none(),
            "{name} runs as a pair already. Deploy rolls its program"
        );
        if unit.write(host, &limits)? {
            io.control(&["daemon-reload"], None)?;
            report!("{name}: its services have the new settings, without a restart");
        }
        report!("{name} runs as a pair already");
        return ready(&unit, io);
    }
    unit.unserved(host, "until it is a pair")?;
    let slot_now = unit.selected(io)?;
    for app in &todo {
        for s in unit.slots() {
            let service = slot(app, s);
            if !there(unit_dir(home).join(&service)) {
                continue;
            }
            ensure!(
                idle(&unit.state(io, &service)?),
                "{service} runs, but is not enabled. Stop it first"
            );
            unit.stop(io, &service)?;
        }
    }
    unit.write(host, &limits)?;
    io.control(&["daemon-reload"], None)?;
    if todo.len() == unit.apps.len() {
        unit.fill(io, release)?;
    }

    // From here on a failure starts the single services again.
    let mut ran = vec![];
    for app in &todo {
        let service = single(app);
        if enabled(home, &service) || !idle(&unit.state(io, &service)?) {
            ran.push(*app);
        }
    }
    let change = || -> Result<()> {
        for app in &ran {
            unit.stop(io, &single(app))?;
        }
        for app in &todo {
            let service = slot(app, slot_now);
            io.control(&["enable", &service], None)?;
            let limit = Duration::from_secs(limits.wait_seconds.into());
            io.control(&["start", &service], Some(limit))
                .with_context(|| {
                    format!(
                        "{service} is not ready. Its log is .local/state/hgl-v3/logs/{app}.log \
                         (limits.pair.wait_seconds)"
                    )
                })?;
            report!("{app} runs as {service}");
        }
        Ok(())
    };
    if let Err(why) = change() {
        return Err(match unit.restore(io, &todo, &ran) {
            Ok(()) if ran.is_empty() => why.context("the pair is stopped again"),
            Ok(()) => why.context("the single service runs again"),
            Err(e) => why.context(format!(
                "GOING BACK FAILED TOO: {e:#}. Look at: systemctl --user list-units 'hgl-v3-{name}*'"
            )),
        });
    }
    ready(&unit, io)?;
    report!("next: give {name} to deploy's agent, in [deploy.agent.units.{name}], and restart it");
    Ok(())
}

fn ready(unit: &Unit, io: &impl Io) -> Result<()> {
    let said = io.helper(unit, "verify")?;
    ensure!(
        said.lines().last() == Some("ready to roll"),
        "the helper does not say that {} is ready to roll",
        unit.name
    );
    for line in said.lines() {
        report!("  {line}");
    }
    Ok(())
}

/// Move `name` from its pair to its single service, with the program that it has now.
pub fn back(root: &Path, host: &mut Host, name: &str, io: &impl Io) -> Result<()> {
    let unit = Unit::open(root, host, name)?;
    // Its files go last, so what is left of them is a way back that was cut off.
    let left = |app: &&str| there(unit_dir(&host.home).join(slot(app, SLOTS[0])));
    ensure!(unit.apps.iter().any(left), "{name} is no pair here");
    unit.unserved(host, "first")?;
    let release = unit.installed(io)?;
    let now = unit.selected(io)?;
    for app in &unit.apps {
        for s in unit.slots().iter().filter(|s| **s != now) {
            let service = slot(app, s);
            ensure!(
                idle(&unit.state(io, &service)?),
                "{service} still finishes its work. Go back when it has ended"
            );
        }
    }
    let program = fs::read(&unit.program)?;
    if unit.staged()? != program {
        host.adopt_program(&unit.apps, &unit.program, &digest(&program))?;
        report!("{name}: the single service has {release} now");
    }
    for app in &unit.apps {
        for s in unit.slots() {
            unit.stop(io, &slot(app, s))?;
        }
        let service = single(app);
        io.control(&["enable", "--now", &service], None)?;
        ensure!(
            unit.state(io, &service)? == "active",
            "{service} does not run. Its log is .local/state/hgl-v3/logs/{app}.log"
        );
    }
    // Without these files it is no pair any more.
    let limits = host.limits().pair;
    for (service, _) in unit.files(host, &limits)? {
        let path = unit_dir(&host.home).join(service);
        if there(path.clone()) {
            host.managed.remove_temp(&path)?;
        }
    }
    io.control(&["daemon-reload"], None)?;
    report!("{name} runs as its single service");
    Ok(())
}

/// The state of the pair in words, for doctor.
pub fn shown(service: &str, app: &str) -> Option<String> {
    let of = SLOTS.into_iter().find(|s| slot(app, s) == service)?;
    Some(match unit_of(app) {
        ALONE => "from its protected program".into(),
        _ => format!("slot {of} of its pair"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::symlink;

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
        let lander = unit("lander", &["lander"], false).service("lander", "b", &limits);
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
            ..limits
        };
        let builder = unit("builder", &["builder"], true).service("builder", "a", &limits);
        for line in [
            "Environment=HGL_AI_CAP=/home/svc/.local/bin/v3/bin/cap",
            "ExecStart=/opt/hgl-v3/units/builder/bin/builder builder serve",
            "KillMode=mixed",
            "TimeoutStopSec=7200",
            "TimeoutStartSec=60",
        ] {
            assert!(has(&builder, line), "{line} in {builder}");
        }
        let bridge = unit("bridge", &["bridge"], true).service("bridge", "a", &limits);
        let file = "Environment=HGL_AI_HOST_FILE=/home/svc/.local/share/hgl-v3/bridge/host.toml";
        assert!(has(&bridge, file), "{bridge}");

        // Deploy's two services end by themselves for a new program. Only the agent is put
        // back, for `serve` rolls nothing.
        let deploy = unit("deploy", &["deploy", "deploy-agent"], false);
        for (app, words, start, back) in [
            ("deploy", "serve", "30", false),
            ("deploy-agent", "agent", "30", true),
        ] {
            let text = deploy.service(app, "a", &limits);
            for line in [
                &format!("ExecStart=/opt/hgl-v3/units/deploy/bin/deploy {words}"),
                &format!("TimeoutStartSec={start}"),
                "SuccessExitStatus=75",
                "RestartForceExitStatus=75",
            ] {
                assert!(has(&text, line), "{line} in {text}");
            }
            assert_eq!(has(&text, &format!("OnFailure={BACK}")), back);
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
        assert!(!busy(home, "state", |_| panic!("no pair to ask")).unwrap());

        // In the middle of a move both are enabled. The pair is what a start would take.
        on(&b);
        assert_eq!(label(home, "state"), b);
        off(&single);
        assert_eq!(to_start(home, "state").unwrap(), b);
        assert!(busy(home, "state", state("inactive")).unwrap());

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
        assert!(own("wait=1").is_err());
    }
}
