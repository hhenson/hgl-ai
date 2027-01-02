//! The four verbs of the privileged helper. Each configured unit has its
//! own executable, private stage and A/B journal. No message supplies a path.
use super::*;
use base64::Engine;
pub use image::Image;
use limits::{Limits, Live};
use slots::{Selection, Slot};
use std::{fs::File, io::Write, path::Path};
use tokio::{process::Command, time::Instant};

/// Of a command's output. No setting: a receipt is two lines and a health answer one
/// document, so more than this is no answer.
const LIMIT: u64 = 128 * 1024;
/// In the stage of a service on a Mac: the PID of the process that the agent proved healthy.
/// The drain keeps that process and no other.
pub(crate) const PROVED: &str = "proved";
/// In the stage of a service on Linux: the next drain asks the old process once more to hand
/// over, which the switch alone does once. No other unit may get a second stop signal: it
/// would cut the work of its old process short.
const AGAIN: &str = "again";

/// What a call of the helper needs of the host. A test gives the time and plays the helper.
pub(crate) trait System: Send + Sync {
    /// Each deadline of a call is counted from it.
    fn now(&self) -> Instant;
    /// Run a command until its own deadline. An install holds its reservation meanwhile.
    fn run(&self, cmd: &sys::Cmd, reservation: Option<File>) -> std::io::Result<sys::Output>;
}

struct Native;

impl System for Native {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn run(&self, cmd: &sys::Cmd, reservation: Option<File>) -> std::io::Result<sys::Output> {
        match reservation {
            Some(file) => sys::run_reserved(cmd, file),
            None => sys::run_command(cmd),
        }
    }
}

/// The host that this process runs on.
pub(crate) fn host() -> Arc<dyn System> {
    Arc::new(Native)
}

#[derive(Deserialize)]
pub struct Config {
    pub platform: String,
    pub units: Map<String, Local>,
    /// Units that this agent does not roll. It only reports their version.
    #[serde(default)]
    pub observed: Map<String, Watched>,
    pub reboot: PathBuf,
    pub lock: PathBuf,
}
#[derive(Deserialize)]
pub struct Local {
    pub helper: PathBuf,
    pub stage: PathBuf,
    pub binary: PathBuf,
    pub artifact: String,
    pub service: bool,
    #[serde(skip)]
    pub(crate) host_file: PathBuf,
    /// Those in force, which the agent reads again at each pass.
    #[serde(skip)]
    pub(crate) live: Live,
    #[serde(skip, default = "host")]
    pub(crate) system: Arc<dyn System>,
}
/// The program of a unit that the agent only observes.
#[derive(Deserialize)]
pub struct Watched {
    pub binary: PathBuf,
    #[serde(skip)]
    pub(crate) host_file: PathBuf,
}
impl Watched {
    /// The answer of its health command. With a failed check that command ends in an
    /// error, and its answer still says which program gave it.
    pub(crate) async fn health(&self) -> Result<Value> {
        ensure!(self.binary.is_absolute(), "`binary` must be absolute");
        let out = ask_health(&self.binary, &self.host_file).await?;
        serde_json::from_slice(&out.stdout).context("no health answer")
    }
}
#[derive(Clone, Debug)]
pub enum Inspection {
    Complete {
        installed: Image,
        previous: Option<Image>,
    },
    Incomplete {
        candidate: Image,
        prior: Image,
    },
}
pub(crate) fn receipt(line: &str, verb: &str) -> Result<(Image, Image)> {
    let Some((a, b)) = line
        .strip_prefix(verb)
        .and_then(|s| s.strip_prefix(' '))
        .and_then(|s| s.split_once(" over "))
    else {
        bail!("missing helper receipt");
    };

    Ok((Image::parse(a)?, Image::parse(b)?))
}
pub(crate) fn parse(out: &str) -> Result<Inspection> {
    let mut lines = out.lines();
    let first = lines.next().context("empty helper receipt")?;
    if first.starts_with("install ") || first.starts_with("rollback ") {
        let (candidate, prior) = if first.starts_with("rollback ") {
            let (p, c) = receipt(first, "rollback")?;
            (c, p)
        } else {
            receipt(first, "install")?
        };
        ensure!(lines.next().is_none(), "extra receipt");
        return Ok(Inspection::Incomplete { candidate, prior });
    }
    let installed = Image::parse(
        first
            .strip_prefix("installed ")
            .context("invalid installed stamp")?,
    )?;
    let previous = match lines.next().and_then(|s| s.strip_prefix("previous ")) {
        Some("none") => None,
        Some(s) => Some(Image::parse(s)?),
        None => bail!("invalid previous stamp"),
    };
    ensure!(lines.next().is_none(), "extra receipt");
    Ok(Inspection::Complete {
        installed,
        previous,
    })
}

/// A piece of the program did not come, however often it was asked for. The last silence or
/// refusal is its source, so `passing` goes by that one.
#[derive(Debug, thiserror::Error)]
#[error("{why} (bytes {bytes}, asked {tries} times, fetch_tries)")]
struct Unfetched {
    why: String,
    bytes: String,
    tries: usize,
}

/// Why an order ends whose check failed. The fleet sees it, so an error that can hold a
/// path of the host is left out.
pub(crate) fn check_refused(e: &anyhow::Error) -> String {
    match e.downcast_ref::<Unfetched>() {
        Some(e) => format!("check refused: {e}"),
        None => "check refused".into(),
    }
}

/// The report of the agent that calls a helper. At most one wait runs between two
/// saves of it, so a host at work is never taken for one that is gone.
#[async_trait::async_trait]
pub trait Report: Send {
    /// Save it, if a wait ran since the last save. For each wait that follows another.
    async fn before_wait(&mut self) -> Result<()>;
    /// Between the short steps of a long wait: save it once it is due.
    async fn while_waiting(&mut self) -> Result<()>;
    /// The last wait before the incoming slot starts: `before_wait`, then a look at whether
    /// the flight is still under way. Ended, it fails with `Withdrawn`, and nothing starts.
    async fn before_start(&mut self) -> Result<()> {
        self.before_wait().await
    }
    /// The end of the look of `before_start`: one deadline for the whole start. The agent
    /// can be suspended and the start can wait in queues, so the place that starts the slot
    /// asks it again, at the start itself.
    fn authority(&self) -> Result<Authority> {
        bail!("no authorisation")
    }
}

/// The end of the authorisation that a start rests on, with the clock that measures it. It
/// goes with the request to the place that starts the slot, which asks `permit` there,
/// after every wait before it. Wall time, so a suspension counts.
#[derive(Clone)]
pub struct Authority {
    until: hgl_ai_kit::Time,
    clock: std::sync::Arc<dyn hgl_ai_kit::clock::Clock>,
}
impl Authority {
    pub fn new(
        until: hgl_ai_kit::Time,
        clock: std::sync::Arc<dyn hgl_ai_kit::clock::Clock>,
    ) -> Self {
        Self { until, clock }
    }
    /// Past its end it fails with `Deferred`: nothing may start.
    pub fn permit(&self) -> Result<()> {
        ensure!(self.clock.now() <= self.until, Deferred);
        Ok(())
    }
}

/// The flight ended while the hand-over waited: withdraw the install, with no failure.
#[derive(Debug)]
pub struct Withdrawn;
impl std::fmt::Display for Withdrawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the flight ended before the incoming slot started")
    }
}
impl std::error::Error for Withdrawn {}

/// The look at the set is too old to start the slot on: look again at the next pass.
#[derive(Debug)]
pub struct Deferred;
impl std::fmt::Display for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the look at the set was too old to start the incoming slot")
    }
}
impl std::error::Error for Deferred {}

/// What the helper saw at the end of `Helper::settle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    Done,
    /// Only one process of the unit is left: that of the version put back, which can be
    /// running since before the roll.
    Alone,
    /// A process that was told to stop still works. Nothing failed: ask again.
    Pending,
}

#[async_trait::async_trait]
pub trait Helper: Send + Sync {
    async fn inspect(&self) -> Result<Inspection>;
    async fn inspect_before(&self, _deadline: Instant) -> Result<Inspection> {
        self.inspect().await
    }
    async fn check(
        &self,
        h: &dyn Hub,
        build: &Value,
        main: &Image,
        base: &Image,
        report: &mut dyn Report,
    ) -> Result<()>;
    async fn install(&self) -> Result<()>;
    async fn rollback(&self) -> Result<()>;
    async fn hand_over(&self, report: &mut dyn Report) -> Result<()>;
    /// Name the process that was found healthy, right before `settle(true)`.
    async fn prove(&self, _pid: u32) -> Result<()> {
        Ok(())
    }
    /// End the hand-over, by the new version or by the one put back.
    async fn settle(&self, success: bool) -> Result<Settled>;
    /// The new process still stands by after the switch: ask the old one again to hand over.
    /// It does not wait for that, and tells nothing of the old one.
    async fn ask_again(&self) -> Result<()> {
        Ok(())
    }
    /// The roll of this unit is over only once its new process says that it took over.
    fn takes_over(&self, unit: &str) -> bool {
        takeover::UNITS.contains(&unit)
    }
    async fn command_health(&self) -> Result<Value>;
    fn install_in_flight(&self) -> Result<bool> {
        Ok(false)
    }
    /// This process runs the program that is installed now, and not one it replaced.
    fn runs_here(&self) -> bool {
        true
    }
    /// Remove what a roll of deploy itself noted at this path, also on the disk.
    fn unmark(&self, marker: &Path) -> Result<()> {
        crate::marker::remove(marker)
    }
}

async fn invoke(
    system: &Arc<dyn System>,
    path: &Path,
    verb: &str,
    reservation: Option<File>,
    until: Instant,
    authority: Option<Authority>,
    limits: &Limits,
) -> Result<String> {
    ensure!(path.is_absolute(), "helper must be absolute");
    let mut cmd = sys::Cmd::new("/usr/bin/sudo").args([
        "-n",
        "--",
        path.to_str().context("invalid helper path")?,
    ]);
    if matches!(verb, "status" | "check") {
        cmd = cmd.arg("--supervised");
    }
    if verb == "install" {
        cmd = cmd.arg("--reserved");
    }
    let cmd = cmd
        .arg(verb)
        .bounded_output(LIMIT)
        .exit_poll(limits.exit_poll())
        .finish_by(until.into_std());
    let system = system.clone();
    let out = tokio::task::spawn_blocking(move || {
        // After the wait for a thread: the last look before the program starts.
        if let Some(authority) = &authority {
            authority.permit()?;
        }
        Ok::<_, anyhow::Error>(system.run(&cmd, reservation)?)
    })
    .await??;
    supervised(verb, out)
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct CommandFailure(String);

// Only fixed helper messages may be logged. Other stderr can contain
// paths, command arguments or private output from a service manager.
fn diagnostic(stderr: &str) -> &str {
    match stderr.trim() {
        s @ ("deploy: busy"
        | "deploy: check required"
        | "deploy: standby busy"
        | "deploy: incomplete transaction"
        | "deploy: executable reservation required"
        | "deploy: digest mismatch or incomplete deployment"
        | "deploy: no install to roll back") => s,
        "" => "no diagnostic",
        s if s.contains("No space left on device") => "no space left on device",
        s if s.contains("Permission denied") => "permission denied",
        _ => "diagnostic redacted",
    }
}

fn supervised(verb: &str, out: sys::Output) -> Result<String> {
    if out.timed_out || !out.ok() || out.stdout_invalid || out.stdout.len() >= LIMIT as usize {
        let reason = match (out.timed_out, out.code) {
            (true, _) => format!("{verb} timed out"),
            (_, None) => format!("{verb} terminated by signal"),
            (_, Some(0)) => format!("{verb} returned invalid output"),
            (_, Some(code)) => format!("{verb} exited with code {code}"),
        };
        tracing::warn!(%verb, %reason, diagnostic = diagnostic(&out.stderr), "deploy command failed");
        return Err(CommandFailure(reason).into());
    }
    if matches!(verb, "status" | "check") {
        ensure!(
            out.stderr.lines().any(|s| s == "deploy: supervised"),
            "missing deployment supervisor"
        );
    }
    Ok(out.stdout)
}

/// The command can fail after the switch. Keep only a path-free diagnostic
/// until the journal establishes what happened.
pub(crate) fn switch_cause(verb: &str, error: &anyhow::Error) -> Option<String> {
    if let Some(cause) = error.downcast_ref::<CommandFailure>() {
        return Some(cause.to_string());
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        tracing::warn!(%verb, kind = ?io.kind(), "deploy command error");
        if io.kind() == std::io::ErrorKind::TimedOut {
            return Some(format!("{verb} timed out"));
        }
        return Some(format!("{verb} I/O error ({:?})", io.kind()));
    }
    tracing::warn!(%verb, "deploy command failed, diagnostic redacted");
    None
}

pub(crate) fn switch_reason(verb: &str, summary: &str, result: Result<()>) -> String {
    match result.err().and_then(|error| switch_cause(verb, &error)) {
        Some(cause) => format!("{summary}: {cause}"),
        None => summary.into(),
    }
}

/// The builder's complete inventory of a build's kept artifacts.
const INVENTORY: &str = "artifacts/@artifacts.txt";
/// Bound on the inventory text kept in memory.
const INVENTORY_LIMIT: u64 = 16 * 1024 * 1024;

/// A path under `artifacts/<step>@first/` belongs to a failed attempt before retry.
fn is_first_attempt_artifact(path: &str) -> bool {
    path.strip_prefix("artifacts/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(step, _)| step.ends_with("@first"))
}

fn check_artifacts_total_field(obj: &Value) -> Result<()> {
    let Some(total) = obj.get("artifacts_total") else {
        return Ok(());
    };
    let total = total.as_u64().context("invalid artifacts_total")?;
    let shown = match obj.get("artifacts") {
        None => 0,
        Some(Value::Array(list)) => list.len() as u64,
        Some(_) => bail!("invalid artifacts"),
    };
    ensure!(total > shown, "invalid artifacts_total");
    Ok(())
}

/// Validate `artifacts_total` on steps and `first_attempt`: when present it must be an
/// integer strictly greater than `artifacts.len()` (`summary.v1`, hgl-ai#8918).
pub(crate) fn validate_artifacts_total(build: &Value) -> Result<()> {
    for step in build["steps"].as_array().into_iter().flatten() {
        check_artifacts_total_field(step)?;
        if let Some(first) = step.get("first_attempt") {
            ensure!(first.is_object(), "invalid first_attempt");
            check_artifacts_total_field(first)?;
        }
    }
    Ok(())
}

/// The host that keeps the artifacts of a verified build: that of the work it states, where
/// it did none itself. The builder there reads them with no look for their host first
/// (hgl-ai#6778).
fn artifact_host(build: &Value) -> Result<&str> {
    let reused = build["reused"]["host"].as_str();
    let host = reused.or_else(|| build["host"].as_str());
    host.context("missing artifact host")
}

impl Local {
    async fn helper(&self, verb: &str) -> Result<String> {
        let limits = self.live.get();
        let until = self.system.now() + limits.helper_wait();
        invoke(&self.system, &self.helper, verb, None, until, None, &limits).await
    }
    pub async fn verify_helper(&self) -> Result<()> {
        ensure!(
            matches!(self.inspect().await?, Inspection::Complete { .. }),
            "incomplete helper"
        );
        Ok(())
    }
    // The agent holds the host lock. Unlink first so even a stale hard
    // link cannot cause a write to the published file.
    fn staging_file(&self, name: &str) -> Result<tempfile::NamedTempFile> {
        let next = format!("{name}.next");
        match std::fs::remove_file(self.stage.join(&next)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(tempfile::Builder::new()
            .prefix(&next)
            .rand_bytes(0)
            .tempfile_in(&self.stage)?)
    }
    fn note_proved(&self, pid: u32) -> Result<()> {
        let mut file = self.staging_file(PROVED)?;
        writeln!(file, "{pid}")?;
        file.persist(self.stage.join(PROVED))?;
        Ok(())
    }
    async fn selection(&self) -> Result<Selection> {
        Selection::parse(&self.helper("selection").await?).context("invalid slot journal")
    }

    /// The answer for one range of an artifact or inventory, and the ID of the request that
    /// got it. A refusal is final for its ID and a silence can be a lost answer, so each try
    /// is a new request. `taken` is the request before, whose bytes are in the file: the
    /// builder can free them. A piece that did not come is never named so. Each try goes to
    /// `host`.
    #[allow(clippy::too_many_arguments)]
    async fn piece(
        &self,
        h: &dyn Hub,
        host: &str,
        build: &str,
        step: &str,
        bytes: &str,
        taken: Option<&str>,
        report: &mut dyn Report,
    ) -> Result<(String, Value)> {
        let mut body = json!({"id":build,"step":step,"bytes":bytes});
        if let Some(taken) = taken {
            body["taken"] = taken.into();
        }
        let mut tries = 0;
        loop {
            let limits = self.live.get();
            let draft = Draft::new("req.builder.artifact", body.clone()).host(host);
            let e = match ask_with_id(h, limits.ask_wait(), draft).await {
                Err(e) if e.is::<NoAnswer>() || e.is::<Refusal>() => e,
                other => return other,
            };
            tries += 1;
            let why = hgl_ai_kit::redact::single_line(&e.to_string(), 110);
            if tries >= limits.fetch_tries {
                let bytes = bytes.into();
                return Err(e.context(Unfetched { why, bytes, tries }));
            }
            tracing::warn!(%host, %build, %step, %bytes, tries, %why, "asking for the piece again");
            report.while_waiting().await?;
        }
    }

    /// Fetch `artifacts/@artifacts.txt` from `host` and verify that `self.artifact` is listed
    /// as an exact line outside `artifacts/<step>@first/`. Returns the last request ID so the
    /// program fetch that follows can mark it `taken`.
    async fn verify_in_inventory(
        &self,
        h: &dyn Hub,
        host: &str,
        build: &str,
        report: &mut dyn Report,
    ) -> Result<Option<String>> {
        let mut raw = Vec::new();
        let mut offset = 0;
        let mut size = None;
        let mut taken: Option<String> = None;
        loop {
            let bytes = format!("{offset}-{}", offset + 65536);
            let (id, reply) = self
                .piece(h, host, build, INVENTORY, &bytes, taken.as_deref(), report)
                .await?;
            let n = reply["size"].as_u64().context("missing artifact size")?;
            ensure!(
                n <= INVENTORY_LIMIT
                    && *size.get_or_insert(n) == n
                    && reply["mode"].as_u64().is_some(),
                "invalid artifact inventory"
            );
            let data = base64::engine::general_purpose::STANDARD.decode(string(&reply["data"]))?;
            ensure!(
                data.len() as u64 == (n - offset).min(65536),
                "incomplete artifact"
            );
            raw.extend_from_slice(&data);
            offset += data.len() as u64;
            taken = Some(id);
            if offset == n {
                break;
            }
            report.while_waiting().await?;
        }
        let text = String::from_utf8(raw).context("invalid artifact inventory")?;
        let found = text.lines().any(|line| {
            !line.is_empty() && !is_first_attempt_artifact(line) && line == self.artifact
        });
        ensure!(found, "missing program artifact");
        Ok(taken)
    }

    // Fetch exactly the configured program from the artifact list (or from the
    // complete inventory when a passed step's list was cut). An independent
    // receipt below binds its private copy to the streamed bytes.
    async fn snapshot(
        &self,
        h: &dyn Hub,
        build: &Value,
        main: &Image,
        report: &mut dyn Report,
    ) -> Result<String> {
        validate_artifacts_total(build)?;
        let steps = build["steps"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let listed = !is_first_attempt_artifact(&self.artifact)
            && steps.iter().any(|s| {
                s["status"] == "pass"
                    && s["artifacts"].as_array().is_some_and(|a| {
                        a.iter().any(|v| v.as_str() == Some(self.artifact.as_str()))
                    })
            });
        let cut = !listed
            && steps
                .iter()
                .any(|s| s["status"] == "pass" && s.get("artifacts_total").is_some());
        ensure!(listed || cut, "missing program artifact");
        let host = artifact_host(build)?;
        let mut taken: Option<String> = if cut {
            let taken = self
                .verify_in_inventory(h, host, &main.build, report)
                .await?;
            report.while_waiting().await?;
            taken
        } else {
            None
        };
        let mut file = self.staging_file("program")?;
        let mut offset = 0;
        let mut size = None;
        let mut hash = Sha256::new();
        loop {
            let bytes = format!("{offset}-{}", offset + 65536);
            let (id, reply) = self
                .piece(
                    h,
                    host,
                    &main.build,
                    &self.artifact,
                    &bytes,
                    taken.as_deref(),
                    report,
                )
                .await?;
            let n = reply["size"].as_u64().context("missing artifact size")?;
            ensure!(
                (1..=512 * 1024 * 1024).contains(&n)
                    && *size.get_or_insert(n) == n
                    && reply["mode"].as_u64().is_some_and(|m| m & 0o111 != 0),
                "invalid artifact"
            );
            let data = base64::engine::general_purpose::STANDARD.decode(string(&reply["data"]))?;
            ensure!(
                data.len() as u64 == (n - offset).min(65536),
                "incomplete artifact"
            );
            hash.update(&data);
            file.write_all(&data)?;
            offset += data.len() as u64;
            taken = Some(id);
            if offset == n {
                break;
            }
            report.while_waiting().await?;
        }
        file.as_file().sync_all()?;
        file.persist(self.stage.join("program"))?;
        let mut ticket = self.staging_file("commit")?;
        writeln!(ticket, "{}", main.stamp())?;
        ticket.persist(self.stage.join("commit"))?;
        Ok(hex::encode(hash.finalize()))
    }
}

#[async_trait::async_trait]
impl Helper for Local {
    async fn inspect(&self) -> Result<Inspection> {
        self.inspect_before(self.system.now() + self.live.get().inspect_once())
            .await
    }
    async fn inspect_before(&self, deadline: Instant) -> Result<Inspection> {
        let limits = self.live.get();
        let until = deadline.min(self.system.now() + limits.inspect_once());
        let s = invoke(
            &self.system,
            &self.helper,
            "status",
            None,
            until,
            None,
            &limits,
        )
        .await?;
        parse(&s)
    }
    async fn check(
        &self,
        h: &dyn Hub,
        build: &Value,
        main: &Image,
        base: &Image,
        report: &mut dyn Report,
    ) -> Result<()> {
        if self.service {
            ensure!(
                matches!(self.selection().await?, Selection::Active(_)),
                "standby busy"
            );
            report.before_wait().await?;
        }
        let hash = self.snapshot(h, build, main, report).await?;
        report.before_wait().await?;
        let out = self.helper("check").await?;
        let mut lines = out.lines();
        ensure!(
            lines.next() == Some(hash.as_str())
                && receipt(lines.next().unwrap_or_default(), "checked")?
                    == (main.clone(), base.clone())
                && lines.next().is_none(),
            "check refused"
        );
        Ok(())
    }
    async fn install(&self) -> Result<()> {
        let reservation = File::open(&self.binary)?;
        reservation.try_lock()?;
        let limits = self.live.get();
        let until = self.system.now() + limits.helper_wait();
        invoke(
            &self.system,
            &self.helper,
            "install",
            Some(reservation),
            until,
            None,
            &limits,
        )
        .await?;
        Ok(())
    }
    fn install_in_flight(&self) -> Result<bool> {
        let file = File::open(&self.binary)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
    fn runs_here(&self) -> bool {
        let own = upgrade::own_program();
        own.is_some() && own == upgrade::BinaryId::of(&self.binary).ok()
    }
    async fn rollback(&self) -> Result<()> {
        self.helper("rollback").await?;
        Ok(())
    }
    async fn hand_over(&self, report: &mut dyn Report) -> Result<()> {
        if !self.service {
            return Ok(());
        }
        match self.selection().await? {
            Selection::Active(slot) => {
                // One command deadline, taken before the save and the read of the set that
                // follow, covers all three: nothing starts later than `helper_seconds` after the
                // save began, and no service round can end the flight for a report that
                // has just been saved before then (hgl-ai#4658, ruling).
                let limits = self.live.get();
                let until = self.system.now() + limits.helper_wait();
                report.before_start().await?;
                // Its end goes with the request, and the start itself asks it again.
                let authority = report.authority()?;
                let verb = match slot.other() {
                    Slot::A => "start-a",
                    Slot::B => "start-b",
                };
                invoke(
                    &self.system,
                    &self.helper,
                    verb,
                    None,
                    until,
                    Some(authority),
                    &limits,
                )
                .await?;
            }
            Selection::Starting(_) | Selection::Switching(_) => {}
            Selection::Legacy => bail!("unpaired service"),
            Selection::Failed(_) => bail!("invalid slot journal"),
        }
        Ok(())
    }
    async fn prove(&self, pid: u32) -> Result<()> {
        // Linux's helper binds its drain to readiness, by the service manager.
        if self.service && cfg!(target_os = "macos") {
            self.note_proved(pid)?;
        }
        Ok(())
    }
    async fn settle(&self, success: bool) -> Result<Settled> {
        if !self.service {
            return Ok(Settled::Done);
        }
        let verb = if success { "drain" } else { "abandon" };
        let out = self.helper(verb).await?;
        // Linux's helper says neither, so there a new start is the only proof.
        Ok(match out.as_str() {
            "alone\n" => Settled::Alone,
            "pending\n" => Settled::Pending,
            _ => Settled::Done,
        })
    }
    async fn ask_again(&self) -> Result<()> {
        // launchd signals a service that it unloads once. The helper of a Mac has no other way.
        if self.service && cfg!(target_os = "linux") {
            self.staging_file(AGAIN)?.persist(self.stage.join(AGAIN))?;
            self.helper("drain").await?;
        }
        Ok(())
    }
    async fn command_health(&self) -> Result<Value> {
        let most = self.live.get().command_health();
        let answer = ask_health(&self.binary, &self.host_file);
        let out = tokio::time::timeout(most, answer).await??;
        ensure!(out.status.success(), "command health failed");
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

/// `PROGRAM --json health`, with this host file and only the lookup variables. It is
/// ended once nobody waits for it.
async fn ask_health(program: &Path, host_file: &Path) -> Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = Command::new(program)
        .args(["--json", "health"])
        .env_clear()
        .env(hgl_ai_kit::settings::HOST_FILE_ENV, host_file)
        .envs(
            ["HOME", "XDG_CONFIG_HOME", "PATH"]
                .into_iter()
                .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let pipe = child.stdout.take().context("missing health pipe")?;
    let stdout = match health_answer(pipe).await {
        Ok(bytes) => bytes,
        Err(error) => {
            child.kill().await?;
            return Err(error);
        }
    };
    Ok(std::process::Output {
        status: child.wait().await?,
        stdout,
        stderr: Vec::new(),
    })
}

async fn health_answer(pipe: impl tokio::io::AsyncRead + Unpin) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    pipe.take(LIMIT).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() < LIMIT as usize, "too long an answer");
    Ok(bytes)
}

pub(crate) async fn reboot(system: &Arc<dyn System>, path: &Path, limits: &Limits) -> Result<()> {
    let until = system.now() + limits.reboot_wait();
    invoke(system, path, "reboot", None, until, None, limits).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, sync::Mutex};

    #[tokio::test(start_paused = true)]
    async fn an_oversized_answer_is_rejected_without_reading_the_rest() {
        let data = vec![b'x'; LIMIT as usize + 1];
        let mut pipe = data.as_slice();
        assert!(health_answer(&mut pipe).await.is_err());
        assert_eq!(pipe, b"x");
        assert_eq!(health_answer(pipe).await.unwrap(), b"x");
    }
    const A: &str = "1111111111111111111111111111111111111111.20261218-160000-000000";
    const B: &str = "2222222222222222222222222222222222222222.20261218-160001-000001";
    fn status(text: String) -> sys::Output {
        sys::Output {
            stdout: text,
            code: Some(0),
            stderr: "deploy: supervised\n".into(),
            ..Default::default()
        }
    }
    /// The start asks its authorisation again where the program starts, after the wait for
    /// a thread of the pool: one past its end starts nothing, whatever came before
    /// (hgl-ai#4647). The helper is no file, so a start that went on would fail otherwise.
    #[tokio::test(start_paused = true)]
    async fn a_start_past_the_end_of_its_authorisation_runs_no_program() {
        let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
        let until = hgl_ai_kit::clock::Clock::now(&clock) + chrono::Duration::seconds(30);
        let authority = Authority::new(until, std::sync::Arc::new(clock.clone()));
        authority.permit().unwrap();
        clock.advance(chrono::Duration::seconds(31));
        let path = Path::new("/no/such/helper");
        let limits = Limits::default();
        let until = Instant::now() + limits.helper_wait();
        let error = invoke(
            &host(),
            path,
            "start-a",
            None,
            until,
            Some(authority),
            &limits,
        )
        .await
        .unwrap_err();
        assert!(error.is::<Deferred>(), "{error:#}");
    }
    /// The time moves only as a test says, and each call of the helper gets the next answer.
    struct Played {
        now: Mutex<Instant>,
        /// How far each read moves the time on, for the next one.
        tick: Mutex<Duration>,
        answers: Mutex<VecDeque<String>>,
        calls: Mutex<Vec<Call>>,
    }
    /// The verb, the deadline that its command got and whether it held a reservation.
    type Call = (String, Instant, bool);
    fn call(verb: &str, until: Instant) -> Call {
        (verb.into(), until, verb == "install")
    }
    impl Played {
        fn new(answers: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                now: Mutex::new(Instant::now()),
                tick: Mutex::default(),
                answers: Mutex::new(answers.iter().map(|s| s.to_string()).collect()),
                calls: Mutex::default(),
            })
        }
        fn advance(&self, by: Duration) {
            *self.now.lock().unwrap() += by;
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
        /// A service whose helper is played.
        fn local(self: &Arc<Self>, binary: &Path) -> Local {
            Local {
                helper: "/helper".into(),
                stage: "/stage".into(),
                binary: binary.into(),
                artifact: "program".into(),
                service: true,
                host_file: PathBuf::new(),
                live: Live::default(),
                system: self.clone(),
            }
        }
    }
    impl System for Played {
        fn now(&self) -> Instant {
            let now = *self.now.lock().unwrap();
            self.advance(*self.tick.lock().unwrap());
            now
        }
        fn run(&self, cmd: &sys::Cmd, reservation: Option<File>) -> std::io::Result<sys::Output> {
            let verb = cmd.args.last().unwrap().clone();
            let until = Instant::from_std(cmd.deadline.unwrap());
            let call = (verb, until, reservation.is_some());
            self.calls.lock().unwrap().push(call);
            let answer = self.answers.lock().unwrap().pop_front();
            Ok(status(answer.expect("a call without an answer")))
        }
    }
    fn clean() -> String {
        format!("installed {A}\nprevious {B}\n")
    }
    #[tokio::test(start_paused = true)]
    async fn each_call_has_its_whole_wait_from_the_given_time() {
        let binary = tempfile::NamedTempFile::new().unwrap();
        let system = Played::new(&[&clean(), "", "", "pending\n", ""]);
        let (local, limits) = (system.local(binary.path()), Limits::default());
        // A day after the start of the test: only the given time counts.
        system.advance(Duration::from_secs(86_400));
        local.inspect().await.unwrap();
        local.install().await.unwrap();
        local.rollback().await.unwrap();
        assert_eq!(local.settle(true).await.unwrap(), Settled::Pending);
        let given: Arc<dyn System> = system.clone();
        reboot(&given, Path::new("/reboot"), &limits).await.unwrap();
        let from = system.now();
        let want = [
            call("status", from + limits.inspect_once()),
            call("install", from + limits.helper_wait()),
            call("rollback", from + limits.helper_wait()),
            call("drain", from + limits.helper_wait()),
            call("reboot", from + limits.reboot_wait()),
        ];
        assert_eq!(system.calls(), want);
    }
    /// hgl-ai#8557: only the note tells the helper that a second signal is wanted.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_drain_is_noted_as_a_repeat_only_if_the_old_process_is_asked_again() {
        let stage = tempfile::tempdir().unwrap();
        let system = Played::new(&["", ""]);
        let mut local = system.local(Path::new("/binary"));
        local.stage = stage.path().into();
        local.settle(true).await.unwrap();
        assert!(!stage.path().join(AGAIN).exists());
        local.ask_again().await.unwrap();
        assert!(stage.path().join(AGAIN).exists());
        let until = system.now() + Limits::default().helper_wait();
        assert_eq!(system.calls(), vec![call("drain", until); 2]);
    }
    #[tokio::test(start_paused = true)]
    async fn an_inspection_ends_at_its_own_wait_or_the_deadline_of_the_caller() {
        let system = Played::new(&[&clean(), &clean(), &clean()]);
        let local = system.local(Path::new("/binary"));
        let second = Duration::from_secs(1);
        let own = system.now() + Limits::default().inspect_once();
        let deadline = own + second;
        // The deadline of the caller is the later one, then the same, then the earlier one.
        for _ in 0..3 {
            local.inspect_before(deadline).await.unwrap();
            system.advance(second);
        }
        let want = [own, deadline, deadline].map(|until| call("status", until));
        assert_eq!(system.calls(), want);
    }
    #[tokio::test(start_paused = true)]
    async fn an_inspection_keeps_the_deadline_of_its_first_read_of_the_time() {
        let system = Played::new(&[&clean()]);
        let local = system.local(Path::new("/binary"));
        let (from, tick) = (system.now(), Duration::from_secs(1));
        *system.tick.lock().unwrap() = tick;
        local.inspect().await.unwrap();
        // It read the time twice, and the later read did not move its end.
        assert_eq!(system.now(), from + 2 * tick);
        let until = from + Limits::default().inspect_once();
        assert_eq!(system.calls(), [call("status", until)]);
    }
    /// Its save and its look at the set take this long.
    struct Slow(Arc<Played>, Duration);
    #[async_trait::async_trait]
    impl Report for Slow {
        async fn before_wait(&mut self) -> Result<()> {
            self.0.advance(self.1);
            Ok(())
        }
        async fn while_waiting(&mut self) -> Result<()> {
            unreachable!()
        }
        fn authority(&self) -> Result<Authority> {
            let clock = hgl_ai_kit::clock::ScriptedClock::at_epoch();
            let until = hgl_ai_kit::clock::Clock::now(&clock);
            Ok(Authority::new(until, Arc::new(clock)))
        }
    }
    /// hgl-ai#4658
    #[tokio::test(start_paused = true)]
    async fn the_deadline_of_a_start_counts_from_before_the_save_of_the_report() {
        let system = Played::new(&["a\n", ""]);
        let local = system.local(Path::new("/binary"));
        let (from, takes) = (system.now(), Duration::from_secs(20));
        let mut report = Slow(system.clone(), takes);
        local.hand_over(&mut report).await.unwrap();
        assert_eq!(system.now(), from + takes);
        let until = from + Limits::default().helper_wait();
        let want = ["selection", "start-b"].map(|verb| call(verb, until));
        assert_eq!(system.calls(), want);
    }
    #[derive(Default)]
    struct Parts(usize);
    #[async_trait::async_trait]
    impl Report for Parts {
        async fn before_wait(&mut self) -> Result<()> {
            unreachable!()
        }
        async fn while_waiting(&mut self) -> Result<()> {
            self.0 += 1;
            Ok(())
        }
    }
    const SIZE: usize = 3 * 65536 + 1;
    const RANGES: [&str; 4] = ["0-65536", "65536-131072", "131072-196608", "196608-262144"];
    /// What the builder does with one request.
    #[derive(Clone, Copy)]
    enum Play {
        Bytes,
        /// The bytes, of a file that nobody may execute.
        Plain,
        /// No answer reaches the hub, and the agent's wait ends.
        Lost,
        /// This refusal replaces the bytes before the agent reads them.
        Refused(&'static str),
    }
    struct Fetched {
        hash: Result<String>,
        asked: Vec<Message>,
        parts: usize,
        stage: tempfile::TempDir,
    }
    /// The bytes that the request asks for, of a byte slice with this mode.
    fn bytes_part(m: &Message, data: &[u8], mode: u32) -> Reply {
        let from = string(&m.body["bytes"])
            .split_once('-')
            .unwrap()
            .0
            .parse::<usize>()
            .unwrap();
        let end = data.len().min(from + 65536);
        let chunk = base64::engine::general_purpose::STANDARD.encode(&data[from..end]);
        Reply::value(json!({"size":data.len(),"mode":mode,"data":chunk}))
    }
    /// The bytes that the request asks for, of a program with this mode.
    fn part(m: &Message, mode: u32) -> Reply {
        let from = string(&m.body["bytes"]).split_once('-').unwrap().0;
        let left = SIZE - from.parse::<usize>().unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(vec![7; left.min(65536)]);
        Reply::value(json!({"size":SIZE,"mode":mode,"data":data}))
    }
    /// A passed build with the program, whose record says this of its hosts.
    fn built(hosts: Value) -> Value {
        let mut build = json!({"steps":[{"status":"pass","artifacts":["program"]}]});
        let fields = hosts.as_object().unwrap().clone();
        build.as_object_mut().unwrap().extend(fields);
        build
    }
    async fn fetch(plays: &[Play]) -> Fetched {
        fetch_of(&built(json!({"host":"host-a"})), plays).await
    }
    /// Fetch a program of `SIZE` bytes from the builder on `host-a`. The requests are played
    /// in their order, and those after the last play get their bytes. A request without an
    /// address would reach the builder on `host-b`, which gets none.
    async fn fetch_of(build: &Value, plays: &[Play]) -> Fetched {
        fetch_into(build, plays, tempfile::tempdir().unwrap()).await
    }
    async fn fetch_into(build: &Value, plays: &[Play], stage: tempfile::TempDir) -> Fetched {
        fetch_with(build, "program", b"", plays, stage).await
    }
    async fn fetch_with(
        build: &Value,
        artifact: &str,
        inventory: &[u8],
        plays: &[Play],
        stage: tempfile::TempDir,
    ) -> Fetched {
        use futures::StreamExt;
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.only("req.builder.artifact", &["deploy"]);
        hub.unit("builder", "builder", true);
        let deploy = hub.connect("deploy");
        let (builder, peer) = (hub.connect("builder.host-a"), hub.connect("builder.host-b"));
        let local = Local {
            helper: "/helper".into(),
            stage: stage.path().into(),
            binary: "/binary".into(),
            artifact: artifact.into(),
            service: false,
            host_file: PathBuf::new(),
            live: Live::default(),
            system: host(),
        };
        let mut asks = builder.addressed_requests("builder").await.unwrap();
        let mut others = peer.requests("builder").await.unwrap();
        let mut asked = Vec::new();
        let play = async {
            let mut plays = plays.iter().copied();
            loop {
                let ask = tokio::select! {
                    ask = asks.next() => ask.unwrap().unwrap(),
                    other = others.next() => {
                        let other = other.unwrap().unwrap();
                        panic!("a request to the peer: {:?}", other.message.unwrap().env);
                    }
                };
                let m = ask.message.as_ref().unwrap();
                asked.push(m.clone());
                let body = |reply: Reply| reply.body(&m.env.id);
                let reply_bytes = |mode: u32| {
                    if m.body["step"] == INVENTORY {
                        bytes_part(m, inventory, 0o644)
                    } else {
                        part(m, mode)
                    }
                };
                match plays.next().unwrap_or(Play::Bytes) {
                    Play::Bytes => builder.answer(m, body(reply_bytes(0o755))).await.unwrap(),
                    Play::Plain => builder.answer(m, body(reply_bytes(0o644))).await.unwrap(),
                    Play::Refused(why) => {
                        builder.answer(m, body(reply_bytes(0o755))).await.unwrap();
                        let (target, gone) = (m.reply_target().unwrap(), Reply::refused(why));
                        builder.replace_reply(&target, body(gone)).await.unwrap();
                    }
                    Play::Lost => clock.set(m.env.until.unwrap()),
                }
                ask.ack().await.unwrap();
            }
        };
        let mut parts = Parts::default();
        let main = Image::parse(A).unwrap();
        let hash = tokio::select! {
            hash = local.snapshot(&deploy, build, &main, &mut parts) => hash,
            () = play => unreachable!(),
        };
        Fetched {
            hash,
            asked,
            parts: parts.0,
            stage,
        }
    }
    /// The ranges asked for. Each request has its own ID and names the host that keeps the
    /// program. It names as taken the last one that got its bytes: those in `failed` got none.
    fn ranges(asked: &[Message], failed: &[usize]) -> Vec<String> {
        let ids: Set<_> = asked.iter().map(|m| &m.env.id).collect();
        assert_eq!(ids.len(), asked.len());
        let mut taken = None;
        for (n, m) in asked.iter().enumerate() {
            assert_eq!(m.env.host.as_deref(), Some("host-a"), "{n}");
            assert_eq!(m.body.get("taken").and_then(Value::as_str), taken, "{n}");
            if !failed.contains(&n) {
                taken = Some(m.env.id.as_str());
            }
        }
        let range = |m: &Message| string(&m.body["bytes"]).to_owned();
        asked.iter().map(range).collect()
    }
    fn check_whole(fetched: &Fetched) {
        use std::os::unix::fs::PermissionsExt;
        let want = vec![7u8; SIZE];
        let program = fetched.stage.path().join("program");
        // Nobody runs it from the stage. The helper makes its own copy executable.
        let mode = program.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let staged = std::fs::read(program).unwrap();
        assert!(staged == want, "{} bytes", staged.len());
        let hash = fetched.hash.as_ref().unwrap();
        assert_eq!(*hash, hex::encode(Sha256::digest(&want)));
        let commit = std::fs::read_to_string(fetched.stage.path().join("commit")).unwrap();
        assert_eq!(commit, format!("{A}\n"));
    }
    #[tokio::test(start_paused = true)]
    async fn a_fetch_reclaims_the_partial_program_of_a_killed_agent() {
        let stage = tempfile::tempdir().unwrap();
        let partial = stage.path().join("program.next");
        let prior = stage.path().join("prior");
        std::fs::write(&prior, b"prior").unwrap();
        std::fs::hard_link(&prior, &partial).unwrap();
        std::fs::write(stage.path().join("commit.next"), b"interrupted ticket").unwrap();
        let fetched = fetch_into(&built(json!({"host":"host-a"})), &[], stage).await;
        check_whole(&fetched);
        assert!(!partial.exists());
        assert_eq!(std::fs::read(prior).unwrap(), b"prior");
        assert!(!fetched.stage.path().join("commit.next").exists());
    }

    /// A fetch has no limit of its own, so the report can be saved between its parts.
    #[tokio::test(start_paused = true)]
    async fn a_fetch_lets_the_agent_report_after_each_part_but_the_last() {
        let fetched = fetch(&[]).await;
        check_whole(&fetched);
        assert_eq!(fetched.parts, 3);
        assert_eq!(ranges(&fetched.asked, &[]), RANGES);
    }
    /// hgl-ai#6778: the build that did the work can be another, on this host or not.
    #[tokio::test(start_paused = true)]
    async fn a_reused_build_is_fetched_from_the_host_that_did_the_work() {
        let reused = json!({"from":"20261218-150000-000000","host":"host-a","how":"pass"});
        for host in ["host-a", "host-b"] {
            let build = built(json!({"host":host,"reused":reused}));
            let fetched = fetch_of(&build, &[Play::Bytes, Play::Lost]).await;
            check_whole(&fetched);
            let want = [RANGES[0], RANGES[1], RANGES[1], RANGES[2], RANGES[3]];
            assert_eq!(ranges(&fetched.asked, &[1]), want);
        }
    }
    /// hgl-ai#6778
    #[tokio::test(start_paused = true)]
    async fn a_build_that_names_no_host_is_asked_of_nobody() {
        let fetched = fetch_of(&built(json!({})), &[]).await;
        let e = fetched.hash.unwrap_err();
        assert_eq!(e.to_string(), "missing artifact host");
        assert!(!passing(&e));
        assert!(fetched.asked.is_empty());
        assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
    }
    /// hgl-ai#6617
    #[tokio::test(start_paused = true)]
    async fn a_piece_that_did_not_come_is_alone_asked_for_again() {
        for play in [Play::Lost, Play::Refused("gone"), Play::Refused("late")] {
            let fetched = fetch(&[Play::Bytes, play]).await;
            check_whole(&fetched);
            // Once more, before the second try: the report can be saved between the waits.
            assert_eq!(fetched.parts, 4);
            let want = [RANGES[0], RANGES[1], RANGES[1], RANGES[2], RANGES[3]];
            assert_eq!(ranges(&fetched.asked, &[1]), want);
        }
    }
    /// hgl-ai#6617: silences and refusals share the tries, and the last one is told.
    #[tokio::test(start_paused = true)]
    async fn a_piece_that_never_comes_ends_the_fetch_and_stages_nothing() {
        let (gone, late) = (Play::Refused("gone"), Play::Refused("late"));
        let refused = "req.builder.artifact refused";
        for (plays, last, again) in [
            ([gone, gone, gone], format!("{refused}: gone"), false),
            ([gone, Play::Lost, late], format!("{refused}: late"), false),
            (
                [gone, late, Play::Lost],
                "no answer from req.builder.artifact".into(),
                true,
            ),
        ] {
            let fetched = fetch(&[&[Play::Bytes][..], &plays].concat()).await;
            let e = fetched.hash.unwrap_err();
            assert_eq!(
                check_refused(&e),
                format!("check refused: {last} (bytes 65536-131072, asked 3 times, fetch_tries)")
            );
            assert_eq!(passing(&e), again);
            let want = [RANGES[0], RANGES[1], RANGES[1], RANGES[1]];
            assert_eq!(ranges(&fetched.asked, &[1, 2, 3]), want);
            assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
        }
    }
    /// hgl-ai#6617: an answer to a later try is checked as the first one is.
    #[tokio::test(start_paused = true)]
    async fn a_piece_of_a_file_that_is_not_executable_ends_the_fetch() {
        for first in [Play::Lost, Play::Refused("gone")] {
            let fetched = fetch(&[Play::Bytes, first, Play::Plain]).await;
            let e = fetched.hash.unwrap_err();
            assert_eq!(e.to_string(), "invalid artifact");
            assert!(!passing(&e));
            let want = [RANGES[0], RANGES[1], RANGES[1]];
            assert_eq!(ranges(&fetched.asked, &[1, 2]), want);
            assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
        }
    }

    /// hgl-ai#8982: uncut records without the program fail without reading `@artifacts.txt`,
    /// including when only a non-passed step or `first_attempt` carries `artifacts_total`.
    #[tokio::test(start_paused = true)]
    async fn uncut_record_missing_program_does_not_read_inventory() {
        for build in [
            json!({
                "host": "host-a",
                "steps": [{"name": "pack", "status": "pass", "artifacts": ["artifacts/pack/other"]}]
            }),
            json!({
                "host": "host-a",
                "steps": [
                    {
                        "name": "compile",
                        "status": "fail",
                        "artifacts": ["artifacts/compile/a"],
                        "artifacts_total": 2
                    },
                    {
                        "name": "pack",
                        "status": "pass",
                        "first_attempt": {
                            "exit": 1,
                            "reason": "disk full",
                            "wall_ms": 1,
                            "log_bytes": 1,
                            "errors": 1,
                            "warnings": 0,
                            "artifacts": ["artifacts/pack@first/a"],
                            "artifacts_total": 2
                        },
                        "artifacts": ["artifacts/pack/other"]
                    }
                ]
            }),
        ] {
            let fetched = fetch_with(
                &build,
                "artifacts/pack/program",
                b"artifacts/pack/program\n",
                &[],
                tempfile::tempdir().unwrap(),
            )
            .await;
            let e = fetched.hash.unwrap_err();
            assert_eq!(e.to_string(), "missing program artifact");
            assert!(!passing(&e));
            assert!(fetched.asked.is_empty());
            assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
        }
    }

    /// hgl-ai#8982: when the program is already inside the cut `steps[].artifacts`, fetch it
    /// directly without reading `artifacts/@artifacts.txt`.
    #[tokio::test(start_paused = true)]
    async fn cut_record_with_program_inside_cut_skips_inventory() {
        let mut build: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/ok/bounded-artifacts.json"
        ))
        .unwrap();
        build["host"] = json!("host-a");
        let artifact = "artifacts/pack/contracts/builder/summary.v1.schema.json";
        let fetched = fetch_with(&build, artifact, b"", &[], tempfile::tempdir().unwrap()).await;
        check_whole(&fetched);
        assert_eq!(fetched.parts, 3);
        assert_eq!(ranges(&fetched.asked, &[]), RANGES);
        assert!(
            fetched
                .asked
                .iter()
                .all(|m| string(&m.body["step"]) == artifact)
        );
    }

    /// hgl-ai#8982: when a passed step is cut and the program is past the cut, read
    /// `artifacts/@artifacts.txt` (including across multiple chunks and retries) before fetching
    /// the program.
    #[tokio::test(start_paused = true)]
    async fn cut_record_with_program_past_cut_reads_inventory_then_fetches_program() {
        let mut build: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/ok/bounded-artifacts.json"
        ))
        .unwrap();
        build["host"] = json!("host-b");
        build["reused"] =
            json!({"from": "20261218-150000-000000", "host": "host-a", "how": "pass"});
        let artifact = "artifacts/pack/hgl-ai-deploy";
        // Build an inventory larger than one 64 KiB chunk so multi-range reads are exercised.
        let mut inventory = String::new();
        inventory.push_str("artifacts/pack@first/hgl-ai-deploy\n");
        for i in 0..2500 {
            inventory.push_str(&format!("artifacts/pack/filler-{i:05}-padding-line\n"));
        }
        inventory.push_str(&format!("{artifact}\n"));
        assert!(inventory.len() > 65536);

        let fetched = fetch_with(
            &build,
            artifact,
            inventory.as_bytes(),
            &[Play::Lost, Play::Bytes],
            tempfile::tempdir().unwrap(),
        )
        .await;
        check_whole(&fetched);
        let steps: Vec<_> = fetched
            .asked
            .iter()
            .map(|m| string(&m.body["step"]))
            .collect();
        assert_eq!(
            steps,
            [
                INVENTORY, INVENTORY, INVENTORY, artifact, artifact, artifact, artifact
            ]
        );
        // 1 failed inventory chunk + 2 succeeded inventory chunks + 4 program chunks = 7 requests;
        // while_waiting runs between every adjacent pair (6 times).
        assert_eq!(fetched.parts, 6);
        let want = [
            "0-65536",
            "0-65536",
            "65536-131072",
            RANGES[0],
            RANGES[1],
            RANGES[2],
            RANGES[3],
        ];
        assert_eq!(ranges(&fetched.asked, &[0]), want);
    }

    /// hgl-ai#8982: paths under `artifacts/<step>@first/` are failed attempts and never match.
    #[tokio::test(start_paused = true)]
    async fn first_attempt_artifacts_are_excluded_from_inventory() {
        let build = json!({
            "host": "host-a",
            "steps": [{
                "name": "pack",
                "status": "pass",
                "artifacts": ["artifacts/pack/other"],
                "artifacts_total": 3
            }]
        });
        for (artifact, inventory) in [
            (
                "artifacts/pack@first/program",
                "artifacts/pack@first/program\nartifacts/pack/other\n",
            ),
            (
                "artifacts/pack/program",
                "artifacts/pack@first/program\nartifacts/pack/other\n",
            ),
        ] {
            let fetched = fetch_with(
                &build,
                artifact,
                inventory.as_bytes(),
                &[],
                tempfile::tempdir().unwrap(),
            )
            .await;
            let e = fetched.hash.unwrap_err();
            assert_eq!(e.to_string(), "missing program artifact");
            assert!(!passing(&e));
            let steps: Vec<_> = fetched
                .asked
                .iter()
                .map(|m| string(&m.body["step"]))
                .collect();
            assert_eq!(steps, [INVENTORY]);
            assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
        }
    }

    /// hgl-ai#8982: when the program is absent from `@artifacts.txt` (or only a substring),
    /// fail with `"missing program artifact"` and do not fetch the program.
    #[tokio::test(start_paused = true)]
    async fn missing_or_partial_match_in_inventory_fails_without_fetching_program() {
        let build = json!({
            "host": "host-a",
            "steps": [{
                "name": "pack",
                "status": "pass",
                "artifacts": ["artifacts/pack/other"],
                "artifacts_total": 3
            }]
        });
        for inventory in [
            "",
            "artifacts/pack/other\nartifacts/pack/program-extra\nprefix/artifacts/pack/program\n",
        ] {
            let fetched = fetch_with(
                &build,
                "artifacts/pack/program",
                inventory.as_bytes(),
                &[],
                tempfile::tempdir().unwrap(),
            )
            .await;
            let e = fetched.hash.unwrap_err();
            assert_eq!(e.to_string(), "missing program artifact");
            assert!(!passing(&e));
            let steps: Vec<_> = fetched
                .asked
                .iter()
                .map(|m| string(&m.body["step"]))
                .collect();
            assert_eq!(steps, [INVENTORY]);
            assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
        }
    }

    /// hgl-ai#8982: reject `artifacts_total` that is not an integer strictly greater than
    /// `artifacts.len()` on steps and `first_attempt`, including the contract's `reader-bad`
    /// example even when the program is listed in `steps[].artifacts`.
    #[tokio::test(start_paused = true)]
    async fn artifacts_total_not_greater_is_rejected() {
        let mut reader_bad: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/reader-bad/artifacts-total-not-greater.json"
        ))
        .unwrap();
        reader_bad["host"] = json!("host-a");

        // Reject both when the target is listed in steps[].artifacts and when it is not.
        for artifact in ["artifacts/pack/one", "artifacts/pack/three"] {
            let fetched = fetch_with(
                &reader_bad,
                artifact,
                b"artifacts/pack/one\nartifacts/pack/two\nartifacts/pack/three\n",
                &[],
                tempfile::tempdir().unwrap(),
            )
            .await;
            let e = fetched.hash.unwrap_err();
            assert_eq!(e.to_string(), "invalid artifacts_total");
            assert!(!passing(&e));
            assert!(fetched.asked.is_empty());
            assert_eq!(std::fs::read_dir(fetched.stage.path()).unwrap().count(), 0);
        }

        // Also reject bad values on steps (float, negative, zero, less-than, null, string)
        // and on `first_attempt`.
        for bad in [
            json!({"steps": [{"status": "pass", "artifacts": ["a", "b"], "artifacts_total": 1}]}),
            json!({"steps": [{"status": "pass", "artifacts": [], "artifacts_total": 0}]}),
            json!({"steps": [{"status": "pass", "artifacts": ["a"], "artifacts_total": 2.0}]}),
            json!({"steps": [{"status": "pass", "artifacts": ["a"], "artifacts_total": -1}]}),
            json!({"steps": [{"status": "pass", "artifacts": ["a"], "artifacts_total": "2"}]}),
            json!({"steps": [{"status": "pass", "artifacts": ["a"], "artifacts_total": null}]}),
            json!({"steps": [{"status": "fail", "artifacts": ["a"], "artifacts_total": 1}]}),
            json!({
                "steps": [{
                    "status": "pass",
                    "artifacts": ["artifacts/pack/program"],
                    "first_attempt": {
                        "artifacts": ["artifacts/pack@first/a", "artifacts/pack@first/b"],
                        "artifacts_total": 2
                    }
                }]
            }),
            json!({
                "steps": [{
                    "status": "pass",
                    "artifacts": ["artifacts/pack/program"],
                    "first_attempt": {
                        "artifacts": ["artifacts/pack@first/a"],
                        "artifacts_total": 2.0
                    }
                }]
            }),
        ] {
            let err = validate_artifacts_total(&bad).unwrap_err();
            assert_eq!(err.to_string(), "invalid artifacts_total", "{bad}");
        }
    }
    #[test]
    fn helper_failures_report_the_verb_and_exit_without_private_output() {
        for (verb, code, timed_out, why) in [
            ("install", None, true, "install timed out"),
            ("rollback", Some(7), false, "rollback exited with code 7"),
        ] {
            let out = sys::Output {
                code,
                timed_out,
                stderr: "failed at /stage/program".into(),
                ..Default::default()
            };
            let error = supervised(verb, out).unwrap_err();
            assert_eq!(error.to_string(), why);
            assert_eq!(
                switch_reason(verb, "failed", Err(error)),
                format!("failed: {why}")
            );
        }
        assert_eq!(
            diagnostic("failed at /stage/program"),
            "diagnostic redacted"
        );
        assert_eq!(
            diagnostic("/stage/program: No space left on device"),
            "no space left on device"
        );
    }

    #[test]
    fn the_reason_of_a_failed_check_holds_no_path_of_the_host() {
        let e = anyhow::anyhow!("no space at /stage/program");
        assert_eq!(check_refused(&e), "check refused");
    }
    #[test]
    fn the_proof_for_the_drain_is_the_newest_process() {
        let stage = tempfile::tempdir().unwrap();
        let local = Local {
            helper: "/helper".into(),
            stage: stage.path().into(),
            binary: "/binary".into(),
            artifact: "program".into(),
            service: true,
            host_file: PathBuf::new(),
            live: Live::default(),
            system: host(),
        };
        for pid in [471, 99_998] {
            local.note_proved(pid).unwrap();
            let noted = std::fs::read_to_string(stage.path().join(PROVED)).unwrap();
            assert_eq!(noted, format!("{pid}\n"));
        }
    }
    #[test]
    fn a_process_knows_that_its_program_was_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let mut local = Local {
            helper: "/helper".into(),
            stage: dir.path().into(),
            binary: std::env::current_exe().unwrap(),
            artifact: "program".into(),
            service: false,
            host_file: PathBuf::new(),
            live: Live::default(),
            system: host(),
        };
        assert!(local.runs_here());
        // The same bytes in another file: the version put back, or a new one.
        let copy = dir.path().join("program");
        std::fs::copy(&local.binary, &copy).unwrap();
        local.binary = copy;
        assert!(!local.runs_here());
        local.binary = dir.path().join("none");
        assert!(!local.runs_here());
    }
    #[test]
    fn rollout_only_accepts_a_supervised_clean_status_and_never_repairs() {
        let text = format!("installed {A}\nprevious {B}\n");
        assert!(matches!(
            parse(&supervised("status", status(text.clone())).unwrap()),
            Ok(Inspection::Complete { .. })
        ));
        assert!(parse(&format!("{text}installed {B}")).is_err());
        assert!(parse(&format!("installed {A}\n")).is_err());
        let mut bad = status(text);
        bad.timed_out = true;
        assert!(supervised("status", bad).is_err());
    }
    #[test]
    fn unguarded_helper_status_cannot_authorize_recovery() {
        let mut out = status(format!("install {A} over {B}"));
        out.stderr.clear();
        assert!(supervised("status", out).is_err());
        for text in [
            format!("install {A} over {B}"),
            format!("rollback {B} over {A}"),
        ] {
            let Inspection::Incomplete { candidate, prior } = parse(&text).unwrap() else {
                panic!()
            };
            assert_eq!(candidate.stamp(), A);
            assert_eq!(prior.stamp(), B);
        }
    }
}
