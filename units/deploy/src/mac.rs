//! The privileged helper of a Mac: the verbs, receipts and A/B journal of
//! `helper/hgl-ai-deploy`, for ONE unit. It reads its paths, labels and accounts only from
//! the files that install put beside it, and runs nothing of what it installs: launchd
//! starts a service, as the role in its definition.
//!
//! In `private`, `live` names the slot of the last transaction. Renaming it commits the
//! journal with both complete sets before the program changes. Until that transaction is
//! complete, only `rollback` can repair it.
mod files;
#[cfg(any(test, all(feature = "integration", target_os = "macos")))]
mod fixture;
pub mod guard;
mod launchd;
pub mod reboot;
#[cfg(all(feature = "integration", target_os = "macos"))]
pub mod rehearsal;
pub mod supervise;
#[cfg(test)]
mod tests;

use crate::local::{Image, PROVED};
use crate::slots::{Selection, Slot};
use crate::sys::{Cmd, Output};
use anyhow::{Context, Result, bail, ensure};
use files::{hash, mode, sync_dir, text};
use launchd::Pair;
use std::fs::{self, File};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// Of a program, as the Linux helper has it.
const PROGRAM_BYTES: u64 = 512 * 1024 * 1024;
/// `COMMIT.BUILD` and its line end.
const TICKET_BYTES: u64 = 64;
/// A PID and its line end.
const PROVED_BYTES: u64 = 16;
/// Of what a tool of the system prints.
const PRINTED_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Status,
    Check,
    Install,
    Rollback,
    Verify,
    Selection,
    Start(Slot),
    Drain,
    Abandon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Supervised(Verb),
    Reserved,
    Plain(Verb),
}

impl Call {
    /// No verb of root takes an argument, so a caller names no path, label, command or
    /// account. `guard` is none of these: it refuses root.
    fn parse(args: &[&str]) -> Option<Self> {
        Some(match args {
            ["--supervised", "status"] => Self::Supervised(Verb::Status),
            ["--supervised", "check"] => Self::Supervised(Verb::Check),
            ["--reserved", "install"] => Self::Reserved,
            ["status"] => Self::Plain(Verb::Status),
            ["check"] => Self::Plain(Verb::Check),
            ["rollback"] => Self::Plain(Verb::Rollback),
            ["verify"] => Self::Plain(Verb::Verify),
            ["selection"] => Self::Plain(Verb::Selection),
            ["start-a"] => Self::Plain(Verb::Start(Slot::A)),
            ["start-b"] => Self::Plain(Verb::Start(Slot::B)),
            ["drain"] => Self::Plain(Verb::Drain),
            ["abandon"] => Self::Plain(Verb::Abandon),
            _ => return None,
        })
    }
}

/// What the helper needs of the system besides files.
trait System {
    /// Only the unprivileged integration fixture has a login domain.
    fn domain(&self) -> &str {
        "system"
    }
    /// Run a tool of the system by its absolute path, for at most `most`.
    fn run(&self, program: &str, args: &[&str], most: Duration) -> Result<Output>;
    /// Have a tool of the system begin what goes on after its own end. What it prints is not
    /// read: the process that it leaves behind would hold the pipes.
    fn order(&self, program: &str, args: &[&str]) -> Result<()>;
    /// Since any fixed moment.
    fn now(&self) -> Duration;
    /// Between two looks at launchd, which announces nothing.
    fn pause(&self);
    /// Right before each change that lasts. A test ends the helper here.
    fn step(&self) -> Result<()> {
        Ok(())
    }
}

struct Mac(Instant);

impl System for Mac {
    fn run(&self, program: &str, args: &[&str], most: Duration) -> Result<Output> {
        let cmd = Cmd::new(program)
            .args(args.iter().copied())
            .bounded_output(PRINTED_BYTES)
            .finish_by(Instant::now() + most);
        Ok(crate::sys::run_alone(&cmd)?)
    }
    fn order(&self, program: &str, args: &[&str]) -> Result<()> {
        use std::process::Stdio;
        let status = std::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| format!("cannot run {program}"))?;
        ensure!(status.success(), "{program} failed: {status}");
        Ok(())
    }
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn pause(&self) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Where the helper is installed, and who has to own everything there.
struct Place {
    base: PathBuf,
    /// Each directory below this one is checked.
    root: PathBuf,
    /// The directory from which launchd starts services at boot.
    boot: PathBuf,
    owner: u32,
}

pub fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let args: Option<Vec<_>> = args.iter().map(|a| a.to_str()).collect();
    if let Some(["guard", marker]) = args.as_deref() {
        return guard::main(Path::new(marker));
    }
    let Some(call) = args.and_then(|args| Call::parse(&args)) else {
        return ExitCode::from(2);
    };
    match privileged(call) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("deploy: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Root on a Mac, with nothing of the caller's environment. This program's own file, and
/// its place, which the caller still has to check.
fn enter() -> Result<(PathBuf, Place)> {
    ensure!(cfg!(target_os = "macos"), "this helper is for macOS");
    // SAFETY: neither call has a condition.
    let ids = unsafe { (libc::getuid(), libc::geteuid()) };
    ensure!(ids == (0, 0), "root required");
    // SAFETY: no other thread runs yet.
    unsafe {
        libc::umask(0o077);
        for (key, _) in std::env::vars_os() {
            std::env::remove_var(key);
        }
        std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    }
    std::env::set_current_dir("/")?;
    let program = std::env::current_exe()?;
    let place = Place {
        base: program.parent().context("no directory")?.into(),
        root: "/".into(),
        boot: Path::new("/Library").join("LaunchDaemons"),
        owner: 0,
    };
    Ok((program, place))
}

fn privileged(call: Call) -> Result<u8> {
    use std::os::fd::FromRawFd as _;
    let (program, place) = enter()?;
    place.trusted(&program, false)?;
    let sys = Mac(Instant::now());
    // SAFETY: nothing else in this program uses its standard input.
    let input = || unsafe { File::from_raw_fd(0) };
    let out = match call {
        Call::Supervised(verb) => {
            let peer = input();
            let socket = peer.metadata()?.file_type().is_socket();
            ensure!(socket, "cancellation socket required");
            let mut command = std::process::Command::new(&program);
            command.arg(if verb == Verb::Check {
                "check"
            } else {
                "status"
            });
            let peer = std::os::fd::OwnedFd::from(peer).into();
            let code = supervise::run(peer, &mut command)?;
            return Ok(u8::try_from(code).unwrap_or(1));
        }
        Call::Reserved => run(&place, &sys, Verb::Install, Some(&input()))?,
        Call::Plain(verb) => run(&place, &sys, verb, None)?,
    };
    print!("{out}");
    Ok(0)
}

/// One verb. What it returns goes to standard output.
fn run(place: &Place, sys: &dyn System, verb: Verb, reservation: Option<&File>) -> Result<String> {
    let unit = Unit::open(place, sys)?;
    if matches!(verb, Verb::Check | Verb::Rollback) {
        unit.forget_check()?;
    }
    match verb {
        Verb::Status => return unit.status(),
        Verb::Check => return unit.check(),
        Verb::Verify => return unit.verify(),
        Verb::Selection => return Ok(format!("{}\n", unit.selection()?.0)),
        Verb::Install => {
            let held = reservation.context("executable reservation required")?;
            unit.reserved(held)?;
            unit.install()?;
        }
        Verb::Rollback => unit.rollback()?,
        Verb::Start(slot) => unit.start(slot)?,
        Verb::Drain => unit.drain()?,
        Verb::Abandon => return Ok(unit.abandon()?.into()),
    }
    Ok(String::new())
}

/// `profile`: one key and value on each line.
struct Profile {
    user: String,
    uid: u32,
    stage: PathBuf,
    binary: PathBuf,
    /// The file name of `binary`, also in each set.
    name: String,
    paired: bool,
    hands_over: bool,
}

impl Profile {
    fn read(place: &Place, sys: &dyn System) -> Result<Self> {
        let path = place.base.join("profile");
        place.trusted(&path, false)?;
        let (mut user, mut stage, mut binary) = (None, None, None);
        let (mut paired, mut hands_over) = (false, false);
        for line in text(&path)?.lines().filter(|line| !line.is_empty()) {
            match line.split_once(' ').context("incomplete profile")? {
                ("deploy_user", name) => user = Some(account(name)?),
                ("stage", path) => stage = Some(files::absolute(path)?),
                ("binary", path) => binary = Some(files::absolute(path)?),
                ("manager", "launchd-pair") => paired = true,
                ("manager", _) => bail!("the manager of a Mac is launchd-pair"),
                ("hands_over", "yes") => hands_over = true,
                ("hands_over", _) => bail!("hands_over takes yes"),
                _ => bail!("unknown profile key"),
            }
        }
        let user = user.context("incomplete profile")?;
        let binary = binary.context("incomplete profile")?;
        ensure!(paired || !hands_over, "hands_over is for a service pair");
        let uid = user_id(sys, &user)?;
        ensure!(uid != 0, "unsafe deploy user");
        Ok(Self {
            uid,
            user,
            stage: stage.context("incomplete profile")?,
            name: files::name(&binary)?,
            binary,
            paired,
            hands_over,
        })
    }
}

fn account(name: &str) -> Result<String> {
    let known = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
    let first = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_');
    ensure!(first && name.chars().all(known), "invalid account");
    Ok(name.into())
}

fn user_id(sys: &dyn System, name: &str) -> Result<u32> {
    let out = sys.run("/usr/bin/id", &["-u", name], Duration::from_secs(30))?;
    ensure!(out.ok(), "unknown account {name}");
    out.stdout.trim().parse().context("invalid UID")
}

/// The value, or none and the first failure in `failed`.
fn keep<T>(failed: &mut Option<anyhow::Error>, result: Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            failed.get_or_insert(e);
            None
        }
    }
}

/// Older journals append transactions. Two tickets and the longest verb
/// leave room for the preceding newline, so a partial line is never used.
fn last_transaction(path: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path)?;
    let tail = 2 * TICKET_BYTES + b"bootstrap  over ".len() as u64;
    let start = file.metadata()?.len().saturating_sub(tail);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(tail).read_to_end(&mut bytes)?;
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let mut lines = bytes.rsplit(|&b| b == b'\n');
    let line = lines.next().context("bad journal")?;
    ensure!(start == 0 || lines.next().is_some(), "bad journal");
    Ok(std::str::from_utf8(line)?.to_owned())
}

/// The unit under the helper's lock, with its journal as it was found.
struct Unit<'a> {
    place: &'a Place,
    sys: &'a dyn System,
    profile: Profile,
    state: PathBuf,
    /// The slots of the last transaction and of the next.
    live: PathBuf,
    next: PathBuf,
    phase: String,
    /// The last line of the journal, `ACTION INSTALLED over PREVIOUS`.
    line: String,
    action: String,
    installed: String,
    previous: String,
    /// The set whose program is installed.
    active: PathBuf,
    _lock: File,
}

impl<'a> Unit<'a> {
    fn open(place: &'a Place, sys: &'a dyn System) -> Result<Self> {
        let state = place.base.join("private");
        place.trusted(&state, true)?;
        ensure!(mode(&state)? == 0o700, "unsafe state");
        let lock = File::open(&state)?;
        lock.try_lock().ok().context("busy")?;
        let profile = Profile::read(place, sys)?;
        let (live, next) = match fs::read_link(state.join("live"))?.to_str() {
            Some("a") => (state.join("a"), state.join("b")),
            Some("b") => (state.join("b"), state.join("a")),
            _ => bail!("invalid slot"),
        };
        let line = last_transaction(&live.join("journal"))?;
        let words: Vec<_> = line.split(' ').map(String::from).collect();
        let [action, installed, over, previous] =
            <[String; 4]>::try_from(words).ok().context("bad journal")?;
        ensure!(over == "over", "bad journal");
        let active = match action.as_str() {
            "bootstrap" | "install" => live.join("new"),
            "rollback" => live.join("old"),
            _ => bail!("bad journal"),
        };
        Ok(Self {
            phase: text(&live.join("phase"))?.trim_end().into(),
            place,
            sys,
            profile,
            state,
            live,
            next,
            line,
            action,
            installed,
            previous,
            active,
            _lock: lock,
        })
    }

    fn complete(&self) -> Result<()> {
        ensure!(self.phase == "complete", "incomplete {}", self.phase);
        Ok(())
    }

    fn forget_check(&self) -> Result<()> {
        files::remove(&self.state.join("checked"))?;
        sync_dir(&self.state)
    }

    /// The caller holds a lock on the installed program, and so does this process until its
    /// end: the agent then sees an install that outlives its own wait.
    fn reserved(&self, held: &File) -> Result<()> {
        let (held_file, file) = (held.metadata()?, self.profile.binary.symlink_metadata()?);
        let same = (held_file.dev(), held_file.ino()) == (file.dev(), file.ino());
        ensure!(
            same && held.try_lock().is_ok(),
            "executable reservation required"
        );
        Ok(())
    }

    fn publish(&self, path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
        self.sys.step()?;
        files::publish(path, bytes, mode)
    }

    fn publish_phase(&self, slot: &Path, phase: &str) -> Result<()> {
        self.publish(&slot.join("phase"), format!("{phase}\n").as_bytes(), 0o600)
    }

    // The digests bind the program to the exact policy. `set` is a private one, or none for
    // what is installed.
    fn manifest(&self, set: Option<&Path>) -> Result<String> {
        let profile = self.place.base.join("profile");
        let binary = &self.profile.binary;
        let file = set.map_or_else(|| binary.clone(), |set| set.join(&self.profile.name));
        self.place.trusted(&file, false)?;
        ensure!(mode(&file)? == 0o755, "wrong mode {}", file.display());
        Ok(format!(
            "{}  {}\n{}  {}\n",
            hash(&profile)?,
            profile.display(),
            hash(&file)?,
            binary.display()
        ))
    }

    fn matches(&self, set: Option<&Path>, expected: &Path) -> Result<()> {
        ensure!(
            self.manifest(set)? == text(&expected.join("digests"))?,
            "digest mismatch or incomplete deployment"
        );
        Ok(())
    }

    /// The SHA-256 of the program in a set.
    fn program(&self, set: &Path) -> Result<String> {
        hash(&set.join(&self.profile.name))
    }

    fn sync_set(&self, set: &Path) -> Result<()> {
        for name in [self.profile.name.as_str(), "digests"] {
            File::open(set.join(name))?.sync_all()?;
        }
        sync_dir(set)
    }

    fn status(&self) -> Result<String> {
        match self.phase.as_str() {
            "complete" => {
                self.matches(None, &self.active)?;
                let (installed, previous) = (&self.installed, &self.previous);
                Ok(format!("installed {installed}\nprevious {previous}\n"))
            }
            "install" | "rollback" => Ok(format!("{}\n", self.line)),
            _ => bail!("invalid phase"),
        }
    }

    fn private_stage(&self) -> Result<()> {
        let stage = &self.profile.stage;
        self.place
            .trusted(stage.parent().context("invalid stage")?, true)?;
        let found = stage.symlink_metadata()?;
        ensure!(
            found.is_dir()
                && found.uid() == self.profile.uid
                && mode(stage)? == 0o700
                && !files::has_acl(stage)?,
            "unsafe {}",
            stage.display()
        );
        Ok(())
    }

    /// Copy a file of the stage. Its owner can change it meanwhile, but not the copy, and
    /// what is judged is the copy.
    fn take(&self, name: &str, to: &Path, mode: u32, most: u64) -> Result<u64> {
        let open = fs::OpenOptions::new()
            .read(true)
            // A link is refused, and a pipe does not block.
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.profile.stage.join(name));
        let from = open.with_context(|| format!("cannot open {name}"))?;
        let found = from.metadata()?;
        ensure!(
            found.is_file() && found.uid() == self.profile.uid,
            "wrong owner or type for {name}"
        );
        let size = found.len();
        ensure!((1..=most).contains(&size), "size limit for {name}");
        ensure!(
            files::copy(&from, to, mode, size + 1)? == size,
            "size changed for {name}"
        );
        Ok(size)
    }

    fn check(&self) -> Result<String> {
        self.complete()?;
        self.matches(None, &self.active)?;
        self.private_stage()?;
        if self.next.symlink_metadata().is_ok() {
            fs::remove_dir_all(&self.next)?;
        }
        let new = self.next.join("new");
        files::private_dir(&self.next)?;
        files::private_dir(&new)?;
        let program = new.join(&self.profile.name);
        self.take("program", &program, 0o755, PROGRAM_BYTES)?;
        files::publish(
            &new.join("digests"),
            self.manifest(Some(&new))?.as_bytes(),
            0o600,
        )?;
        let ticket = self.next.join("commit");
        let size = self.take("commit", &ticket, 0o600, TICKET_BYTES)?;
        let candidate = text(&ticket)?;
        let candidate = candidate.strip_suffix('\n').context("invalid ticket")?;
        ensure!(size == TICKET_BYTES, "invalid ticket");
        Image::parse(candidate).context("invalid release")?;
        self.sync_set(&new)?;
        sync_dir(&self.next)?;
        sync_dir(&self.state)?;
        let slot = files::name(&self.next)?;
        std::os::unix::fs::symlink(slot, self.state.join("checked"))?;
        sync_dir(&self.state)?;
        Ok(format!(
            "{}\nchecked {candidate} over {}\n",
            hash(&program)?,
            self.installed
        ))
    }

    fn install(&self) -> Result<()> {
        let next = files::name(&self.next)?;
        let checked = fs::read_link(self.state.join("checked")).ok();
        ensure!(
            checked.is_some_and(|slot| slot == Path::new(&next)),
            "check required"
        );
        self.forget_check()?;
        self.complete()?;
        self.matches(None, &self.active)?;
        let (new, old) = (self.next.join("new"), self.next.join("old"));
        if self.profile.paired {
            let slot = self.settled_slot()?;
            let pair = self.pair()?;
            pair.settled(slot)?;
            if self.profile.hands_over {
                files::native(&new.join(&self.profile.name))?;
                self.begin_images(&new)?;
                self.publish_client(slot, self.client_pid(&pair, slot)?)?;
            }
        }
        self.matches(Some(&new), &new)?;
        files::private_dir(&old)?;
        for (name, mode) in [(self.profile.name.as_str(), 0o755), ("digests", 0o600)] {
            let from = File::open(self.active.join(name))?;
            files::copy(&from, &old.join(name), mode, u64::MAX)?;
        }
        self.matches(Some(&old), &self.active)?;
        let candidate = text(&self.next.join("commit"))?;
        let journal = format!("install {} over {}\n", candidate.trim_end(), self.installed);
        self.sync_set(&old)?;
        self.sync_set(&new)?;
        self.publish(&self.next.join("journal"), journal.as_bytes(), 0o600)?;
        self.publish_phase(&self.next, "install")?;
        // This commits the journal and both sets.
        let switch = self.state.join("switch");
        files::remove(&switch)?;
        std::os::unix::fs::symlink(&next, &switch)?;
        self.sys.step()?;
        fs::rename(&switch, self.state.join("live"))?;
        sync_dir(&self.state)?;
        self.replace(&new)?;
        self.finish(&self.next, &new)
    }

    /// Put the program of a set in place, as a new file: a running one keeps its own.
    fn replace(&self, set: &Path) -> Result<()> {
        let binary = &self.profile.binary;
        let new = files::with(binary, ".new");
        files::remove(&new)?;
        let from = File::open(set.join(&self.profile.name))?;
        files::copy(&from, &new, 0o755, u64::MAX)?;
        if self.profile.hands_over {
            // Before a process can start from it.
            self.note_image(&new)?;
        }
        self.sys.step()?;
        fs::rename(&new, binary)?;
        sync_dir(binary.parent().context("invalid binary")?)?;
        self.matches(None, set)
    }

    fn finish(&self, slot: &Path, set: &Path) -> Result<()> {
        self.matches(None, set)?;
        self.publish_phase(slot, "complete")
    }

    fn rollback(&self) -> Result<()> {
        let old = self.live.join("old");
        // A stop after the journal was renamed owes only the last step.
        if self.action == "rollback" && self.phase == "rollback" {
            return self.finish(&self.live, &old);
        }
        ensure!(self.action == "install", "no install to roll back");
        self.matches(Some(&old), &old)?;
        self.publish_phase(&self.live, "rollback")?;
        self.replace(&old)?;
        let path = self.live.join("journal");
        let journal = format!("rollback {} over {}\n", self.previous, self.installed);
        self.publish(&path, journal.as_bytes(), 0o600)?;
        self.finish(&self.live, &old)
    }

    /// For the person who installs: what the first roll will need.
    fn verify(&self) -> Result<String> {
        self.complete()?;
        self.matches(None, &self.active)?;
        self.private_stage()?;
        let mut out = format!(
            "installed {}\nbinary {}\nstage {} of {}\n",
            self.installed,
            self.profile.binary.display(),
            self.profile.stage.display(),
            self.profile.user
        );
        if self.profile.paired {
            let slot = self.settled_slot()?;
            let pair = self.pair()?;
            pair.settled(slot)?;
            out.push_str(&pair.describe(slot));
            if self.profile.hands_over {
                files::native(&self.profile.binary)?;
                out.push_str("hands_over yes\n");
            }
        }
        out.push_str("ready to roll\n");
        Ok(out)
    }

    // The service pair. Its journal has the grammar of `Selection`. A replay goes on at the
    // recorded step.

    fn pair(&self) -> Result<Pair<'_>> {
        ensure!(self.profile.paired, "not a service");
        Pair::read(self.place, self.sys, &self.profile, &self.state)
    }

    fn selection(&self) -> Result<(String, Selection)> {
        ensure!(self.profile.paired, "not a service");
        let text = text(&self.state.join("slot"))?.trim_end().to_owned();
        // `fail` is a word of the Windows pair alone.
        let selection = Selection::parse(&text)
            .filter(|selection| !matches!(selection, Selection::Failed(_)))
            .context("bad selection")?;
        Ok((text, selection))
    }

    fn settled_slot(&self) -> Result<Slot> {
        ensure!(
            self.ending()?.is_none(),
            "an abandon is not finished: repeat it"
        );
        match self.selection()?.1 {
            Selection::Active(slot) => Ok(slot),
            _ => bail!("standby busy"),
        }
    }

    fn select(&self, step: &str, slot: Slot) -> Result<()> {
        let text = format!("{step}{}\n", slot.letter());
        self.publish(&self.state.join("slot"), text.as_bytes(), 0o600)
    }

    fn start(&self, slot: Slot) -> Result<()> {
        let selected = self.selection()?.1;
        ensure!(
            selected == Selection::Active(slot.other()),
            "stale selection"
        );
        let pair = self.pair()?;
        pair.settled(slot.other())?;
        self.select("start ", slot)?;
        pair.start(slot)
    }

    /// The agent has proved one process healthy, and names it by its PID. That one stays,
    /// and the other slot goes. After a restart of the host it can be the old slot's:
    /// launchd then started that one alone, from the program that is installed now. Nothing
    /// starts here, as that would be another process than the proved one.
    fn drain(&self) -> Result<()> {
        let incoming = match self.selection()?.1 {
            Selection::Starting(slot) | Selection::Switching(slot) => slot,
            _ => return Ok(()),
        };
        let proved = self.proved()?;
        let pair = self.pair()?;
        let stays = if pair.pid(incoming)? == Some(proved) {
            incoming
        } else {
            let old = incoming.other();
            ensure!(
                pair.pid(old)? == Some(proved),
                "the process that was proved does not run"
            );
            let installed = files::identity(&self.profile.binary)?;
            ensure!(
                pair.files_of(proved)?.contains(&installed),
                "the process that was proved does not run the installed program"
            );
            old
        };
        if self.profile.hands_over {
            ensure!(self.client_pid(&pair, stays)? == proved, "stale proof");
        }
        self.select("switch ", stays)?;
        if self.profile.hands_over {
            self.publish_client(stays, proved)?;
        }
        pair.retire(stays.other())?;
        self.select("", stays)
    }

    /// The PID that the agent left in its stage. It serves one drain, and only to compare.
    fn proved(&self) -> Result<i32> {
        self.private_stage()?;
        let copy = self.state.join("proved");
        files::remove(&copy)?;
        self.take(PROVED, &copy, 0o600, PROVED_BYTES)?;
        files::remove(&self.profile.stage.join(PROVED))?;
        let pid: Option<i32> = text(&copy)?.trim_end().parse().ok();
        pid.filter(|pid| *pid > 1).context("invalid proof")
    }

    /// `alone` if only the selected slot is loaded at the end. Its process can be the one from
    /// before the roll, so the agent then needs no new start of it. `pending` if a process
    /// that was told to stop still works: the agent asks again until it has ended.
    ///
    /// What has to end is noted before any of it is told to. The two slots then go on
    /// independently: what fails, hangs or takes long in one does not hold up the other. A
    /// start comes last, once both were told to stop and what was rejected got its SIGKILL.
    fn abandon(&self) -> Result<&'static str> {
        let pair = self.pair()?;
        let selected = self.selection()?.1;
        let slot = match selected {
            Selection::Starting(incoming) => incoming.other(),
            // A drain that was cut off. The old process can have ended already, so finish
            // the switch. The new slot starts again below, from the version put back.
            Selection::Switching(incoming) => incoming,
            Selection::Active(slot) => slot,
            Selection::Legacy | Selection::Failed(_) => bail!("bad selection"),
        };
        let other = slot.other();
        let slots = [slot, other];
        let mut failed = None;
        // Two looks, the stop of a drain, two stops, two ends and the start.
        let mut parts = 8;
        let mut part = || {
            parts -= 1;
            parts + 1
        };

        let noted = self.ending()?;
        let mut ending = noted.clone().unwrap_or_default();
        for at in slots {
            if ending.contains(&at) {
                continue;
            }
            let goes = match selected {
                Selection::Starting(_) if at == other => Ok(true),
                _ if self.profile.hands_over => {
                    pair.share(part(), || self.runs_rejected(&pair, at))
                }
                Selection::Switching(_) if at == other => Ok(true),
                // Once, and not again while the other one still works.
                _ => Ok(at == slot && noted.is_none()),
            };
            if keep(&mut failed, goes) == Some(true) {
                ending.push(at);
            }
        }
        self.note_ending(&ending)?;

        if selected != Selection::Active(slot) {
            let mut ready = Ok(());
            if matches!(selected, Selection::Switching(_)) {
                ready = pair.boots(slot);
                if ready.is_ok() && !ending.contains(&other) {
                    // It works on until its end.
                    ready = pair.share(part(), || pair.ask_to_stop(other));
                }
            }
            // What is in the note goes on from there. Any other failure repeats all this.
            if keep(&mut failed, ready).is_some() {
                self.select("", slot)?;
            }
        }
        // Neither waits for the end of the other.
        for at in &ending {
            keep(&mut failed, pair.share(part(), || pair.ask_to_stop(*at)));
        }

        let mut works = false;
        let mut starts = true;
        for at in slots {
            if !ending.contains(&at) {
                continue;
            }
            let ended = keep(&mut failed, pair.share(part(), || self.end(&pair, at)));
            works |= ended == Some(false);
            if at == slot {
                // It leaves the note only once it runs again.
                starts = ended == Some(true);
            } else if ended == Some(true) {
                ending.retain(|left| *left != at);
                self.note_ending(&ending)?;
            }
        }
        if starts && keep(&mut failed, pair.up(slot)).is_some() {
            ending.retain(|left| *left != slot);
            self.note_ending(&ending)?;
            if self.profile.hands_over && failed.is_none() {
                self.publish_client(slot, self.client_pid(&pair, slot)?)?;
            }
        }
        match failed {
            Some(e) => Err(e),
            None if works => Ok("pending\n"),
            None if pair.idle(other)? => Ok("alone\n"),
            None => Ok(""),
        }
    }

    /// Of a unit that hands over: a process of the version taken back has to go, whether the
    /// switch or a crash of the old one started it. One of the version put back has work
    /// under way.
    fn runs_rejected(&self, pair: &Pair, slot: Slot) -> Result<bool> {
        Ok(
            self.action == "rollback"
                && pair.runs_rejected(slot, |pid| self.rejected(pair, pid))?,
        )
    }

    /// Unload a slot. False if it has not ended yet.
    fn end(&self, pair: &Pair, slot: Slot) -> Result<bool> {
        pair.end(slot, |pid| match self.profile.hands_over {
            true => self.rejected(pair, pid),
            // Its stop is its drain, whatever its version.
            false => Ok(Some(false)),
        })
    }

    /// The slots that have to end and are not known to have ended. launchd was told to unload
    /// them, or is still to be told, and nothing else starts the selected one again. None
    /// also after a restart of the host: launchd has then loaded one slot anew, and no other.
    fn ending(&self) -> Result<Option<Vec<Slot>>> {
        let note = self.state.join("ending");
        if note.symlink_metadata().is_err() {
            return Ok(None);
        }
        let text = text(&note)?;
        let mut words = text.split_whitespace();
        if words.next() != Some(self.boot()?.as_str()) {
            files::remove(&note)?;
            sync_dir(&self.state)?;
            return Ok(None);
        }
        let slots: Option<Vec<_>> = words.map(Slot::parse).collect();
        Ok(Some(slots.context("bad ending")?))
    }

    fn note_ending(&self, slots: &[Slot]) -> Result<()> {
        let note = self.state.join("ending");
        if !slots.is_empty() {
            let slots: Vec<_> = slots.iter().map(|slot| slot.letter()).collect();
            let text = format!("{} {}\n", self.boot()?, slots.join(" "));
            return self.publish(&note, text.as_bytes(), 0o600);
        }
        if note.symlink_metadata().is_ok() {
            self.sys.step()?;
            files::remove(&note)?;
            sync_dir(&self.state)?;
        }
        Ok(())
    }

    /// Which boot of the host this is.
    fn boot(&self) -> Result<String> {
        let args = ["-n", "kern.bootsessionuuid"];
        let most = Duration::from_secs(30);
        let out = self.sys.run("/usr/sbin/sysctl", &args, most)?;
        let id = out.stdout.trim();
        let word = !id.is_empty() && !id.contains(char::is_whitespace);
        ensure!(out.ok() && word, "cannot tell the boot");
        Ok(id.into())
    }

    /// Whether a process runs the version taken back. None: neither that nor the other one.
    fn rejected(&self, pair: &Pair, pid: i32) -> Result<Option<bool>> {
        if self.action != "rollback" {
            return Ok(Some(true));
        }
        let good = self.program(&self.live.join("old"))?;
        let rejected = self.program(&self.live.join("new"))?;
        Ok(match self.version_of(pair, pid)? {
            Some(program) if program == good => Some(false),
            Some(program) if program == rejected => Some(true),
            _ => None,
        })
    }

    // For a unit that hands over: which program a process runs. macOS gives only the file
    // that it was started from, which can have been replaced since. So `images` keeps the
    // SHA-256 of each file that was installed, by its device and number, which APFS never
    // gives to another file.

    fn images(&self) -> Result<Vec<(String, String)>> {
        let path = self.state.join("images");
        if path.symlink_metadata().is_err() {
            return Ok(Vec::new());
        }
        let row = |line: &str| -> Result<(String, String)> {
            let (file, program) = line.split_once(' ').context("bad images")?;
            Ok((file.to_owned(), program.to_owned()))
        };
        text(&path)?.lines().map(row).collect()
    }

    fn write_images(&self, images: &[(String, String)]) -> Result<()> {
        let rows = images.iter().map(|(file, sum)| format!("{file} {sum}\n"));
        let rows: String = rows.collect();
        self.publish(&self.state.join("images"), rows.as_bytes(), 0o600)
    }

    fn note_image(&self, file: &Path) -> Result<()> {
        let row = (files::identity(file)?, hash(file)?);
        let mut images = self.images()?;
        if !images.contains(&row) {
            images.push(row);
            self.write_images(&images)?;
        }
        Ok(())
    }

    /// Keep the files of the two versions of this roll, and drop those of older ones.
    fn begin_images(&self, new: &Path) -> Result<()> {
        let binary = &self.profile.binary;
        let programs = [hash(binary)?, self.program(new)?];
        let mut images = self.images()?;
        images.retain(|(_, program)| programs.contains(program));
        self.write_images(&images)?;
        self.note_image(binary)
    }

    fn version_of(&self, pair: &Pair, pid: i32) -> Result<Option<String>> {
        let runs = pair.files_of(pid)?;
        let mut images = self.images()?.into_iter();
        Ok(images
            .find(|(file, _)| runs.contains(file))
            .map(|(_, program)| program))
    }

    /// After rollback the running file can differ from the restored one by inode, but
    /// never by digest. Check launchd again in case the process exited during lsof.
    fn client_pid(&self, pair: &Pair, slot: Slot) -> Result<i32> {
        self.matches(None, &self.active)?;
        let pid = pair.pid(slot)?.context("the service stopped")?;
        ensure!(
            self.version_of(pair, pid)? == Some(self.program(&self.active)?),
            "the running service does not run the installed program"
        );
        ensure!(pair.pid(slot)? == Some(pid), "the service restarted");
        Ok(pid)
    }

    /// Keep a public name for the serving program when install replaces its launch path.
    /// The launcher checks the boot and PID again on every invocation.
    fn publish_client(&self, slot: Slot, pid: i32) -> Result<()> {
        let boot = self.boot()?;
        let binary = &self.profile.binary;
        let bin = binary.parent().context("invalid binary")?;
        let letter = slot.letter();
        let client = bin.join(format!("client-{letter}"));
        let new = files::with(&client, ".new");
        let identity = files::with(&client, ".pid");

        // Renaming between two names of the same inode would leave the temporary
        // name behind on a retry. Invalidate the old identity before reusing a slot.
        if files::identity(&client).ok() != Some(files::identity(binary)?) {
            self.sys.step()?;
            files::remove(&new)?;
            fs::hard_link(binary, &new)?;
            files::remove(&identity)?;
            fs::rename(&new, &client)?;
            sync_dir(bin)?;
        }
        let record = format!("{boot} {pid}\n");
        self.publish(&identity, record.as_bytes(), 0o644)?;
        let selected = format!("{letter}\n");
        self.publish(&bin.join("client-slot"), selected.as_bytes(), 0o644)
    }
}
