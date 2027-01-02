//! `install pair UNIT [--back]`: move one unit from its single service to the pair that
//! deploy rolls, and back (hgl-ai#4069). Root has made the unit's protected directory
//! (`install pairs FILE`). All here is done by the service login: its own services, and
//! the fixed words of the helper that sudo lets it use. A unit without a service goes to its
//! place the same way ([`command`]).
use crate::{
    client::{Host, Role, digest, installed_program, mac, service_path},
    sys::Output,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::{
        fd::OwnedFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

mod command;
pub use command::{in_place, launched, launcher};

/// Each unit's protected directory is here, by its name. Not on a Mac, see [`root`].
pub const ROOT: &str = "/opt/hgl-v3/units";
pub const SLOTS: [&str; 2] = ["a", "b"];
/// Their old process works on beside the new one, for as long as its work takes.
/// State serves on until its standby has read the history (hgl-ai#8528).
pub const HANDS_OVER: [&str; 4] = ["bridge", "builder", "tester", "state"];
/// It hands nothing over, but ends the push in work before it releases its lease (hgl-ai#7337).
const LANDER: &str = "lander";
/// Seconds that systemd gives the lander's stop. It reads `[kit] stop_for` again at the signal,
/// so this covers the most that the kit takes, 3600, then the lander's own 20 and some to end.
const LANDER_STOP: u32 = 3660;
/// It restarts by itself once its program is replaced, so it has a helper and no pair.
pub const ALONE: &str = "deploy";
/// Units without a service: each turn or call starts their program anew, by a launcher of the
/// login that starts the one in the protected directory (hgl-ai#7287).
pub const COMMANDS: [&str; 8] = [
    "roles",
    "tree",
    "cap",
    "checks",
    "cli",
    "seat-claude",
    "seat-codex",
    "seat-agy",
];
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
    /// How long a slot that did not get ready may take to end, before it is killed.
    pub unready_seconds: u32,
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
        unready_seconds: 3600,
    };
    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }
    pub fn validate(&self) -> Result<()> {
        for (name, figure) in [
            ("agent_start_seconds", self.agent_start_seconds),
            ("agent_back_seconds", self.agent_back_seconds),
            ("wait_seconds", self.wait_seconds),
            ("unready_seconds", self.unready_seconds),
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
             (wait_seconds), the end of a slot that did not get ready {} s (unready_seconds), \
             of [limits.pair]",
            or_none(self.start_seconds),
            or_none(self.stop_seconds),
            self.agent_start_seconds,
            self.agent_back_seconds,
            self.wait_seconds,
            self.unready_seconds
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
    unready_seconds: Option<u32>,
}
impl Figures {
    pub fn over(self, now: Limits) -> Limits {
        Limits {
            start_seconds: self.start_seconds.unwrap_or(now.start_seconds),
            stop_seconds: self.stop_seconds.unwrap_or(now.stop_seconds),
            agent_start_seconds: self.agent_start_seconds.unwrap_or(now.agent_start_seconds),
            agent_back_seconds: self.agent_back_seconds.unwrap_or(now.agent_back_seconds),
            wait_seconds: self.wait_seconds.unwrap_or(now.wait_seconds),
            unready_seconds: self.unready_seconds.unwrap_or(now.unready_seconds),
        }
    }
}

/// Where root keeps the protected directories of this host.
pub fn root(host: &Host) -> Result<PathBuf> {
    match host.role {
        Role::Seat => mac::units(&host.home),
        _ => Ok(ROOT.into()),
    }
}

pub fn single(app: &str) -> String {
    format!("hgl-v3-{app}.service")
}
pub fn slot(app: &str, slot: &str) -> String {
    format!("hgl-v3-{app}-{slot}.service")
}

/// Whether the unit is a pair, whose helper has a manager and knows two slots.
pub fn slotted(unit: &str) -> bool {
    unit != ALONE && !COMMANDS.contains(&unit)
}

pub fn slots(unit: &str) -> &'static [&'static str] {
    if unit == ALONE { &SLOTS[..1] } else { &SLOTS }
}

/// The words that a service's program gets.
pub fn arguments(app: &str) -> &'static str {
    match app {
        "builder" => " builder serve",
        "tester" => " test serve",
        "deploy" | crate::hub::SCHEDULER => " serve",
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

/// Whether `app` is over to its pair: a slot is enabled, and the single service no longer.
pub fn moved(home: &Path, app: &str) -> bool {
    SLOTS.iter().any(|s| enabled(home, &slot(app, s))) && !enabled(home, &single(app))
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

/// Whether anything of `app` runs or is about to: either slot, enabled or not, or the single
/// service. One that its manager says nothing of is an error.
pub fn runs(app: &str, control: impl Fn(&[&str]) -> Result<String>) -> Result<bool> {
    let [a, b] = SLOTS.map(|s| slot(app, s));
    let mut any = false;
    for name in [a, b, single(app)] {
        // With its LoadState, by which `control` knows one that is not installed.
        let shown = control(&["show", "-p", "LoadState,ActiveState", &name])?;
        let state = shown.lines().find_map(|l| l.strip_prefix("ActiveState="));
        let state = state.filter(|s| !s.is_empty());
        any |= !idle(state.with_context(|| format!("the state of {name} is not shown"))?);
    }
    Ok(any)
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

/// What systemd says with `--timestamp=us+utc`: `Fri 2026-12-18 06:58:31.036331 UTC`.
fn started(said: &str) -> Option<SystemTime> {
    let [_, day, time, "UTC"] = said.split(' ').collect::<Vec<_>>()[..] else {
        return None;
    };
    let (whole, micros) = time.split_once('.').filter(|(_, m)| m.len() == 6)?;
    let stamp = format!("{day}T{whole}Z").replace(['-', ':'], "");
    let whole: SystemTime = hgl_ai_kit::clock::parse_stamp(&stamp)?.into();
    Some(whole + Duration::from_micros(micros.parse().ok()?))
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
        COMMANDS.contains(&unit) || crate::hub::APPLICATIONS.contains(&unit) && unit != AGENT,
        "{unit} is no unit that deploy can roll here"
    );
    Ok(())
}

/// The profile that root wrote into `dir`, the protected directory of `name`, if it is for
/// this login and this place.
pub fn profile(dir: &Path, name: &str, user: &str) -> Result<String> {
    let profile = fs::read_to_string(dir.join("profile")).with_context(|| {
        format!(
            "{} is not there. Root makes it once: install pairs FILE",
            dir.display()
        )
    })?;
    for wanted in [
        format!("binary {}", dir.join("bin").join(name).display()),
        format!("stage {}", dir.join("stage").display()),
        format!("deploy_user {user}"),
    ] {
        ensure!(
            profile.lines().any(|l| l == wanted),
            "the profile in {} is for another login or program",
            dir.display()
        );
    }
    Ok(profile)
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

/// The user manager has not ended what it was asked for within the limit.
#[derive(Debug)]
pub struct Expired(String);
impl std::fmt::Display for Expired {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Expired {}

/// What the service login does on its host.
pub trait Io {
    /// The login's user manager. No answer within `limit` is the error [`Expired`].
    fn control(&self, args: &[&str], limit: Option<Duration>) -> Result<String>;
    /// A verb of the unit's helper, as root.
    fn helper(&self, unit: &Unit, verb: &str) -> Result<String>;
    /// Whether deploy's agent has its note of an order at `path`.
    fn noted(&self, path: &Path) -> bool {
        there(path.into())
    }
    /// As [`times`] has them.
    fn times(&self, path: &Path) -> Result<[SystemTime; 2]> {
        times(path)
    }
    /// What `program` says of its health when it is asked as deploy's agent asks a unit
    /// without a service.
    fn health(&self, host: &Host, program: &Path) -> Result<Output>;
    /// Whether a run that cap confines can start `program`, with `files` as the host file and
    /// the staged workers' settings.
    fn confined(&self, host: &Host, program: &Path, files: &[PathBuf]) -> Result<bool>;
}

pub struct Real<'a>(pub &'a Path);
impl Io for Real<'_> {
    fn control(&self, args: &[&str], limit: Option<Duration>) -> Result<String> {
        use crate::sys::{RealSystem, System};
        let out = RealSystem.run(&crate::linux::user_manager(self.0, args).time_limit(limit))?;
        if out.timed_out {
            let (asked, limit) = (args.join(" "), limit.unwrap_or_default().as_secs());
            let why = format!("systemctl --user {asked}: no end within {limit} s");
            return Err(Expired(why).into());
        }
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

    fn health(&self, host: &Host, program: &Path) -> Result<Output> {
        command::ask_health(host, program)
    }

    fn confined(&self, host: &Host, program: &Path, files: &[PathBuf]) -> Result<bool> {
        command::start_confined(host, program, files)
    }
}

/// A unit's protected directory, and its services that are staged here.
pub struct Unit {
    pub name: String,
    pub dir: PathBuf,
    pub program: PathBuf,
    apps: Vec<&'static str>,
    /// The login's files that hold the staged program.
    copies: Vec<PathBuf>,
    hands_over: bool,
    home: PathBuf,
    /// On a Mac deploy's agent has the unit from root's step on, also before the login starts it
    /// from its place.
    served: bool,
}

impl Unit {
    fn open(root: &Path, host: &Host, name: &str) -> Result<Self> {
        let served = host.role == Role::Seat;
        ensure!(
            served || host.role == Role::Hub,
            "this is for the hub's host and the seat home of a Mac"
        );
        ensure!(
            !served || COMMANDS.contains(&name),
            "on a Mac this is for a unit without a service: {}. Root moves the services (install mac-pairs)",
            COMMANDS.join(", ")
        );
        known(name)?;
        let settings = host.settings()?;
        let apps = crate::hub::APPLICATIONS.iter().copied();
        let apps: Vec<_> = apps
            .filter(|app| unit_of(app) == name && settings.program.contains_key(*app))
            .collect();
        let copies = if COMMANDS.contains(&name) {
            settings.copies(host, name)
        } else {
            let dir = host.base.join("services/bin");
            apps.iter().map(|app| dir.join(app)).collect()
        };
        ensure!(!copies.is_empty(), "{name} is not staged");
        for app in &apps {
            crate::plan::check_app(&host.home, &host.managed, app, true)?;
        }
        let dir = root.join(name);
        let profile = profile(&dir, name, &settings.user)?;
        Ok(Self {
            name: name.into(),
            program: dir.join("bin").join(name),
            dir,
            apps,
            copies,
            hands_over: profile.lines().any(|l| l == "hands_over yes"),
            home: host.home.clone(),
            served,
        })
    }

    fn helper(&self) -> PathBuf {
        self.dir.join("hgl-ai-deploy")
    }

    fn slots(&self) -> &'static [&'static str] {
        slots(&self.name)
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
    /// what the launcher of the single service sets. By `Conflicts=` and `After=` a start of
    /// either side stops the other one first, and of two enabled ones a boot starts the slot.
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
        } else if app == LANDER {
            // Its running Git commands must not get the stop signal.
            more += &format!("KillMode=mixed\nTimeoutStopSec={LANDER_STOP}\n");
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
        let other = single(app);
        let after = crate::plan::order(app);
        let of = match self.name.as_str() {
            ALONE => String::new(),
            _ => format!(", slot {slot} of its pair"),
        };
        format!(
            "# Written by hgl-ai install pair\n\
             [Unit]\nDescription=HGL v3 {app}{of}\nAfter=hgl-v3-nats.service {other}\n\
             {after}Conflicts={other}\nConditionFileIsExecutable={program}\n\n\
             [Service]\nType=notify\nUMask=0077\n\
             Environment=HGL_AI_HOST_FILE={}\n{env}Environment=PATH={}\n\
             ExecStart={program}{}\nTimeoutStartSec={start}\n{more}\
             Restart=on-failure\nRestartSec=10\n\
             StandardOutput=append:%h/.local/state/hgl-v3/logs/{app}.log\n\
             StandardError=append:%h/.local/state/hgl-v3/logs/{app}.log\n\n\
             [Install]\nWantedBy=default.target\n",
            self.settings(app).display(),
            service_path(&self.home),
            arguments(app),
        )
    }

    /// What systemd runs each time deploy's agent failed, before it starts it again. So the
    /// agent is down meanwhile, and starts again whatever becomes of this: if it was cut off
    /// or refused, the next failure repeats it. It puts the program back only if the agent
    /// was about to roll to the version that the helper now has. The agent writes that
    /// version beside its lock before it installs it, and removes the file. An old agent that
    /// fails after the install says nothing of the new program: each run notes the file that
    /// it began with, and systemd removes the note as the run ends.
    fn back(&self, lock: &str, limits: &Limits) -> String {
        let sudo = "/usr/bin/sudo -n --";
        let file = "/usr/bin/stat -L -c %%d:%%i";
        let script = format!(
            "[ \"$$SERVICE_RESULT\" != success ] || exit 0; \
             to=; read -r to 2>/dev/null <\"$$1\" || [ -n \"$$to\" ] || exit 0; \
             if read -r ran 2>/dev/null <\"$${{RUNTIME_DIRECTORY:-/}}/program\" && \
             now=$$({file} \"$$3\") && [ \"$$ran\" != \"$$now\" ]; then exit 0; fi; \
             now=$$({sudo} \"$$2\" status) || exit 1; set -- \"$$2\" $$now; \
             case $$2 in installed|install) has=$$3 ;; rollback) has=$$5 ;; *) exit 1 ;; esac; \
             [ \"$$has\" = \"$$to\" ] || exit 0; \
             {sudo} \"$$1\" rollback || {{ echo \"cannot put back $$to\"; exit 1; }}"
        );
        let program = self.program.display();
        format!(
            "RuntimeDirectory=hgl-v3-{AGENT}\n\
             ExecStartPre=-/bin/sh -c '{file} \"$$1\" >\"$$RUNTIME_DIRECTORY/program\"' note {program}\n\
             ExecStopPost=/bin/sh -uc '{script}' back {lock}.rolling {} {program}\n\
             TimeoutStopSec={}\n",
            self.helper().display(),
            limits.agent_back_seconds,
        )
    }

    /// Each service of the pair with its text.
    fn files(&self, host: &Host, limits: &Limits) -> Result<Vec<(String, String)>> {
        let mut files = vec![];
        for app in &self.apps {
            let lock = match *app {
                AGENT => Some(lock(host)?.context("deploy's agent has no settings")?),
                _ => None,
            };
            for s in self.slots() {
                files.push((slot(app, s), self.service(app, s, limits, lock.as_deref())));
            }
        }
        Ok(files)
    }

    /// The operator's CPU weights are the only drop-ins that the services may have. They are
    /// read and never written, so they outlast a roll and the way back.
    fn weights(&self, host: &Host) -> Result<()> {
        for app in &self.apps {
            let path = |s: &&str| unit_dir(&self.home).join(slot(app, s));
            let slots: Vec<_> = self.slots().iter().map(path).collect();
            crate::weight::same(&host.managed, &slots)?;
        }
        Ok(())
    }

    /// Have the user manager read the services again. One that is new has no drop-ins for it
    /// before that, so only now is it known that each slot has its own files and no others.
    fn reload(&self, host: &Host, io: &impl Io) -> Result<()> {
        io.control(&["daemon-reload"], None)?;
        for app in &self.apps {
            for service in self.slots().iter().map(|s| slot(app, s)) {
                let loaded =
                    io.control(&["show", "-p", "DropInPaths", "--value", &service], None)?;
                let path = unit_dir(&self.home).join(&service);
                crate::weight::only_own(&host.managed, &path, &loaded)?;
            }
        }
        Ok(())
    }

    /// Write what differs. True if anything did.
    fn write(&self, host: &Host, limits: &Limits) -> Result<bool> {
        let mut changed = false;
        for (name, text) in self.files(host, limits)? {
            let path = unit_dir(&self.home).join(&name);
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
        if !slotted(&self.name) {
            return Ok(SLOTS[0]);
        }
        let said = io.helper(self, "selection")?;
        let said = said.trim();
        SLOTS
            .into_iter()
            .find(|s| *s == said)
            .with_context(|| format!("a roll of {} is under way: {said}", self.name))
    }

    /// Deploy's own order is open until its agent has removed the note beside its lock, also
    /// while the helper says `installed`. Only an agent that has the unit can end it, so this
    /// comes before what `unserved` asks for.
    fn no_order(&self, host: &Host, io: &impl Io) -> Result<()> {
        let Some(lock) = lock(host)?.filter(|_| self.name == ALONE) else {
            return Ok(());
        };
        let note = format!("{lock}.rolling");
        ensure!(
            !io.noted(Path::new(&note)),
            "an order for {ALONE} is open: {note} is there. Leave {ALONE} in the agent's settings \
             until it has ended (hgl-ai deploy status). One that is broken: repair it, then \
             hgl-ai deploy override end"
        );
        Ok(())
    }

    /// The agent reads the helper's journal while it serves the unit, so it serves it only
    /// while the pair is in use. It reads its settings at its start.
    fn unserved(&self, host: &Host, io: &impl Io, when: &str) -> Result<()> {
        let served = agent(host)?
            .and_then(|a| a.get("units")?.as_table().cloned())
            .is_some_and(|units| units.contains_key(&self.name));
        ensure!(
            !served,
            "deploy's agent rolls {0} already. Take {0} out of its settings {when}, and restart it",
            self.name
        );
        if let Some(service) =
            stale_agent(host, |args| io.control(args, None), |path| io.times(path))?
        {
            anyhow::bail!(
                "{service} runs since before its settings changed, so it can still roll {}. \
                 Restart it: systemctl --user restart {service}",
                self.name
            );
        }
        Ok(())
    }

    /// End an install that was cut off, by which there can be no program at all. Only while
    /// no slot runs: the helper does not look.
    fn mend(&self, io: &impl Io) -> Result<()> {
        let said = io.helper(self, "status")?;
        if !matches!(said.split(' ').next(), Some("install" | "rollback")) {
            return Ok(());
        }
        io.helper(self, "rollback")?;
        report!("{}: put back an install that was cut off", self.name);
        Ok(())
    }

    fn staged(&self) -> Result<Vec<u8>> {
        let mut found: Option<Vec<u8>> = None;
        for copy in &self.copies {
            let bytes = installed_program(copy)?;
            ensure!(
                found.as_ref().is_none_or(|old| *old == bytes),
                "{} has two programs here. Stage them from one build first",
                self.name
            );
            found = Some(bytes);
        }
        found.context("nothing is staged")
    }

    /// The staged program with its release and the one that it replaces, if it is not the
    /// protected one already.
    fn wanted(&self, io: &impl Io, release: Option<&str>) -> Result<Option<Newer>> {
        let program = self.staged()?;
        let has = fs::read(&self.program)?;
        let now = self.installed(io)?;
        if program == has && release.is_none_or(|r| r == now) {
            return Ok(None);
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
        Ok(Some(Newer {
            program,
            release: release.into(),
            now,
        }))
    }

    /// A move that was cut off ends with the release that it has, and with no other.
    fn same_release(&self, io: &impl Io, release: Option<&str>) -> Result<()> {
        let Some(release) = release else {
            return Ok(());
        };
        let (name, now) = (&self.name, self.installed(io)?);
        ensure!(
            release == now,
            "the move of {name} is not over, and it has {now}, not {release}. End it \
             first: install pair {name} --release {now}"
        );
        Ok(())
    }

    /// Bring the protected program to the staged one, while nothing runs from it.
    fn fill(&self, io: &impl Io, newer: &Newer) -> Result<()> {
        let Newer {
            program,
            release,
            now,
        } = newer;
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
            said.lines().next() == Some(&digest(program))
                && said.lines().nth(1) == Some(&format!("checked {release} over {now}")),
            "the helper checked something else"
        );
        // Nothing starts a program without a pair before the switch, so it needs none idle.
        io.helper(
            self,
            if slotted(&self.name) {
                "install-idle"
            } else {
                "install"
            },
        )?;
        ensure!(
            self.installed(io)? == *release,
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

    fn up(&self, io: &impl Io, service: &str) -> Result<bool> {
        Ok(enabled(&self.home, service) || !idle(&self.state(io, service)?))
    }

    /// For the next boot too. That one reads these links and nothing else, so they are the
    /// record of a move: the side that ran stays enabled until the other one has proved
    /// itself. On the disk before the next step.
    fn enable(&self, io: &impl Io, services: &[String]) -> Result<()> {
        for service in services {
            if !enabled(&self.home, service) {
                io.control(&["enable", service], None)?;
            }
        }
        self.sync()
    }

    fn sync(&self) -> Result<()> {
        let links = unit_dir(&self.home).join("default.target.wants");
        if there(links.clone()) {
            fs::File::open(links)?.sync_all()?;
        }
        Ok(())
    }

    /// Start the services `to` and stop `from`, the other side of each, in one request. So a
    /// run that is cut off here leaves the rest to systemd, which starts one as its other
    /// side has ended.
    fn change(&self, io: &impl Io, from: &[String], to: &[String]) -> Result<()> {
        let mut ask = vec!["--no-block", "start"];
        ask.extend(to.iter().map(String::as_str));
        io.control(&ask, None)?;
        for service in from {
            self.halt(io, service)?;
        }
        Ok(())
    }

    /// systemd refuses the sixth start in ten seconds, by default. A way back starts anew. If
    /// this fails, the start says more.
    fn again(&self, io: &impl Io, services: &[String]) {
        for service in services {
            let _ = io.control(&["reset-failed", service], None);
        }
    }

    /// Wait until the slot is ready, once it is asked for.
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
        self.sync()
    }

    /// If the service got ready since its last start, so that it can have work. systemd keeps
    /// both times when it is asked to stop, and after its end.
    fn got_ready(&self, io: &impl Io, service: &str) -> Result<bool> {
        let (ready, began) = (
            "ActiveEnterTimestampMonotonic",
            "InactiveExitTimestampMonotonic",
        );
        let said = io.control(&["show", "-p", ready, "-p", began, service], None)?;
        let at = |name| -> Result<u64> {
            let mut lines = said.lines().filter_map(|line| line.split_once('='));
            let line = lines.find(|(key, _)| *key == name);
            let (_, time) = line.with_context(|| format!("systemd gives no {name}"))?;
            Ok(time.parse()?)
        };
        Ok(at(ready)? != 0 && at(ready)? >= at(began)?)
    }

    /// Wait until `service`, which was asked to stop, has ended, and kill it after `seconds`.
    fn end(&self, io: &impl Io, service: &str, seconds: u32) -> Result<()> {
        let kill = ["kill", "--signal=SIGKILL", "--kill-whom=all", service];
        if !idle(&self.state(io, service)?) {
            report!(
                "{service} did not get ready. It may end its work within {seconds} s \
                 (limits.pair.unready_seconds). To end it now: systemctl --user {}",
                kill.join(" ")
            );
        }
        let limit = Duration::from_secs(seconds.into());
        match io.control(&["stop", service], Some(limit)) {
            Err(e) if e.is::<Expired>() => {
                report!("{service} did not end within {seconds} s, so it is killed");
                // It fails if nothing is left to kill.
                let _ = io.control(&kill, None);
                Ok(())
            }
            other => other.map(drop),
        }
    }

    /// Start the single services that `install pair` found, and end what it started. Each slot
    /// may end its work first. One that got ready has the limit of its service. One that did not
    /// can have work too, since a service takes requests while a check of its health still fails
    /// (hgl-ai#4304). But it can also hang, so its end has a limit in any case.
    fn restore(
        &self,
        io: &impl Io,
        slots: &[String],
        ran: &[String],
        limits: &Limits,
    ) -> Result<()> {
        self.again(io, ran);
        if !ran.is_empty() {
            self.change(io, &[], ran)?;
        }
        for service in slots {
            io.control(&["--no-block", "stop", service], None)?;
            // Asked after the stop, so it cannot get ready in between.
            if self.got_ready(io, service)? {
                report!("{service} got ready, so it ends its work before the way back");
            } else {
                io.control(&["disable", service], None)?;
                self.end(io, service, limits.unready_seconds)?;
            }
            self.stop(io, service)?;
        }
        for service in ran {
            io.control(&["start", service], None)?;
        }
        self.sync()
    }
}

struct Newer {
    program: Vec<u8>,
    release: String,
    now: String,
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

/// The service of deploy's agent, if it runs since before its settings changed. It reads its
/// units at its start, so it can still roll one that they no longer have.
pub fn stale_agent(
    host: &Host,
    control: impl Fn(&[&str]) -> Result<String>,
    times: impl Fn(&Path) -> Result<[SystemTime; 2]>,
) -> Result<Option<String>> {
    let settings = host.base.join(format!("services/{AGENT}.toml"));
    if !there(settings.clone()) {
        return Ok(None);
    }
    let service = to_stop(&host.home, AGENT, &control)?;
    if idle(&control(&[
        "show",
        "-p",
        "ActiveState",
        "--value",
        &service,
    ])?) {
        return Ok(None);
    }
    let said = control(&[
        "--timestamp=us+utc",
        "show",
        "-p",
        "ExecMainStartTimestamp",
        "--value",
        &service,
    ])?;
    let since = started(&said).with_context(|| format!("{service} runs since {said:?}?"))?;
    let is_stale = times(&settings)?.iter().any(|t| since <= *t + CLOCK_STEP);
    Ok(is_stale.then_some(service))
}

/// The kernel can stamp a file with the time of its last tick, at most 10 ms before.
const CLOCK_STEP: Duration = Duration::from_millis(10);

/// When the text of the file was written, and when the file got its name. The text is older: it
/// is written beside the old file, which a program that starts meanwhile still reads. The rename
/// gives it a new change time (ctime).
pub fn times(path: &Path) -> Result<[SystemTime; 2]> {
    let file = path.metadata()?;
    let (seconds, nanos) = (file.ctime(), file.ctime_nsec());
    let changed = Duration::new(u64::try_from(seconds)?, u32::try_from(nanos)?);
    Ok([file.modified()?, SystemTime::UNIX_EPOCH + changed])
}

/// The path of its lock, beside which it notes a roll of deploy itself.
fn lock(host: &Host) -> Result<Option<String>> {
    agent(host)?.map(|agent| lock_of(&agent)).transpose()
}

/// The lock that `[deploy.agent]` names, if a service can take its path.
fn lock_of(agent: &toml::Table) -> Result<String> {
    let lock = agent.get("lock").and_then(|v| v.as_str());
    let lock = lock.context("deploy's agent has no lock")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
    ensure!(
        lock.starts_with('/') && lock.bytes().all(plain),
        "the path of the agent's lock has a character that a service cannot take"
    );
    Ok(lock.into())
}

/// Move `name` to its pair, or bring a pair up to date with its settings.
pub fn switch(
    root: &Path,
    host: &mut Host,
    name: &str,
    release: Option<&str>,
    io: &impl Io,
) -> Result<()> {
    ensure!(
        release.is_none_or(is_release),
        "a release is COMMIT.BUILD, 40 hex digits and the builder's ID of the build"
    );
    let unit = Unit::open(root, host, name)?;
    if COMMANDS.contains(&name) {
        return command::switch(&unit, host, release, io);
    }
    let host = &*host;
    unit.no_order(host, io)?;
    unit.weights(host)?;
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
        // With a single service still enabled this is the end of a move that was cut off, and
        // the same command ends it.
        let open = unit.apps.iter().any(|app| enabled(home, &single(app)));
        ensure!(
            open || release.is_none(),
            "{name} runs as a pair already. Deploy rolls its program: hgl-ai deploy override \
             roll {name}@COMMIT --reason TEXT"
        );
        unit.same_release(io, release)?;
        let changed = unit.write(host, &limits)?;
        unit.reload(host, io)?;
        if changed {
            report!("{name}: its services have the new settings, without a restart");
        }
        report!("{name} runs as a pair already");
        ready(&unit, io, |app| label(home, app))?;
        return unit.settle(io);
    }
    unit.unserved(host, io, "until it is a pair")?;
    let slot_now = unit.selected(io)?;
    let singles: Vec<_> = todo.iter().map(|app| single(app)).collect();
    let slots: Vec<_> = todo.iter().map(|app| slot(app, slot_now)).collect();
    // A run that was cut off can have started a slot that it did not enable any more. It can
    // have work by now, so it is not started again.
    let mut left = vec![];
    for app in &todo {
        for service in unit.slots().iter().map(|s| slot(app, s)) {
            if there(unit_dir(home).join(&service)) && !idle(&unit.state(io, &service)?) {
                ensure!(
                    slots.contains(&service),
                    "{service} runs, but the helper has selected the other slot. Stop it first"
                );
                left.push(service);
            }
        }
    }
    let mut ran = vec![];
    for service in &singles {
        if unit.up(io, service)? {
            ran.push(service.clone());
        }
    }
    // A pair that is down for now. It has its own version, whatever is staged.
    let own = ran.is_empty() && slots.iter().all(|s| enabled(home, s));
    ensure!(
        !own || release.is_none(),
        "{name} is a pair already. Deploy rolls its program: hgl-ai deploy override \
             roll {name}@COMMIT --reason TEXT"
    );
    let whole = todo.len() == unit.apps.len() && !own;
    if whole && left.is_empty() {
        unit.mend(io)?;
    }
    let newer = if whole {
        unit.wanted(io, release)?
    } else {
        unit.same_release(io, release)?;
        None
    };
    ensure!(
        newer.is_none() || left.is_empty(),
        "{name} runs already from its protected program, which is not the staged one. Stop it \
         first, or repeat the release that it has"
    );
    unit.write(host, &limits)?;
    unit.reload(host, io)?;
    // From here on a boot has the single services, and a failure starts them again.
    unit.enable(io, &ran)?;
    if let Some(newer) = newer {
        // The helper wants them so. An enabled one is from a way back that was cut off.
        for service in unit.apps.iter().flat_map(|app| SLOTS.map(|s| slot(app, s))) {
            if enabled(home, &service) {
                unit.stop(io, &service)?;
            }
        }
        unit.fill(io, &newer)?;
    }
    let change = || -> Result<()> {
        unit.change(io, &ran, &slots)?;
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
        unit.enable(io, &slots)
    };
    if let Err(why) = change() {
        let works = |service: &String| {
            left.contains(service) && unit.state(io, service).is_ok_and(|s| s == "active")
        };
        if slots.iter().all(works) {
            return Err(why.context(format!(
                "{name} runs on in the slot that an earlier run started. Run this again"
            )));
        }
        if own {
            return Err(why.context(format!(
                "{name} is a pair, with no single service to go back to. systemd goes on with it"
            )));
        }
        return Err(match unit.restore(io, &slots, &ran, &limits) {
            Ok(()) if ran.is_empty() => why.context("the pair is stopped again"),
            Ok(()) => why.context("the single service runs again"),
            Err(e) => why.context(failed_too(name, &e)),
        });
    }
    for (app, service) in todo.iter().zip(&slots) {
        report!("{app} runs as {service}");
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
    if COMMANDS.contains(&name) {
        return command::back(&unit, host, io);
    }
    // Its files go last, so what is left of them is a way back that was cut off.
    let left = |app: &&str| there(unit_dir(&host.home).join(slot(app, SLOTS[0])));
    ensure!(unit.apps.iter().any(left), "{name} is no pair here");
    unit.no_order(host, io)?;
    unit.unserved(host, io, "first")?;
    let now = unit.selected(io)?;
    let limits = host.limits().pair;
    let singles: Vec<_> = unit.apps.iter().map(|app| single(app)).collect();
    let (mut ran, mut single_up) = (vec![], false);
    for app in &unit.apps {
        single_up |= unit.up(io, &single(app))?;
        for s in unit.slots() {
            let service = slot(app, s);
            if *s == now && unit.up(io, &service)? {
                ran.push(service);
            } else if *s != now {
                ensure!(
                    idle(&unit.state(io, &service)?),
                    "{service} still finishes its work. Go back when it has ended"
                );
            }
        }
    }
    // Else the single service never left, or a run before had got past this. Its program is
    // the right one, and can be newer than the pair's.
    if !ran.is_empty() || !single_up {
        let release = unit.installed(io)?;
        let program = fs::read(&unit.program)?;
        let same = unit.staged().is_ok_and(|staged| staged == program);
        // Also if it is the same: a run that was cut off can have left some of the services
        // with it, or all of them and no record.
        host.adopt_program(&unit.copies, program)?;
        if !same {
            report!("{name}: the single service has {release} now");
        }
    }
    // From here on a boot has the selected slot, and a failure starts it again.
    unit.enable(io, &ran)?;
    let change = || -> Result<()> {
        unit.change(io, &ran, &singles)?;
        for (app, service) in unit.apps.iter().zip(&singles) {
            io.control(&["start", service], None)?;
            ensure!(
                unit.state(io, service)? == "active",
                "{service} does not run. Its log is .local/state/hgl-v3/logs/{app}.log"
            );
        }
        unit.enable(io, &singles)
    };
    if let Err(why) = change() {
        let restore = || -> Result<()> {
            unit.again(io, &ran);
            unit.change(io, &[], &ran)?;
            for app in unit.apps.iter().filter(|app| ran.contains(&slot(app, now))) {
                unit.stop(io, &single(app))?;
                unit.start(io, app, now, &limits)?;
            }
            unit.sync()
        };
        if ran.is_empty() {
            return Err(why);
        }
        return Err(match restore() {
            Ok(()) => why.context("the pair runs again"),
            Err(e) => why.context(failed_too(name, &e)),
        });
    }
    for app in &unit.apps {
        for service in unit.slots().iter().map(|s| slot(app, s)) {
            // A run that was cut off can have removed it, or not have written it yet. systemd
            // stops no service that it does not know.
            if there(unit_dir(&host.home).join(&service)) {
                unit.stop(io, &service)?;
            }
        }
    }
    unit.sync()?;
    // Without these files it is no pair any more. Slot a goes last, by which a run after one
    // that was cut off knows it.
    for (service, _) in unit.files(host, &limits)?.into_iter().rev() {
        let path = unit_dir(&host.home).join(service);
        if there(path.clone()) {
            #[cfg(test)]
            crate::managed::cut()?;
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
