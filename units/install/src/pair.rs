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
    /// How long putting the agent's version before back may take, and the agent's own end.
    pub agent_back_seconds: u32,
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
        agent_back_seconds: 300,
        wait_seconds: 120,
    };
    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }
    pub fn validate(&self) -> Result<()> {
        for (name, figure) in [
            ("agent_start_seconds", self.agent_start_seconds),
            ("agent_back_seconds", self.agent_back_seconds),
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
             (agent_start_seconds), its agent's way back {} s (agent_back_seconds), wait {} s \
             (wait_seconds), of [limits.pair]",
            or_none(self.start_seconds),
            or_none(self.stop_seconds),
            self.agent_start_seconds,
            self.agent_back_seconds,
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
    agent_back_seconds: Option<u32>,
    wait_seconds: Option<u32>,
}
impl Figures {
    pub fn over(self, now: Limits) -> Limits {
        Limits {
            start_seconds: self.start_seconds.unwrap_or(now.start_seconds),
            stop_seconds: self.stop_seconds.unwrap_or(now.stop_seconds),
            agent_start_seconds: self.agent_start_seconds.unwrap_or(now.agent_start_seconds),
            agent_back_seconds: self.agent_back_seconds.unwrap_or(now.agent_back_seconds),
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

/// The slot of `app` that runs or is about to. A move that was cut off can have left one
/// that is not enabled yet.
fn live(
    home: &Path,
    app: &str,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<Option<String>> {
    for slot in SLOTS.map(|s| slot(app, s)) {
        if there(unit_dir(home).join(&slot))
            && !idle(&control(&["show", "-p", "ActiveState", "--value", &slot])?)
        {
            return Ok(Some(slot));
        }
    }
    Ok(None)
}

/// Whether a slot of `app` is enabled, runs or is about to.
pub fn busy(home: &Path, app: &str, control: impl Fn(&[&str]) -> Result<String>) -> Result<bool> {
    Ok(SLOTS.iter().any(|s| enabled(home, &slot(app, s))) || live(home, app, control)?.is_some())
}

/// The service to stop, so that nothing of `app` runs. Its two sides exclude each other.
pub fn to_stop(
    home: &Path,
    app: &str,
    control: impl Fn(&[&str]) -> Result<String>,
) -> Result<String> {
    if let Some(slot) = live(home, app, &control)? {
        return Ok(slot);
    }
    // On a way back that was cut off the single service runs and the slot is enabled.
    let single = single(app);
    let label = label(home, app);
    if label != single
        && !idle(&control(&[
            "show",
            "-p",
            "ActiveState",
            "--value",
            &single,
        ])?)
    {
        return Ok(single);
    }
    Ok(label)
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
    fn service(&self, app: &str, slot: &str, limits: &Limits, lock: Option<&str>) -> String {
        let within = |seconds| match seconds {
            0 => "infinity".to_owned(),
            n => n.to_string(),
        };
        let (mut more, mut env) = (String::new(), String::new());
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
        if let Some(lock) = lock {
            more += &self.back(lock, limits);
        }
        let program = self.program.display();
        let of = match self.name.as_str() {
            ALONE => String::new(),
            _ => format!(", slot {slot} of its pair"),
        };
        format!(
            "# Written by hgl-ai install pair\n\
             [Unit]\nDescription=HGL v3 {app}{of}\nAfter=hgl-v3-nats.service\n\
             Conflicts={}\nConditionFileIsExecutable={program}\n\n\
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

    /// What systemd runs each time deploy's agent failed, before it starts it again. So the
    /// agent is down meanwhile, and starts again whatever becomes of this: if it was cut off
    /// or refused, the next failure repeats it. It puts the program back only if the agent
    /// was about to roll to the version that the helper now has. The agent writes that
    /// version beside its lock before it installs it, and removes the file.
    fn back(&self, lock: &str, limits: &Limits) -> String {
        let sudo = "/usr/bin/sudo -n --";
        let script = format!(
            "[ \"$$SERVICE_RESULT\" != success ] || exit 0; \
             to=; read -r to 2>/dev/null <\"$$1\" || [ -n \"$$to\" ] || exit 0; \
             now=$$({sudo} \"$$2\" status) || exit 1; set -- \"$$2\" $$now; \
             case $$2 in installed|install) has=$$3 ;; rollback) has=$$5 ;; *) exit 1 ;; esac; \
             [ \"$$has\" = \"$$to\" ] || exit 0; \
             {sudo} \"$$1\" rollback || {{ echo \"cannot put back $$to\"; exit 1; }}"
        );
        format!(
            "ExecStopPost=/bin/sh -uc '{script}' back {lock}.rolling {}\nTimeoutStopSec={}\n",
            self.helper().display(),
            limits.agent_back_seconds,
        )
    }

    /// Each service of the pair with its text.
    fn files(&self, host: &Host, limits: &Limits) -> Result<Vec<(String, String)>> {
        let mut files = vec![];
        for app in &self.apps {
            let settings = match *app {
                AGENT => Some(agent(host)?.context("deploy's agent has no settings")?),
                _ => None,
            };
            let lock = match &settings {
                Some(agent) => {
                    let lock = agent.get("lock").and_then(|v| v.as_str());
                    let lock = lock.context("deploy's agent has no lock")?;
                    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
                    ensure!(
                        lock.starts_with('/') && lock.bytes().all(plain),
                        "the path of the agent's lock has a character that a service cannot take"
                    );
                    Some(lock)
                }
                None => None,
            };
            for s in self.slots() {
                files.push((slot(app, s), self.service(app, s, limits, lock)));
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
    fn fill(&self, io: &impl Io, release: Option<&str>, runs: bool) -> Result<()> {
        let program = self.staged()?;
        let has = fs::read(&self.program)?;
        let now = self.installed(io)?;
        if program == has && release.is_none_or(|r| r == now) {
            return Ok(());
        }
        ensure!(
            !runs,
            "{} runs already from its protected program, which is not the staged one. Stop it \
             first, or repeat the release that it has",
            self.name
        );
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

    /// Not for the next boot either.
    fn stop(&self, io: &impl Io, service: &str) -> Result<()> {
        io.control(&["disable", service], None)?;
        self.halt(io, service)
    }

    /// An enabled service stays so. It is what a boot in the middle of a move starts.
    fn halt(&self, io: &impl Io, service: &str) -> Result<()> {
        io.control(&["stop", service], None)?;
        // One that ended with an error is no idle slot.
        if self.state(io, service)? == "failed" {
            io.control(&["reset-failed", service], None)?;
        }
        Ok(())
    }

    /// Which of `apps` had their service running, or enabled for the next boot. Each is
    /// enabled from here on, until the other side of the move has proved itself. So it comes
    /// back with a boot, and a run after one that was cut off knows of it.
    fn keep<'a>(
        &self,
        io: &impl Io,
        apps: &[&'a str],
        service: impl Fn(&str) -> String,
    ) -> Result<Vec<&'a str>> {
        let mut ran = vec![];
        for app in apps {
            let service = service(app);
            let on = enabled(&self.home, &service);
            if !on && idle(&self.state(io, &service)?) {
                continue;
            }
            if !on {
                io.control(&["enable", &service], None)?;
            }
            ran.push(*app);
        }
        Ok(ran)
    }

    /// systemd refuses the sixth start in ten seconds, by default. A way back starts anew. If
    /// this fails, the start says more.
    fn again(&self, io: &impl Io, service: &str) {
        let _ = io.control(&["reset-failed", service], None);
    }

    fn start(&self, io: &impl Io, app: &str, slot_now: &str, limits: &Limits) -> Result<()> {
        let service = slot(app, slot_now);
        let limit = Duration::from_secs(limits.wait_seconds.into());
        io.control(&["start", &service], Some(limit))
            .with_context(|| {
                format!(
                    "{service} is not ready. Its log is .local/state/hgl-v3/logs/{app}.log \
                     (limits.pair.wait_seconds)"
                )
            })?;
        Ok(())
    }

    /// The pair is in use: a boot no longer has a single service to start.
    fn settle(&self, io: &impl Io) -> Result<()> {
        for service in self.apps.iter().map(|app| single(app)) {
            if enabled(&self.home, &service) {
                io.control(&["disable", &service], None)
                    .with_context(|| format!("{service} is still enabled. Run this again"))?;
            }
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
            let service = single(app);
            self.again(io, &service);
            io.control(&["enable", "--now", &service], None)?;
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
        ready(&unit, io, |app| label(home, app))?;
        return unit.settle(io);
    }
    unit.unserved(host, "until it is a pair")?;
    let slot_now = unit.selected(io)?;
    // A run that was cut off can have started a slot that it did not enable any more. It can
    // have work by now, so it is not started again.
    let mut left = vec![];
    for app in &todo {
        for s in unit.slots() {
            let service = slot(app, s);
            if !there(unit_dir(home).join(&service)) {
                continue;
            }
            if idle(&unit.state(io, &service)?) {
                unit.stop(io, &service)?;
                continue;
            }
            ensure!(
                *s == slot_now,
                "{service} runs, but the helper has selected the other slot. Stop it first"
            );
            left.push(*app);
        }
    }
    unit.write(host, &limits)?;
    io.control(&["daemon-reload"], None)?;
    if todo.len() == unit.apps.len() {
        unit.fill(io, release, !left.is_empty())?;
    }

    // From here on a failure starts the single services again.
    let ran = unit.keep(io, &todo, single)?;
    let change = || -> Result<()> {
        for app in &ran {
            unit.halt(io, &single(app))?;
        }
        for app in &todo {
            unit.start(io, app, slot_now, &limits)?;
        }
        ready(&unit, io, |app| {
            if todo.contains(&app) {
                slot(app, slot_now)
            } else {
                label(home, app)
            }
        })?;
        for app in &todo {
            let service = slot(app, slot_now);
            io.control(&["enable", &service], None)?;
            report!("{app} runs as {service}");
        }
        Ok(())
    };
    if let Err(why) = change() {
        let works = |app: &&str| {
            let state = unit.state(io, &slot(app, slot_now));
            left.contains(app) && state.is_ok_and(|s| s == "active")
        };
        if todo.iter().all(works) {
            return Err(why.context(format!(
                "{name} runs on in the slot that an earlier run started. Run this again"
            )));
        }
        return Err(match unit.restore(io, &todo, &ran) {
            Ok(()) if ran.is_empty() => why.context("the pair is stopped again"),
            Ok(()) => why.context("the single service runs again"),
            Err(e) => why.context(failed_too(name, &e)),
        });
    }
    unit.settle(io)?;
    report!("next: give {name} to deploy's agent, in [deploy.agent.units.{name}], and restart it");
    Ok(())
}

fn failed_too(name: &str, e: &anyhow::Error) -> String {
    format!("GOING BACK FAILED TOO: {e:#}. Look at: systemctl --user list-units 'hgl-v3-{name}*'")
}

/// The helper says so, and each `service` still runs. Of deploy the helper knows no service.
fn ready(unit: &Unit, io: &impl Io, service: impl Fn(&str) -> String) -> Result<()> {
    let said = io.helper(unit, "verify")?;
    ensure!(
        said.lines().last() == Some("ready to roll"),
        "the helper does not say that {} is ready to roll",
        unit.name
    );
    for app in &unit.apps {
        let service = service(app);
        ensure!(
            unit.state(io, &service)? == "active",
            "{service} got ready and does not run any more. Its log is \
             .local/state/hgl-v3/logs/{app}.log"
        );
    }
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
    let limits = host.limits().pair;
    let program = fs::read(&unit.program)?;
    let same = unit.staged().is_ok_and(|staged| staged == program);
    // Also if it is the same: a run that was cut off can have left some of the services with
    // it, or all of them and no record.
    host.adopt_program(&unit.apps, &unit.program, &digest(&program))?;
    if !same {
        report!("{name}: the single service has {release} now");
    }
    // From here on a failure starts the selected slot again.
    let ran = unit.keep(io, &unit.apps, |app| slot(app, now))?;
    let change = || -> Result<()> {
        for app in &ran {
            unit.halt(io, &slot(app, now))?;
        }
        for app in &unit.apps {
            let service = single(app);
            io.control(&["start", &service], None)?;
            ensure!(
                unit.state(io, &service)? == "active",
                "{service} does not run. Its log is .local/state/hgl-v3/logs/{app}.log"
            );
        }
        for app in &unit.apps {
            io.control(&["enable", &single(app)], None)?;
        }
        Ok(())
    };
    if let Err(why) = change() {
        let restore = || -> Result<()> {
            for app in &ran {
                unit.stop(io, &single(app))?;
                unit.again(io, &slot(app, now));
                unit.start(io, app, now, &limits)?;
            }
            Ok(())
        };
        return Err(match restore() {
            Ok(()) if ran.is_empty() => why,
            Ok(()) => why.context("the pair runs again"),
            Err(e) => why.context(failed_too(name, &e)),
        });
    }
    for app in &unit.apps {
        for s in unit.slots() {
            unit.stop(io, &slot(app, s))?;
        }
    }
    // Without these files it is no pair any more. Slot a goes last, by which a run after one
    // that was cut off knows it.
    for (service, _) in unit.files(host, &limits)?.into_iter().rev() {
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
mod tests;
