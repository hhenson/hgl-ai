//! The fixed pair of two services in launchd's system domain. From v2's
//! `crates/install/src/client/macos-install.sh` and `service/daemon_pair.rs`.
//!
//! An idle slot is not loaded. ONE file in launchd's boot directory holds the definition of
//! the selected slot, and its replacement is one rename. So after a restart of the host at
//! any moment exactly one of the two runs.
use super::{Place, Profile, System, account, files, user_id};
use crate::slots::Slot;
use crate::sys::Output;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) const LAUNCHCTL: &str = "/bin/launchctl";
/// How long one verb takes at most, where install gives no `manager_seconds`.
const MANAGER_SECONDS: u64 = 540;
/// A process that lives so long after its start did not fail at it.
const STEADY: Duration = Duration::from_secs(2);
/// launchd starts a process within this time. An abandon waits as long for the end of one.
const SPAWN: Duration = Duration::from_secs(30);
/// For launchd to answer a question, or to take a request whose end nobody waits for.
pub(super) const REQUEST: Duration = Duration::from_secs(30);

/// Only an explicit missing service or domain proves absence.
pub(super) fn loaded(out: &Output, target: &str) -> Result<bool> {
    match out.code {
        Some(0) => Ok(true),
        Some(3 | 113 | 125) => Ok(false),
        _ => bail!("cannot inspect {target}"),
    }
}

pub(super) fn wait_until_gone(sys: &dyn System, loaded: impl Fn() -> Result<bool>) -> Result<()> {
    while loaded()? {
        sys.pause();
    }
    Ok(())
}

pub(super) struct Pair<'a> {
    place: &'a Place,
    sys: &'a dyn System,
    labels: [String; 2],
    /// The definitions of the two slots.
    plists: [PathBuf; 2],
    /// Where launchd finds that of the selected slot at boot.
    boot: PathBuf,
    role: String,
    hands_over: bool,
    end: Duration,
    /// The same for the part of the verb that runs now.
    part: Cell<Duration>,
    limit: String,
}

struct Job {
    pid: Option<i32>,
    /// The status that its last process ended with.
    exit: Option<i32>,
}

fn at(slot: Slot) -> usize {
    match slot {
        Slot::A => 0,
        Slot::B => 1,
    }
}

impl<'a> Pair<'a> {
    pub(super) fn read(
        place: &'a Place,
        sys: &'a dyn System,
        profile: &Profile,
        state: &Path,
    ) -> Result<Self> {
        let words = |name: &str| -> Result<[String; 2]> {
            let path = place.base.join(name);
            place.trusted(&path, false)?;
            let words: Vec<_> = files::text(&path)?
                .split_whitespace()
                .map(String::from)
                .collect();
            <[String; 2]>::try_from(words)
                .ok()
                .with_context(|| format!("bad {name}"))
        };
        let labels = words("labels")?;
        let plain = |label: &String| {
            let known = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
            !label.starts_with(['-', '.']) && label.chars().all(known)
        };
        ensure!(
            labels[0] != labels[1] && labels.iter().all(plain),
            "bad labels"
        );
        let [role, uid] = words("service-user")?;
        let role = account(&role)?;
        // A name that was given to another account has no right to this pair.
        let uid: u32 = uid.parse().context("bad service UID")?;
        ensure!(uid != 0, "a service must not run as root");
        ensure!(user_id(sys, &role)? == uid, "{role} is not UID {uid}");
        if sys.domain() == "system" {
            let groups = sys.run("/usr/bin/id", &["-Gn", &role], REQUEST)?;
            let mut names = groups.stdout.split_whitespace().peekable();
            ensure!(
                groups.ok() && names.peek().is_some(),
                "cannot verify the groups of {role}"
            );
            ensure!(
                !names.any(|name| matches!(name, "admin" | "wheel")),
                "{role} is an admin"
            );
        } else {
            ensure!(uid == place.owner, "wrong login for the test pair");
        }
        place.trusted(&place.boot, true)?;
        let (seconds, limit) = limit(place, state)?;
        let pair = Self {
            place,
            sys,
            plists: ["a.plist", "b.plist"].map(|name| place.base.join(name)),
            boot: place.boot.join(format!("{}.pair.plist", labels[0])),
            labels,
            role,
            hands_over: profile.hands_over,
            end: sys.now() + Duration::from_secs(seconds),
            part: Cell::new(Duration::MAX),
            limit,
        };
        for slot in [Slot::A, Slot::B] {
            place.trusted(&pair.plists[at(slot)], false)?;
            pair.definition(slot, &profile.binary)?;
        }
        Ok(pair)
    }

    fn label(&self, slot: Slot) -> &str {
        &self.labels[at(slot)]
    }
    fn target(&self, slot: Slot) -> String {
        format!("{}/{}", self.sys.domain(), self.label(slot))
    }

    fn left(&self) -> Duration {
        let end = self.end.min(self.part.get());
        end.saturating_sub(self.sys.now())
    }
    /// Do `work` in one of so many equal parts of the time that is left, so that a tool that
    /// hangs in it leaves the others theirs.
    pub(super) fn share<T>(&self, parts: u32, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.part.set(self.sys.now() + self.left() / parts.max(1));
        let done = work();
        self.part.set(Duration::MAX);
        done
    }

    /// Run a tool for at most `most`, and never past the limit of the verb.
    fn run(&self, program: &str, args: &[&str], most: Duration) -> Result<Output> {
        let left = self.left();
        ensure!(!left.is_zero(), "launchd: no end within {}", self.limit);
        self.sys.run(program, args, left.min(most))
    }
    /// Ask launchd for a change.
    fn change(&self, args: &[&str], most: Duration) -> Result<Output> {
        self.sys.step()?;
        self.run(LAUNCHCTL, args, most)
    }

    /// The definition starts the installed program, as the role and no other account.
    fn definition(&self, slot: Slot, binary: &Path) -> Result<()> {
        let path = self.plists[at(slot)].to_str().context("invalid path")?;
        let args = ["-convert", "json", "-o", "-", "--", path];
        let out = self.run("/usr/bin/plutil", &args, REQUEST)?;
        ensure!(out.ok(), "cannot read {path}");
        let plist: Value = serde_json::from_str(&out.stdout)?;
        let binary = binary.to_str().context("invalid path")?;
        // A user domain runs its own agents and has no UserName override.
        let user = (self.sys.domain() == "system").then_some(self.role.as_str());
        let wrong = [
            (plist["Label"] != self.label(slot), "Label"),
            (plist["UserName"] != json!(user), "UserName"),
            (!plist["GroupName"].is_null(), "GroupName"),
            (plist["ProgramArguments"][0] != binary, "ProgramArguments"),
            (
                !plist["Program"].is_null() && plist["Program"] != binary,
                "Program",
            ),
            (!plist["Disabled"].is_null(), "Disabled"),
            (plist["RunAtLoad"] != true, "RunAtLoad"),
            // A program that sees its replacement ends with an error, to be started again.
            (
                plist["KeepAlive"] != true && plist["KeepAlive"] != json!({"SuccessfulExit":false}),
                "KeepAlive",
            ),
            // launchd's own 20 seconds would cut off a drain.
            (
                plist["ExitTimeOut"].as_u64().is_none_or(|s| s == 0),
                "ExitTimeOut",
            ),
        ];
        if let Some((_, key)) = wrong.iter().find(|(wrong, _)| *wrong) {
            bail!("{path}: {key} is not supported");
        }
        Ok(())
    }

    /// What launchd has under the slot's label. None if it is not loaded.
    fn look(&self, slot: Slot) -> Result<Option<Job>> {
        let label = self.label(slot);
        let out = self.run(LAUNCHCTL, &["print", &self.target(slot)], Duration::MAX)?;
        if !loaded(&out, label)? {
            return Ok(None);
        }
        let mut depth = 0;
        let mut fields = std::collections::BTreeMap::new();
        for line in out.stdout.lines().map(str::trim) {
            if line == "}" {
                depth -= 1;
            } else if line.ends_with('{') {
                depth += 1;
            } else if let Some((key, value)) = line.split_once(" = ")
                && depth == 1
            {
                fields.entry(key).or_insert(value);
            }
        }
        let path = fields.get("path").map(Path::new);
        let ours = path.is_some_and(|p| p == self.boot || p == self.plists[at(slot)]);
        ensure!(
            ours && (fields.get("username") == Some(&self.role.as_str())
                || (self.sys.domain() != "system" && !fields.contains_key("username"))),
            "{label} is loaded from another definition or for another account"
        );
        // It can have the meaning behind it: `78: EX_CONFIG`.
        let number = |key: &str| -> Option<i32> {
            let value = fields.get(key)?;
            value.split(':').next()?.trim().parse().ok()
        };
        Ok(Some(Job {
            pid: number("pid").filter(|pid| *pid > 0),
            exit: number("last exit code"),
        }))
    }

    pub(super) fn idle(&self, slot: Slot) -> Result<bool> {
        Ok(self.look(slot)?.is_none())
    }

    pub(super) fn pid(&self, slot: Slot) -> Result<Option<i32>> {
        Ok(self.look(slot)?.and_then(|job| job.pid))
    }

    /// The slot runs alone, it is what launchd starts at boot, and the other one is idle.
    pub(super) fn settled(&self, slot: Slot) -> Result<()> {
        let (label, other) = (self.label(slot), self.label(slot.other()));
        let out = self.run(LAUNCHCTL, &["print-disabled", self.sys.domain()], REQUEST)?;
        ensure!(out.ok(), "cannot read which services are disabled");
        for label in &self.labels {
            let name = format!("\"{label}\"");
            let disabled = out.stdout.lines().any(|line| {
                line.trim().split_once(" => ").is_some_and(|(key, value)| {
                    key == name && matches!(value.trim(), "disabled" | "true")
                })
            });
            ensure!(!disabled, "{label} is disabled in launchd");
        }
        // The right bytes in a file that others can change are no proof for the next boot.
        self.place.trusted(&self.boot, false)?;
        let boot = std::fs::read(&self.boot).ok();
        ensure!(
            boot == Some(std::fs::read(&self.plists[at(slot)])?),
            "{} does not hold the definition of {label}",
            self.boot.display()
        );
        ensure!(self.pid(slot)?.is_some(), "{label} does not run");
        ensure!(
            self.look(slot.other())?.is_none(),
            "{other} is still loaded: it runs, or has not finished its work"
        );
        Ok(())
    }

    pub(super) fn describe(&self, slot: Slot) -> String {
        format!(
            "manager launchd\nlimit {}\nrunning {}\nidle {}\n",
            self.limit,
            self.label(slot),
            self.label(slot.other())
        )
    }

    /// The slot's process stays. `fresh` is for a service that was loaded right before, so
    /// that a failure in its record is one of this start.
    fn steady(&self, slot: Slot, fresh: bool) -> Result<()> {
        let label = self.label(slot);
        let begun = self.sys.now();
        let mut seen: Option<(i32, Duration)> = None;
        loop {
            let job = self.look(slot)?.with_context(|| format!("{label} went"))?;
            let now = self.sys.now();
            match (seen, job.pid) {
                (None, Some(pid)) => seen = Some((pid, now)),
                (Some((first, since)), Some(pid)) if first == pid => {
                    if now.saturating_sub(since) >= STEADY {
                        return Ok(());
                    }
                }
                (Some(_), _) => bail!("{label} ended right after its start"),
                (None, None) => {
                    let failed = fresh && job.exit.is_some_and(|code| code != 0);
                    ensure!(!failed, "{label} failed at its start");
                    ensure!(now.saturating_sub(begun) < SPAWN, "{label} does not start");
                }
            }
            self.sys.pause();
        }
    }

    /// Have the slot run. A process that runs already goes on.
    pub(super) fn up(&self, slot: Slot) -> Result<()> {
        let fresh = match self.look(slot)? {
            None => {
                let plist = self.plists[at(slot)].to_str().context("invalid path")?;
                let out = self.change(&["bootstrap", self.sys.domain(), plist], Duration::MAX)?;
                // The reply can be lost after launchd has loaded the service.
                ensure!(
                    out.ok() || self.look(slot)?.is_some(),
                    "cannot load {}",
                    self.label(slot)
                );
                true
            }
            Some(job) if job.pid.is_none() => {
                // Its own next try can be seconds away.
                self.change(&["kickstart", &self.target(slot)], Duration::MAX)?;
                false
            }
            Some(_) => false,
        };
        self.steady(slot, fresh)
    }

    /// Start the incoming slot beside the running one. If it fails, it does not stay.
    pub(super) fn start(&self, slot: Slot) -> Result<()> {
        let started = self.up(slot);
        if started.is_err() {
            // Only the new version is there to start from.
            let _ = match self.hands_over {
                true => self.end(slot, |_| Ok(Some(true))).map(drop),
                false => self.stop(slot),
            };
        }
        started
    }

    /// The other slot is the one for the next boot from here on. Then this one ends: a unit
    /// that hands over in its own time, any other before this returns.
    pub(super) fn retire(&self, slot: Slot) -> Result<()> {
        self.boots(slot.other())?;
        if self.hands_over {
            self.ask_to_stop(slot)
        } else {
            self.stop(slot)
        }
    }

    /// launchd starts this slot at the next boot, and no other.
    pub(super) fn boots(&self, slot: Slot) -> Result<()> {
        let plist = std::fs::read(&self.plists[at(slot)])?;
        self.sys.step()?;
        files::publish(&self.boot, &plist, 0o644)
    }

    /// Unload the slot. False if it still works after a while: launchd ends it at the latest
    /// after its `ExitTimeOut`. A process gets no time for its work if `rejected` says that
    /// it runs the version taken back. One of the version put back can have started right
    /// before the stop, and finishes.
    ///
    /// launchd signals a label, not one process. But it starts no other one for a service
    /// that it was told to unload. So the stop comes first, and then only the process that
    /// was looked at can get the SIGKILL.
    pub(super) fn end(
        &self,
        slot: Slot,
        rejected: impl Fn(i32) -> Result<Option<bool>>,
    ) -> Result<bool> {
        self.ask_to_stop(slot)?;
        // Well within the limit of the verb, which would be an error.
        let until = self.sys.now() + SPAWN.min(self.left() / 2);
        let mut killed = None;
        while let Some(job) = self.look(slot)? {
            if let Some(pid) = job.pid.filter(|pid| killed != Some(*pid)) {
                match rejected(pid)? {
                    Some(false) => {}
                    Some(true) => {
                        let target = self.target(slot);
                        if self.change(&["kill", "SIGKILL", &target], REQUEST)?.ok() {
                            killed = Some(pid);
                        }
                    }
                    None => self.changed(slot, pid)?,
                }
            }
            if self.sys.now() >= until {
                return Ok(false);
            }
            self.sys.pause();
        }
        Ok(true)
    }

    /// `pid` could not be judged. That is right only if it has ended.
    fn changed(&self, slot: Slot, pid: i32) -> Result<()> {
        ensure!(
            self.pid(slot)? != Some(pid),
            "{} runs neither the version put back nor the one taken back",
            self.label(slot)
        );
        Ok(())
    }

    /// SIGTERM, and the end of all its processes. launchd starts none of them again.
    fn stop(&self, slot: Slot) -> Result<()> {
        if self.look(slot)?.is_none() {
            return Ok(());
        }
        // Its status says little: it can fail for a service that is ending already.
        self.change(&["bootout", &self.target(slot)], Duration::MAX)?;
        self.gone(slot)
    }

    /// The same without a wait for the end.
    pub(super) fn ask_to_stop(&self, slot: Slot) -> Result<()> {
        // No answer in time is no yes. The second request then tells: launchd says of a
        // service that is ending already that it is.
        for _ in 0..2 {
            if self.look(slot)?.is_none() {
                return Ok(());
            }
            let out = self.change(&["bootout", &self.target(slot)], REQUEST)?;
            // EINPROGRESS and EALREADY: it is ending.
            if matches!(out.code, Some(0 | 36 | 37)) {
                return Ok(());
            }
            if !out.timed_out {
                break;
            }
        }
        ensure!(
            self.look(slot)?.is_none(),
            "{} was not told to stop",
            self.label(slot)
        );
        Ok(())
    }

    pub(super) fn gone(&self, slot: Slot) -> Result<()> {
        wait_until_gone(self.sys, || Ok(self.look(slot)?.is_some()))
    }

    /// Whether the slot's process runs the version taken back. `rejected` tells by its PID, or
    /// gives none for a program of neither version. The process can end meanwhile, and
    /// launchd then starts another one, which is looked at in its turn.
    pub(super) fn runs_rejected(
        &self,
        slot: Slot,
        rejected: impl Fn(i32) -> Result<Option<bool>>,
    ) -> Result<bool> {
        for _ in 0..3 {
            let Some(pid) = self.pid(slot)? else {
                return Ok(false);
            };
            match rejected(pid)? {
                Some(false) => return Ok(false),
                Some(true) if self.pid(slot)? == Some(pid) => return Ok(true),
                Some(true) => {}
                None => self.changed(slot, pid)?,
            }
        }
        bail!(
            "{} did not stay the same while its program was looked at",
            self.label(slot)
        )
    }

    /// Each program file of a process, by `files::identity`. Empty if it has ended.
    pub(super) fn files_of(&self, pid: i32) -> Result<Vec<String>> {
        let pid = pid.to_string();
        let args = ["-nP", "-a", "-p", &pid, "-d", "txt", "-F", "Di"];
        let out = self.run("/usr/sbin/lsof", &args, REQUEST)?;
        let (mut device, mut files) = (None, Vec::new());
        for line in out.stdout.lines() {
            if let Some(hex) = line.strip_prefix("D0x") {
                device = u64::from_str_radix(hex, 16).ok();
            } else if let Some(number) = line.strip_prefix('i')
                && let Some(device) = device.take()
            {
                files.push(format!("{device}:{number}"));
            }
        }
        Ok(files)
    }
}

/// `manager_seconds` of install, read at each use. A bad value leaves the last good one in
/// force, and each message shows both.
fn limit(place: &Place, state: &Path) -> Result<(u64, String)> {
    let good = |text: &str| {
        let text = text.trim_end();
        let digits = !text.starts_with('0') && text.chars().all(|c| c.is_ascii_digit());
        let seconds = text.parse::<u64>().ok().filter(|_| digits);
        seconds.filter(|seconds| (1..=99999).contains(seconds))
    };
    let (path, kept) = (
        place.base.join("manager_seconds"),
        state.join("manager_seconds"),
    );
    if path.symlink_metadata().is_err() {
        files::remove(&kept)?;
        return Ok((MANAGER_SECONDS, format!("{MANAGER_SECONDS} seconds")));
    }
    place.trusted(&path, false)?;
    let last = files::text(&kept).ok().and_then(|text| good(&text));
    let last = last.unwrap_or(MANAGER_SECONDS);
    match good(&files::text(&path)?) {
        Some(seconds) => {
            if seconds != last {
                files::publish(&kept, format!("{seconds}\n").as_bytes(), 0o600)?;
            }
            Ok((seconds, format!("{seconds} seconds")))
        }
        None => Ok((
            last,
            format!("{last} seconds (manager_seconds refused: 1 to 99999)"),
        )),
    }
}
