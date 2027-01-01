//! The pair command of Windows over the service manager: it finds what `pair.rs` decides on,
//! and does its steps one after the other. See `docs/windows.md`.
//!
//! This file and those in `windows/` use nothing of the rest of deploy, which is of Unix.
//! Only `native.rs` calls Windows, so the tests of the others run on each platform.
#[path = "windows/evidence.rs"]
mod evidence;
#[path = "windows/files.rs"]
mod files;
#[cfg(windows)]
#[path = "windows/native.rs"]
mod native;
#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;

use crate::image::Image;
use crate::pair::{self, Found, Health, Look, Mark, Needs, Refused, Seen, Service, Step};
use crate::slots::{Selection, Slot};
use anyhow::{Context as _, Result, bail, ensure};
use evidence::{Evidence, HubEvidence, Said};
use files::{Files, Instance, Program};
use hgl_ai_kit::command::{self as cli, Command, Ctx, Done, NotReady, Usage};
use hgl_ai_kit::{Hub, HubError, Place, Time, UtcClock, hub::nats::NatsHub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

const USAGE: &str = "usage: hgl-ai-deploy-windows look UNIT | roll UNIT COMMIT.BUILD FILE SHA256 \
                     | back UNIT | mend UNIT, each with [--json] [--host-file FILE]";
/// Between two looks at the service manager.
const LOOK: Duration = Duration::from_secs(1);
/// For what Windows does at once: a killed process ends, and lets go of its file.
const SOON: Duration = Duration::from_secs(60);
/// Two processes of a unit can run, and either takes a request.
const ASKS: usize = 10;
/// An answer can come this long after its time and is refused then. A hub that says nothing
/// even by then is away.
const GRACE: Duration = Duration::from_secs(2);

/// What this program reads of `[deploy]` of the host file.
#[derive(Deserialize)]
struct Settings {
    host: String,
    hub: String,
    credential: PathBuf,
    /// By unit.
    #[serde(default)]
    windows: BTreeMap<String, Config>,
}

/// The pair of one unit, as the setup made it.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// It holds the journal and the directories `a` and `b`. Only administrators may write
    /// to it.
    root: PathBuf,
    /// The file name of the program in each of the two.
    program: String,
    /// The names of the two services.
    a: String,
    b: String,
    #[serde(default = "healthy_seconds")]
    healthy_seconds: u64,
    #[serde(default = "ask_seconds")]
    ask_seconds: u64,
}

fn healthy_seconds() -> u64 {
    300
}

fn ask_seconds() -> u64 {
    10
}

impl Config {
    fn check(&self) -> Result<()> {
        ensure!(self.root.is_absolute(), "`root` must be absolute");
        let plain = |name: &str| {
            let known = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
            name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(known)
        };
        for name in [&self.program, &self.a, &self.b] {
            ensure!(plain(name), "invalid name {name:?}");
        }
        ensure!(
            !self.a.eq_ignore_ascii_case(&self.b),
            "a and b are one service"
        );
        let known = (1..=3600).contains(&self.healthy_seconds);
        ensure!(known, "healthy_seconds is from 1 to 3600");
        let known = (1..=60).contains(&self.ask_seconds);
        ensure!(known, "ask_seconds is from 1 to 60");
        Ok(())
    }

    fn service(&self, slot: Slot) -> &str {
        match slot {
            Slot::A => &self.a,
            Slot::B => &self.b,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Waits {
    healthy_seconds: u64,
    ask_seconds: u64,
    look_seconds: u32,
    soon_seconds: u32,
    asks: u32,
    grace_seconds: u32,
}

impl Waits {
    fn local(config: &Config) -> Self {
        Self {
            healthy_seconds: config.healthy_seconds,
            ask_seconds: config.ask_seconds,
            look_seconds: LOOK.as_secs() as u32,
            soon_seconds: SOON.as_secs() as u32,
            asks: ASKS as u32,
            grace_seconds: GRACE.as_secs() as u32,
        }
    }

    fn with_rules(self, rules: &Value, host: &str) -> Result<Self> {
        let Some(deploy) = rules.get("deploy") else {
            return Ok(self);
        };
        let deploy = deploy
            .as_object()
            .context("rules deploy must be an object")?;
        let Some(row) = deploy.get("windows") else {
            return Ok(self);
        };
        let by_host = row
            .as_object()
            .context("rules deploy.windows must be an object")?;
        let Some(row) = by_host.get(host) else {
            return Ok(self);
        };
        let mut effective = json!(self);
        for (key, value) in row
            .as_object()
            .context("Windows rules for this host must be an object")?
        {
            if let Some(slot) = effective.get_mut(key) {
                *slot = value.clone();
            }
        }
        let waits: Self = serde_json::from_value(effective).map_err(|_| {
            anyhow::anyhow!("wrong type or out-of-range value in Windows deployment rules")
        })?;
        ensure!(
            (1..=3600).contains(&waits.healthy_seconds),
            "healthy_seconds is from 1 to 3600"
        );
        ensure!(
            (1..=60).contains(&waits.ask_seconds),
            "ask_seconds is from 1 to 60"
        );
        ensure!(
            [
                waits.look_seconds,
                waits.soon_seconds,
                waits.asks,
                waits.grace_seconds
            ]
            .into_iter()
            .all(|n| n > 0),
            "look_seconds, soon_seconds, asks and grace_seconds must be positive"
        );
        Ok(waits)
    }

    async fn wait_for_look(self, deadline: Option<Instant>) {
        let next = Instant::now() + Duration::from_secs(self.look_seconds.into());
        tokio::time::sleep_until(deadline.map_or(next, |until| until.min(next))).await;
    }

    fn soon(self) -> Duration {
        Duration::from_secs(self.soon_seconds.into())
    }

    fn grace(self) -> Duration {
        Duration::from_secs(self.grace_seconds.into())
    }
}

// Only Windows gives each of them.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Stopped,
    /// The kit reports `Running` only once the unit serves and is healthy.
    Starting,
    Running,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Startup {
    /// Windows starts it at boot.
    Boot,
    /// Only a command starts it, and Windows after a crash.
    Demand,
    /// Nothing starts it, also not Windows after a crash.
    Never,
}

/// A process ID can be given again, but not with the same start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
    pid: u32,
    began: Time,
}

/// A service as Windows has it.
#[derive(Clone, Debug)]
struct Status {
    state: State,
    /// None also where it cannot be told for sure.
    process: Option<Process>,
    /// It is stopped, and its last process ended with an error or was killed.
    failed: bool,
    startup: Startup,
    /// The command line that it starts.
    command: String,
    account: String,
    /// It has a process to itself.
    own: bool,
}

// Only Windows gives them.
#[cfg_attr(not(windows), allow(dead_code))]
enum Started {
    Yes,
    /// Windows cannot start this service, and why.
    Refused(String),
}

/// `ERROR_SERVICE_ALREADY_RUNNING`.
const RUNS_ALREADY: i32 = 1056;
/// What only the service, its program or its account gives: `ERROR_FILE_NOT_FOUND`,
/// `ERROR_PATH_NOT_FOUND`, `ERROR_ACCESS_DENIED`, `ERROR_BAD_EXE_FORMAT`,
/// `ERROR_SERVICE_DISABLED`, `ERROR_SERVICE_LOGON_FAILED` and
/// `ERROR_SERVICE_MARKED_FOR_DELETE`.
const REFUSALS: [i32; 7] = [2, 3, 5, 193, 1058, 1069, 1072];

// Only Windows gives them.
#[cfg_attr(not(windows), allow(dead_code))]
impl Started {
    /// From the error of a start. One that can come from something else stays an error: after
    /// `ERROR_SERVICE_REQUEST_TIMEOUT` another service may have held up the service manager.
    fn of(error: std::io::Error) -> std::io::Result<Self> {
        match error.raw_os_error() {
            Some(RUNS_ALREADY) => Ok(Self::Yes),
            Some(code) if REFUSALS.contains(&code) => Ok(Self::Refused(error.to_string())),
            _ => Err(error),
        }
    }
}

/// The service manager. What a call changes is on the disk when it returns.
trait Manager {
    /// All of one moment. `program`: what the service starts. It tells its process from any
    /// other while Windows does not vouch for the process ID.
    fn status(&self, service: &str, program: &Path) -> Result<Status>;
    fn set_startup(&self, service: &str, startup: Startup) -> Result<()>;
    /// Also if it runs already: Windows can have started it after a crash. An error does not
    /// say for sure that the service is at fault.
    fn start(&self, service: &str) -> Result<Started>;
    /// Tell it to stop. It is no error if it takes no such word now.
    fn stop(&self, service: &str) -> Result<()>;
    /// Tell it to stop, end its process at once and wait for that. The process is known for
    /// sure and held before the word to stop. It is an error if it cannot be known.
    fn kill(&self, service: &str, program: &Path) -> Result<()>;
}

#[cfg(windows)]
fn manager() -> Result<Box<dyn Manager>> {
    Ok(Box::new(native::Windows::open()?))
}

#[cfg(not(windows))]
fn manager() -> Result<Box<dyn Manager>> {
    bail!("this program is for Windows")
}

enum Proof {
    /// With the ID in the answer.
    Healthy(Option<String>),
    /// It said so itself.
    Fails(String),
    /// Not known yet, and why.
    Silent(&'static str),
}

/// The slot did not get healthy. Any other error says nothing of its program.
#[derive(Debug, thiserror::Error)]
#[error("slot {} is not healthy: {why}", .slot.letter())]
struct Unhealthy {
    slot: Slot,
    why: String,
}

/// The hub is away, so nobody can tell whether a slot is healthy.
fn hub_away(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|e| matches!(e.downcast_ref(), Some(HubError::Unreachable { .. })))
}

/// The hub did not even refuse. It counts as away.
fn hub_silent() -> anyhow::Error {
    let (url, reason) = ("the hub".into(), "it does not answer".into());
    HubError::Unreachable { url, reason }.into()
}

/// A line for the person who waits. The result goes to standard output.
fn tell(line: &str) {
    eprintln!("{line}");
}

/// One unit's pair, and what this run knows of it.
struct Pair<'a> {
    config: Config,
    waits: Waits,
    files: Files,
    manager: &'a dyn Manager,
    evidence: &'a dyn Evidence,
    /// The SHA-256 that the program of a `roll` has to have.
    digest: Option<String>,
    /// The last event before the slots were looked at.
    before: Option<Place>,
    /// For a slot that this run started: the last event before that, or the last one read.
    since: [Option<Place>; 2],
    /// Why Windows refused the last start of a slot, until its health is asked for.
    refused: [Option<String>; 2],
}

fn at(slot: Slot) -> usize {
    match slot {
        Slot::A => 0,
        Slot::B => 1,
    }
}

/// Whether a service with this command line starts `program`.
fn starts(command: &str, program: &Path) -> bool {
    let program = program.to_string_lossy();
    let same = |text: &str| {
        let head = text.get(..program.len());
        head.is_some_and(|head| head.eq_ignore_ascii_case(&program))
    };
    match command.strip_prefix('"') {
        Some(quoted) => same(quoted) && quoted[program.len()..].starts_with('"'),
        // Windows would try the path up to each blank.
        None if program.contains(' ') => false,
        None => same(command) && matches!(command.as_bytes().get(program.len()), None | Some(b' ')),
    }
}

impl<'a> Pair<'a> {
    fn open(
        config: &Config,
        waits: Waits,
        manager: &'a dyn Manager,
        evidence: &'a dyn Evidence,
    ) -> Result<Self> {
        config.check()?;
        Ok(Self {
            files: Files::open(&config.root, &config.program)?,
            config: config.clone(),
            waits,
            manager,
            evidence,
            digest: None,
            before: None,
            since: [None, None],
            refused: [None, None],
        })
    }

    fn status(&self, slot: Slot) -> Result<Status> {
        let name = self.config.service(slot);
        let program = self.files.program(slot);
        let status = self.manager.status(name, &program)?;
        ensure!(status.own, "service {name} shares its process");
        ensure!(
            starts(&status.command, &program),
            "service {name} does not start {}",
            program.display()
        );
        Ok(status)
    }

    fn healthy_time(&self) -> Duration {
        Duration::from_secs(self.waits.healthy_seconds)
    }

    /// Both slots, the journal and health, as they are now.
    async fn seen(&self) -> Result<Seen> {
        let status = [self.status(Slot::A)?, self.status(Slot::B)?];
        ensure!(
            status[0].account.eq_ignore_ascii_case(&status[1].account),
            "the two services have different accounts"
        );
        let mut found = [Slot::A, Slot::B].map(|slot| {
            let (status, program) = (&status[at(slot)], self.files.whole(slot)?);
            let (release, mark) = match program {
                Some(program) => (Some(program.release), program.mark),
                None => (None, Mark::Fresh),
            };
            Ok::<_, anyhow::Error>(Found {
                release,
                mark,
                service: match status.state {
                    State::Stopped => Service::Stopped,
                    State::Starting | State::Running => Service::Runs,
                    State::Stopping => Service::Stopping,
                },
                boots: status.startup == Startup::Boot,
                health: match status.failed {
                    true => Health::Bad,
                    false => Health::Unknown,
                },
            })
        });
        for slot in [Slot::A, Slot::B] {
            if let Ok(found) = &mut found[at(slot)]
                && found.service == Service::Runs
            {
                found.health = self.health(slot, &status[at(slot)]).await?;
            }
        }
        let [a, b] = found;
        Ok(Seen {
            a: a?,
            b: b?,
            journal: self.files.journal()?,
        })
    }

    /// Of a slot that runs.
    async fn health(&self, slot: Slot, status: &Status) -> Result<Health> {
        let Some(process) = status.process else {
            return Ok(Health::Unknown);
        };
        if status.state == State::Running {
            let mut silent = false;
            for _ in 0..self.waits.asks {
                let Some(said) = self.evidence.health(Duration::MAX).await? else {
                    silent = true;
                    break;
                };
                if self.is_of(&said, slot, process, None)? {
                    // The answer can be the last word of a process that is gone.
                    if !self.still_runs(slot, process)? {
                        return Ok(Health::Unknown);
                    }
                    return Ok(match said.failing() {
                        None => Health::Good,
                        Some(_) => Health::Bad,
                    });
                }
            }
            // The other process took each request, which says nothing of this one.
            if !silent {
                return Ok(Health::Unknown);
            }
        }
        let age = self.evidence.now() - process.began;
        let late = age.to_std().is_ok_and(|age| age >= self.healthy_time());
        Ok(if late { Health::Bad } else { Health::Unknown })
    }

    fn still_runs(&self, slot: Slot, process: Process) -> Result<bool> {
        let now = self.status(slot)?;
        Ok(now.state == State::Running && now.process == Some(process))
    }

    /// The instance that this process was found to be.
    fn instance(&self, slot: Slot, process: Process) -> Option<String> {
        let known = self.files.instance(slot)?;
        (known.pid == process.pid && known.began == process.began.timestamp_millis())
            .then_some(known.id)
    }

    /// Whether an answer can be told from one of the other slot. By the instance, or else by
    /// the commit where the other slot has no process of the same one.
    fn told_apart(&self, slot: Slot, process: Process) -> Result<bool> {
        if self.instance(slot, process).is_some() {
            return Ok(true);
        }
        if self.status(slot.other())?.state == State::Stopped {
            return Ok(true);
        }
        let commit = |slot| {
            let program = self.files.noted(slot)?;
            program.map(|p| p.commit()).transpose()
        };
        // Of a process whose program is not known anything can come.
        let (own, other) = (commit(slot)?, commit(slot.other())?);
        Ok(own.is_some() && other.is_some() && own != other)
    }

    /// Whether this process gave the answer. `id`: that of its `up`, where this run read it.
    fn is_of(&self, said: &Said, slot: Slot, process: Process, id: Option<&str>) -> Result<bool> {
        let known = id.map(String::from);
        if let Some(id) = known.or_else(|| self.instance(slot, process)) {
            return Ok(said.id.as_ref() == Some(&id));
        }
        let Some(program) = self.files.noted(slot)? else {
            return Ok(false);
        };
        let same = said.running_commit == Some(program.commit()?);
        Ok(same && self.told_apart(slot, process)?)
    }

    async fn run(&mut self, steps: &[Step]) -> Result<()> {
        for step in steps {
            tell(&self.line(step));
            self.step(step).await?;
        }
        Ok(())
    }

    fn line(&self, step: &Step) -> String {
        let name = |slot: &Slot| self.config.service(*slot).to_owned();
        match step {
            Step::Journal(to) => format!("journal: {}", to.text().unwrap_or_default()),
            Step::Put(slot, release) => format!("{}: gets {release}", name(slot)),
            Step::Copy(slot) => {
                format!(
                    "{}: gets the program of {}",
                    name(slot),
                    name(&slot.other())
                )
            }
            Step::Clear(slot) => format!("{}: its program goes", name(slot)),
            Step::Mark(slot, mark) => format!("{}: its version is {}", name(slot), mark.word()),
            Step::Boots(slot, true) => format!("{}: starts at boot", name(slot)),
            Step::Boots(slot, false) => format!("{}: does not start at boot", name(slot)),
            Step::Start(slot) => format!("{}: start", name(slot)),
            Step::Healthy(slot) | Step::Confirm(slot) => {
                let most = self.waits.healthy_seconds;
                format!("{}: healthy within {most} s?", name(slot))
            }
            Step::Stop(slot) => format!("{}: told to stop, finishes its work", name(slot)),
            Step::Ended(slot) => format!(
                "{}: wait until its work is done, however long that takes",
                name(slot)
            ),
            Step::End(slot) => format!("{}: ended now", name(slot)),
        }
    }

    async fn step(&mut self, step: &Step) -> Result<()> {
        match step {
            Step::Journal(Selection::Failed(slot)) => self.failed(*slot)?,
            Step::Journal(to) => self.files.write_journal(*to)?,
            // `roll` staged it, checked, before the first step.
            Step::Put(slot, release) => {
                self.fence(*slot)?;
                let digest = self.digest.as_deref().context("no SHA-256 to expect")?;
                self.put(*slot, release, digest).await?;
            }
            Step::Copy(slot) => {
                let from = slot.other();
                let whole = self.files.whole(from)?;
                let whole = whole.context("the other slot has no whole program")?;
                let program = self.files.program(from);
                self.files.stage(*slot, &program, &whole.digest)?;
                self.put(*slot, &whole.release, &whole.digest).await?;
            }
            Step::Clear(slot) => self.files.clear(*slot)?,
            Step::Mark(slot, mark) => {
                let noted = self.files.noted(*slot)?.context("no program to mark")?;
                self.files.note(
                    *slot,
                    &Program {
                        mark: *mark,
                        ..noted
                    },
                )?;
            }
            Step::Boots(slot, true) => self.set_startup(*slot, Startup::Boot)?,
            Step::Boots(slot, false) => self.set_startup(*slot, Startup::Never)?,
            Step::Start(slot) => self.start(*slot).await?,
            Step::Healthy(slot) => self.healthy(*slot).await?,
            Step::Confirm(slot) => {
                let healthy = self.healthy(*slot).await;
                if healthy.as_ref().is_err_and(|e| e.is::<Unhealthy>()) {
                    let failed = Step::Journal(Selection::Failed(*slot));
                    tell(&self.line(&failed));
                    self.failed(*slot)?;
                }
                healthy?;
            }
            Step::Stop(slot) => self.stop(*slot).await?,
            Step::Ended(slot) => self.until_stopped(*slot, None).await?,
            Step::End(slot) => self.end(*slot).await?,
        }
        Ok(())
    }

    fn set_startup(&self, slot: Slot, startup: Startup) -> Result<()> {
        self.manager.set_startup(self.config.service(slot), startup)
    }

    /// The word that the slot failed, and at once nothing starts it any more: neither a
    /// restart of the host nor Windows after a crash. The other slot starts at boot already.
    fn failed(&self, slot: Slot) -> Result<()> {
        self.files.write_journal(Selection::Failed(slot))?;
        self.set_startup(slot, Startup::Never)
    }

    /// Keep Windows from starting a slot again that does not start at boot.
    fn fence(&self, slot: Slot) -> Result<()> {
        if self.status(slot)?.startup == Startup::Demand {
            self.set_startup(slot, Startup::Never)?;
        }
        Ok(())
    }

    /// The same for the slot that the journal does not let serve. A cut can have come between
    /// the word that it failed and this.
    fn settle_fence(&self) -> Result<()> {
        match self.files.journal()? {
            // The new slot is healthy, and the old one may have to serve again.
            None | Some(Selection::Legacy | Selection::Switching(_)) => Ok(()),
            Some(journal) => self.fence(journal.slot().other()),
        }
    }

    /// Windows holds the file of a process a little longer than the service.
    async fn put(&self, slot: Slot, release: &str, digest: &str) -> Result<()> {
        let until = Instant::now() + self.waits.soon();
        loop {
            match self.files.put(slot, release, digest) {
                Err(e) if files::in_use(&e) && Instant::now() < until => {
                    self.waits.wait_for_look(Some(until)).await;
                }
                done => return done,
            }
        }
    }

    async fn start(&mut self, slot: Slot) -> Result<()> {
        let tail = self.evidence.tail().await?;
        let status = self.status(slot)?;
        let known = match status.state {
            State::Stopped => None,
            // It was stopped when this run looked. Windows started it since, and its `up` can
            // be before the tail.
            _ => self.before.clone(),
        };
        // Its `up` comes after this place.
        let since = known.unwrap_or(tail);
        self.files.note_since(slot, &since)?;
        self.since[at(slot)] = Some(since);
        if status.startup == Startup::Never {
            self.set_startup(slot, Startup::Demand)?;
        }
        // The check that follows each start fails by it, and does what a failure needs.
        self.refused[at(slot)] = match self.manager.start(self.config.service(slot))? {
            Started::Yes => None,
            Started::Refused(why) => Some(why),
        };
        Ok(())
    }

    async fn stop(&self, slot: Slot) -> Result<()> {
        let until = Instant::now() + self.healthy_time();
        loop {
            match self.status(slot)?.state {
                State::Stopped | State::Stopping => return Ok(()),
                State::Running => self.manager.stop(self.config.service(slot))?,
                // It takes no word yet.
                State::Starting => {}
            }
            if matches!(self.status(slot)?.state, State::Stopped | State::Stopping) {
                return Ok(());
            }
            ensure!(
                Instant::now() < until,
                "service {} does not stop",
                self.config.service(slot)
            );
            self.waits.wait_for_look(Some(until)).await;
        }
    }

    async fn until_stopped(&self, slot: Slot, most: Option<Duration>) -> Result<()> {
        let until = most.map(|most| Instant::now() + most);
        while self.status(slot)?.state != State::Stopped {
            ensure!(
                until.is_none_or(|until| Instant::now() < until),
                "service {} did not end",
                self.config.service(slot)
            );
            self.waits.wait_for_look(until).await;
        }
        Ok(())
    }

    async fn end(&self, slot: Slot) -> Result<()> {
        // To Windows a killed process has crashed, also one that was told to stop.
        self.fence(slot)?;
        let (name, program) = (self.config.service(slot), self.files.program(slot));
        self.manager.kill(name, &program)?;
        self.until_stopped(slot, Some(self.waits.soon())).await
    }

    /// The process that runs now is healthy within the time, and stays the same until then.
    async fn healthy(&mut self, slot: Slot) -> Result<()> {
        let until = Instant::now() + self.healthy_time();
        let unhealthy = |why: String| anyhow::Error::from(Unhealthy { slot, why });
        let (mut first, mut id, mut fails) = (None, None, false);
        if let Some(why) = self.refused[at(slot)].take() {
            return Err(unhealthy(format!("Windows does not start it: {why}")));
        }
        let mut last = unhealthy("its service does not report that it runs".into());
        loop {
            let status = self.status(slot)?;
            if matches!(status.state, State::Stopped | State::Stopping) {
                return Err(self.verdict(unhealthy("it ended".into())).await);
            }
            if let Some(process) = status.process {
                if *first.get_or_insert(process) != process {
                    let why = unhealthy("it ended, and Windows started it again".into());
                    return Err(self.verdict(why).await);
                }
                if status.state == State::Running && Instant::now() < until {
                    let deadline = until + self.waits.grace();
                    let proof = self.proof(slot, process, until, &mut id);
                    let Ok(proof) = tokio::time::timeout_at(deadline, proof).await else {
                        // The next run reads on from here.
                        if let (None, Some(since)) = (&id, &self.since[at(slot)]) {
                            self.files.note_since(slot, since)?;
                        }
                        // Its own answer stands. Any other silence is that of the hub.
                        return Err(if fails { last } else { hub_silent() });
                    };
                    match proof {
                        Ok(Proof::Healthy(_)) if Instant::now() >= until => {
                            return Err(unhealthy("its answer came too late".into()));
                        }
                        Ok(Proof::Healthy(id)) => {
                            // The answer can be the last word of a process that is gone.
                            if self.still_runs(slot, process)? {
                                return self.found_healthy(slot, process, id);
                            }
                            last = unhealthy("it ended after its answer".into());
                        }
                        Ok(Proof::Fails(why)) => (last, fails) = (unhealthy(why), true),
                        // Its own answer says more.
                        Ok(Proof::Silent(_)) if fails => {}
                        Ok(Proof::Silent(why)) => last = unhealthy(why.into()),
                        Err(e) if e.is::<Unhealthy>() => return Err(e),
                        Err(e) => last = e,
                    }
                }
            }
            if Instant::now() >= until {
                return Err(if fails {
                    last
                } else {
                    self.verdict(last).await
                });
            }
            self.waits.wait_for_look(Some(until)).await;
        }
    }

    /// That a slot is silent or ended says something of its program only if the hub is there:
    /// no unit gets healthy without it.
    async fn verdict(&self, why: anyhow::Error) -> anyhow::Error {
        if !why.is::<Unhealthy>() {
            return why;
        }
        match tokio::time::timeout(self.waits.soon(), self.evidence.tail()).await {
            Ok(Ok(_)) => why,
            Ok(Err(e)) => e,
            Err(_) => hub_silent(),
        }
    }

    /// Keep by which ID `look` knows the process.
    fn found_healthy(&self, slot: Slot, process: Process, id: Option<String>) -> Result<()> {
        let Some(id) = id else {
            return Ok(());
        };
        let (pid, began) = (process.pid, process.began.timestamp_millis());
        self.files.note_instance(slot, &Instance { pid, began, id })
    }

    /// One look at whether the process is healthy.
    async fn proof(
        &mut self,
        slot: Slot,
        process: Process,
        until: Instant,
        id: &mut Option<String>,
    ) -> Result<Proof> {
        // A start before a cut: only its `up` tells it from a process of the same version.
        let since = &self.since[at(slot)];
        if id.is_none() && since.is_none() && !self.told_apart(slot, process)? {
            self.since[at(slot)] = self.files.since(slot)?;
        }
        if let (None, Some(since)) = (&id, &mut self.since[at(slot)]) {
            let Some(up) = self.evidence.up(since, process).await? else {
                return Ok(Proof::Silent("it has not said on the hub that it is up"));
            };
            let noted = self.files.noted(slot)?.context("the slot has no program")?;
            if up.running_commit != Some(noted.commit()?) {
                let runs = up.running_commit.as_deref().unwrap_or("no known commit");
                let why = format!("its program is of {runs}, not of {}", noted.release);
                return Err(Unhealthy { slot, why }.into());
            }
            *id = Some(up.id);
        }
        let most = until.saturating_duration_since(Instant::now());
        let Some(said) = self.evidence.health(most).await? else {
            return Ok(Proof::Silent("it gives no health"));
        };
        if !self.is_of(&said, slot, process, id.as_deref())? {
            return Ok(Proof::Silent("only another process gives health"));
        }
        if let Some(failing) = said.failing() {
            return Ok(Proof::Fails(failing));
        }
        Ok(Proof::Healthy(said.id))
    }

    /// Mend until nothing is left to mend. A slot that does not get healthy takes another
    /// round. That can happen twice: the other slot, which takes over then, can fail too.
    async fn mend(&mut self) -> Result<()> {
        let mut failed = 0;
        for _ in 0..6 {
            self.settle_fence()?;
            self.before = Some(self.evidence.tail().await?);
            let steps = match pair::mend(&self.seen().await?) {
                // Only a roll helps, and `look` says so.
                Err(Refused::NoProgram(_)) => return Ok(()),
                steps => steps?,
            };
            if steps.is_empty() {
                return Ok(());
            }
            match self.run(&steps).await {
                Err(e) if e.is::<Unhealthy>() && failed < 2 => {
                    tell(&format!("{e:#}"));
                    failed += 1;
                }
                done => done?,
            }
        }
        bail!("the pair does not settle: `look` says how it is now")
    }

    /// Do the steps of a `roll` or a `back`. If one fails, the pair is mended at once.
    async fn go(&mut self, steps: &[Step]) -> Result<()> {
        let Err(why) = self.run(steps).await else {
            return Ok(());
        };
        if hub_away(&why) {
            return Err(why.context("cut off, as the hub is away: `mend` once it is back"));
        }
        tell(&format!("{why:#}"));
        match self.mend().await {
            Ok(()) => Err(why.context("not done, and the pair is mended")),
            Err(e) => Err(why.context(format!("not done, and `mend` is needed ({e:#})"))),
        }
    }

    async fn roll(&mut self, release: &str, file: &Path, digest: &str) -> Result<()> {
        let digest = digest.to_ascii_lowercase();
        let known = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        ensure!(known, "SHA256 is 64 hexadecimal digits");
        Image::parse(release).context("the release is COMMIT.BUILD")?;
        self.before = Some(self.evidence.tail().await?);
        let steps = pair::roll(&self.seen().await?, release)?;
        let put = steps.iter().find_map(|step| match step {
            Step::Put(slot, _) => Some(*slot),
            _ => None,
        });
        if let Some(slot) = put {
            // Checked before anything changes.
            self.files.stage(slot, file, &digest)?;
            self.digest = Some(digest);
        } else {
            let journal = self.files.journal()?.context("no journal")?;
            let has = self.files.noted(journal.slot().other())?;
            let same = has.is_some_and(|has| has.digest == digest);
            ensure!(same, "the idle slot has {release} with another SHA-256");
        }
        self.go(&steps).await
    }

    async fn back(&mut self) -> Result<()> {
        self.before = Some(self.evidence.tail().await?);
        let steps = pair::back(&self.seen().await?)?;
        self.go(&steps).await
    }

    async fn look(&self) -> Result<(Seen, Look)> {
        let seen = self.seen().await?;
        let look = pair::look(&seen);
        Ok((seen, look))
    }
}

/// The word of a person for what is needed, and `mend` and so on as the command has them.
fn needs(needs: &Needs) -> (&'static str, String) {
    match needs {
        Needs::Nothing => ("nothing", "nothing".into()),
        Needs::Time => (
            "time",
            "time: the slot in charge has not answered yet".into(),
        ),
        Needs::Mend => ("mend", "`mend`".into()),
        Needs::Back => ("back", "`back`, or a `roll` of a new version".into()),
        Needs::Roll => ("roll", "a `roll` of a new version".into()),
        Needs::Hand(why) => ("hand", why.to_string()),
    }
}

fn shown(unit: &str, seen: &Seen, look: &Look) -> Done {
    let mut lines = vec![];
    let mut value = json!({
        "unit": unit,
        "journal": seen.journal.and_then(Selection::text),
        "in_charge": look.in_charge.map(Slot::letter),
        "before": look.before,
        "ending": look.ending.map(Slot::letter),
        "needs": needs(&look.needs).0,
    });
    for slot in [Slot::A, Slot::B] {
        let found = seen.at(slot);
        let service = match found.service {
            Service::Stopped => "stopped",
            Service::Runs => "runs",
            Service::Stopping => "finishes its work",
        };
        let health = match found.health {
            Health::Unknown => "unknown",
            Health::Good => "good",
            Health::Bad => "bad",
        };
        let release = found.release.as_deref();
        let mark = release.map(|_| found.mark.word());
        value[slot.letter()] = json!({
            "release": release, "mark": mark, "service": service,
            "boots": found.boots, "health": health,
        });
        let charge = match look.in_charge == Some(slot) {
            true => "in charge",
            false => "not in charge",
        };
        let program = match (release, mark) {
            (Some(release), Some(mark)) => format!("{release} ({mark})"),
            _ => "no program".into(),
        };
        let boots = match found.boots {
            true => "starts at boot",
            false => "does not start at boot",
        };
        let letter = slot.letter();
        lines.push(format!(
            "slot {letter}: {charge}, {program}, {service}, {boots}, health {health}"
        ));
    }
    let before = look.before.as_deref().unwrap_or("nothing");
    lines.push(format!("back goes to: {before}"));
    lines.push(format!("needs: {}", needs(&look.needs).1));
    Done::new(value, lines.join("\n"))
}

enum Verb<'a> {
    Look,
    Roll {
        release: &'a str,
        file: &'a Path,
        digest: &'a str,
    },
    Back,
    Mend,
}

fn parse<'a>(args: &'a [&'a str]) -> Result<(&'a str, Verb<'a>), Usage> {
    Ok(match args {
        ["look", unit] => (unit, Verb::Look),
        ["roll", unit, release, file, digest] => {
            let file = Path::new(file);
            let verb = Verb::Roll {
                release,
                file,
                digest,
            };
            (unit, verb)
        }
        ["back", unit] => (unit, Verb::Back),
        ["mend", unit] => (unit, Verb::Mend),
        _ => return Err(Usage(USAGE.into())),
    })
}

/// One verb on one pair, and how the pair is then.
async fn call(
    unit: &str,
    verb: Verb<'_>,
    config: &Config,
    waits: Waits,
    manager: &dyn Manager,
    evidence: &dyn Evidence,
) -> Result<Done> {
    let mut pair = Pair::open(config, waits, manager, evidence)?;
    // One command at a time. `look` changes nothing, so it can look at one that is at work.
    let _lock = match verb {
        Verb::Look => None,
        _ => Some(pair.files.lock()?),
    };
    match verb {
        Verb::Look => {}
        Verb::Roll {
            release,
            file,
            digest,
        } => pair.roll(release, file, digest).await?,
        Verb::Back => pair.back().await?,
        Verb::Mend => pair.mend().await?,
    }
    let (seen, look) = pair.look().await?;
    let mut done = shown(unit, &seen, &look);
    done.value["limits"] = json!(waits);
    if look.needs != Needs::Nothing {
        let why = NotReady(format!("the pair needs: {}", needs(&look.needs).1));
        let error = cli::WithValue::new(why, done.value).text(done.text);
        return Err(error.into());
    }
    Ok(done)
}

struct Cli;

impl Command for Cli {
    fn unit(&self) -> &str {
        "deploy"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn run(&self, ctx: &Ctx) -> Result<Done> {
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let (unit, verb) = parse(&args)?;
        if ctx.request.is_some() {
            return Err(Usage(USAGE.into()).into());
        }
        let manager = manager()?;
        let settings: Settings = hgl_ai_kit::settings::load_from(&ctx.host_file()?, "deploy")?;
        let config = settings.windows.get(unit);
        let config = config.with_context(|| format!("no [deploy.windows.{unit}]"))?;
        config.check()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let clock = Arc::new(UtcClock);
            let hub = NatsHub::connect(&settings.hub, &settings.credential, clock).await?;
            let local = Waits::local(config);
            let waits = match hub.doc_get("doc.rules.rules").await {
                Ok(Some(doc)) => match local.with_rules(&doc.value, &settings.host) {
                    Ok(waits) => waits,
                    Err(why) => {
                        tell(&format!(
                            "Windows deployment rules refused: {why}. Using local waits."
                        ));
                        local
                    }
                },
                Ok(None) | Err(HubError::Denied { .. }) => local,
                Err(_) => {
                    tell("Cannot read Windows deployment rules. Using local waits.");
                    local
                }
            };
            let ask = Duration::from_secs(waits.ask_seconds);
            let evidence = HubEvidence::new(Arc::new(hub), unit, &settings.host, ask);
            call(unit, verb, config, waits, manager.as_ref(), &evidence).await
        })
    }
}

pub fn main() -> std::process::ExitCode {
    cli::main(&Cli)
}
