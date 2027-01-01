//! Hold the forge's database and every source branch from Git's `prepared` phase
//! until the push has committed or aborted.
//!
//! A hook ends before Git commits, so a second process keeps the locks. The
//! `committed` or `aborted` hook tells it to let go. It also lets go when the
//! push is gone: Git can then commit nothing more. Nothing else makes it let go,
//! not even a restart of the forge. It never ends a push itself, because Git
//! moves main and the mark one after the other.
use super::{
    Config, Place, Refusal, Update, What, facts, hub, identity, record::Record, report,
    settings_unchanged, train::Landing, wait, within,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    /// The settings that the hook read. An edit now is for the next push.
    pub cfg: Config,
    pub dir: PathBuf,
    pub repo: u64,
    /// The identity that the attempt names.
    pub receiver: String,
    pub land: Landing,
    pub tasks: Option<hub::Tasks>,
    pub all: Vec<Update>,
}

const HELD: &str = "held";
const KEPT: &str = "kept";

/// Where the push's holder listens. A socket's address has room for about 100
/// bytes and the state directory's path can be longer, so the address goes
/// through a descriptor of that directory. It is valid while the file is open.
fn socket(place: &Place) -> Result<(File, PathBuf)> {
    let dir = File::open(&place.state)?;
    let path = format!("/proc/self/fd/{}/{}.sock", dir.as_raw_fd(), place.push);
    Ok((dir, path.into()))
}

/// The `answer_wait` that the push's holder works with.
fn answer_wait(place: &Place) -> PathBuf {
    place.state.join(format!("{}.wait", place.push))
}

/// Remove what a holder that has ended leaves in the state directory.
fn clear(place: &Place) {
    let _ = std::fs::remove_file(answer_wait(place));
    if let Ok((_dir, path)) = socket(place) {
        let _ = std::fs::remove_file(path);
    }
}

/// Run by the `prepared` hook. Returns once everything is held and checked, at
/// the latest at `end`.
pub(super) fn start(place: &Place, ask: &Request, end: Instant) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .args(["receive", "--config"])
        .arg(&place.file)
        .arg("--state")
        .arg(&place.state)
        .args(["--push", &place.push.to_string(), "hold"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // The push must not wait for this process to close its error stream.
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut stdin = child.stdin.take().context("no pipe")?;
    let out = child.stdout.take().context("no pipe")?;
    let text = serde_json::to_string(ask)?;
    let said = within(end, move || {
        stdin.write_all(text.as_bytes())?;
        drop(stdin);
        let mut said = String::new();
        BufReader::new(out).read_line(&mut said)?;
        Ok(said)
    });
    if said.is_err() {
        // Its own processes let go when their input ends with it.
        child.kill()?;
        child.wait()?;
    }
    if said.as_ref().is_ok_and(|said| said.trim() == HELD) {
        return Ok(());
    }
    clear(place);
    let said = said?;
    ensure!(!said.is_empty(), "refused: the check ended with no answer");
    serde_json::from_str::<Refusal>(&said)
        .context("refused: the check gave no readable answer")?
        .again()
}

/// Run by the `committed` or `aborted` hook. Returns once the locks are gone,
/// so that the forge's own work after the push does not wait for them. True if
/// the holder says in time that all were kept until now. It asks them one after
/// the other, so its answer may take `answer_wait` for each, and once more for
/// itself. The figure is the holder's own: an edit now is for the next push.
pub(super) fn release(place: &Place) -> bool {
    let kept = || -> Result<String> {
        let file = answer_wait(place);
        // Without the file there is no holder.
        let saved = std::fs::read_to_string(&file)?;
        // One Git transaction per source repository, then SQLite and the
        // holder. A single-source holder stores only the wait.
        let limit = match saved.split_once('\n') {
            Some((time, count)) => wait(time)? * count.parse::<u32>()?,
            None => wait(&saved)? * 3,
        };
        std::fs::remove_file(&file)?;
        let (_dir, path) = socket(place)?;
        let mut text = String::new();
        let mut holder = UnixStream::connect(path)?;
        holder.set_read_timeout(Some(limit))?;
        holder.read_to_string(&mut text)?;
        Ok(text)
    };
    let kept = kept().is_ok_and(|text| text == KEPT);
    // A holder that was killed has left its socket.
    clear(place);
    kept
}

/// Block SIGTERM here and in the processes started from now on. A restart of
/// the forge sends it to all of them at once. To ignore it is not enough: Git
/// then still removes its lock.
fn outlast_sigterm() -> Result<()> {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `sigemptyset` fills `set` before the other calls read it.
    let blocked = unsafe {
        libc::sigemptyset(set.as_mut_ptr()) == 0
            && libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM) == 0
            && libc::sigprocmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut()) == 0
    };
    ensure!(blocked, "cannot block SIGTERM");
    Ok(())
}

/// A process that holds a lock in a transaction of its own.
pub(super) struct Locker {
    pub child: Child,
    pub ask: Option<ChildStdin>,
    pub say: BufReader<ChildStdout>,
}

impl Locker {
    /// A process that died during the remaining checks can no longer
    /// guarantee its lock. Refuse while Git still waits for our answer.
    pub fn check(&mut self) -> Result<()> {
        ensure!(
            self.child.try_wait()?.is_none(),
            "a lock was lost before acceptance"
        );
        Ok(())
    }

    pub fn start(cmd: &mut Command) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            ask: child.stdin.take(),
            say: BufReader::new(child.stdout.take().context("no pipe")?),
            child,
        })
    }

    /// End the transaction with `text`. The program says `want` only if it was
    /// still open, so the lock was kept until now. Without that answer within
    /// `limit` the process is ended: the forge must not wait for it for ever.
    pub fn release(&mut self, text: &str, want: &str, limit: Duration) -> bool {
        let mut end = || -> Result<bool> {
            let ask = self.ask.as_mut().context("no pipe")?;
            ask.write_all(text.as_bytes())?;
            if ready([self.say.get_ref().as_raw_fd()], Some(limit))?.is_none() {
                return Ok(false);
            }
            let mut line = String::new();
            self.say.read_line(&mut line)?;
            Ok(line.trim_end() == want)
        };
        let kept = end().unwrap_or(false);
        if !kept {
            let _ = self.child.kill();
        }
        kept
    }
}

impl Drop for Locker {
    // Git and `sqlite3` give up an open transaction when their input ends.
    fn drop(&mut self) {
        drop(self.ask.take());
        let _ = self.child.wait();
    }
}

/// One verify-only transaction per source repository. Git keeps all of its
/// branches locked together, including when the source is a fork.
struct SourceLock(Locker);

impl SourceLock {
    fn take(cfg: &Config, dir: &Path, branches: BTreeMap<&str, &str>) -> Result<Self> {
        let ms = wait(&cfg.source_wait)?.as_millis();
        let mut lock = Locker::start(
            facts::git_in(dir)
                .args(["-c", &format!("core.filesRefLockTimeout={ms}")])
                .args(["update-ref", "--stdin"]),
        )?;
        let ask = lock.ask.as_mut().context("no pipe")?;
        writeln!(ask, "start")?;
        for (branch, head) in branches {
            ensure!(
                !branch.bytes().any(|b| b.is_ascii_whitespace() || b == 0),
                "invalid source branch"
            );
            writeln!(ask, "verify {branch} {head}")?;
        }
        writeln!(ask, "prepare")?;
        ask.flush()?;
        for want in ["start: ok", "prepare: ok"] {
            let mut line = String::new();
            lock.say.read_line(&mut line)?;
            ensure!(
                line.trim() == want,
                "the head moved, or its branch is in use. If this stays and no push to it runs, a \
                 killed one left the branch's `.lock` file in the source repository: remove it"
            );
        }
        Ok(Self(lock))
    }

    fn release(mut self, limit: Duration) -> bool {
        self.0.release("abort\n", "abort: ok", limit)
    }
}

impl Request {
    /// The database lock fixes the bindings. Take *all* source locks before
    /// reading any visit or digest. An error drops every transaction so far.
    fn sources(&self, db: &mut facts::Database) -> Result<Vec<SourceLock>> {
        let mut bindings = Vec::new();
        for input in self.land.inputs() {
            let at = facts::bind(db, &self.cfg, &self.dir, self.repo, input.pr)?;
            bindings.push((input, at));
        }
        let mut repos = BTreeMap::new();
        for (input, at) in &bindings {
            let (_, branches) = repos
                .entry(at.directory()?)
                .or_insert_with(|| (at.dir.as_path(), BTreeMap::new()));
            let old = branches.insert(at.branch.as_str(), input.head);
            ensure!(
                old.is_none_or(|head| head == input.head),
                "inconsistent source heads"
            );
        }
        let mut locks = Vec::new();
        for (dir, branches) in repos.into_values() {
            locks.push(SourceLock::take(&self.cfg, dir, branches)?);
        }
        for (input, at) in bindings {
            if let Some(land) = self.tasks.as_ref().and_then(|t| t.flow.as_ref()) {
                at.check_holds(db, land, input.pr)?;
            }
            let (now, _) = at.source(db, self.repo, input.pr, input.issues)?;
            now.require(&input)
                .with_context(|| format!("pull request {}", input.pr))?;
        }
        Ok(locks)
    }
}

/// `None` if no process has this number.
fn pidfd(pid: u32) -> Result<Option<OwnedFd>> {
    // SAFETY: the call takes two integers and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::pid_t::try_from(pid)?, 0) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        ensure!(err.raw_os_error() == Some(libc::ESRCH), "pidfd: {err}");
        return Ok(None);
    }
    // SAFETY: the kernel just returned this descriptor and nothing else owns it.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(i32::try_from(fd)?) }))
}

/// When a process started, in the kernel's ticks since the host did.
pub(super) fn started(pid: u32) -> Result<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // The program's name comes before this and may hold anything.
    let (_, rest) = text.rsplit_once(')').context("no process state")?;
    let ticks = rest.split_whitespace().nth(19).context("no start time")?;
    Ok(ticks.parse()?)
}

/// The process `pid` that started at `since`, while it runs. A later process
/// may have the same number.
pub(super) fn running(pid: u32, since: Option<u64>) -> Result<Option<OwnedFd>> {
    let Some(process) = pidfd(pid)? else {
        return Ok(None);
    };
    let now = started(pid);
    if ready([process.as_raw_fd()], Some(Duration::ZERO))?.is_some() {
        return Ok(None);
    }
    // It ran after `now` was read, so that is its own.
    let now = now?;
    Ok(since.is_none_or(|t| t == now).then_some(process))
}

/// A process with the number of a landing's push that has a holder here.
pub(super) fn any(place: &Place) -> Result<Option<u32>> {
    for entry in std::fs::read_dir(&place.state)? {
        let path = entry?.path();
        if path.extension().is_some_and(|end| end == "wait")
            && let Some(push) = path.file_stem().and_then(|s| s.to_str()?.parse().ok())
            && running(push, None)?.is_some()
        {
            return Ok(Some(push));
        }
    }
    Ok(None)
}

/// Which descriptor is ready first, or `None` when the time is over.
pub(super) fn ready<const N: usize>(
    fds: [i32; N],
    limit: Option<Duration>,
) -> Result<Option<usize>> {
    let mut fds = fds.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let limit = limit.map_or(Ok(-1), |d| i32::try_from(d.as_millis()))?;
    // SAFETY: `fds` holds N valid entries for the length of the call.
    let n = unsafe { libc::poll(fds.as_mut_ptr(), N as libc::nfds_t, limit) };
    ensure!(n >= 0, "poll: {}", std::io::Error::last_os_error());
    Ok(fds.iter().position(|f| f.revents != 0))
}

/// Wait for the hook that says how the transaction ended, or for the end of the
/// push: then `None`. An interrupted wait starts again.
fn ended(line: &UnixListener, push: &OwnedFd) -> Option<UnixStream> {
    loop {
        match ready([line.as_raw_fd(), push.as_raw_fd()], None) {
            Ok(Some(0)) => return line.accept().ok().map(|(hook, _)| hook),
            Ok(Some(_)) => return None,
            Ok(None) | Err(_) => {}
        }
    }
}

pub(super) fn serve(place: &Place, text: &str) -> Result<()> {
    match held(place, text) {
        Ok(()) => Ok(()),
        // The `prepared` hook reads one line. The locks are already gone.
        Err(err) => {
            println!("{}", serde_json::to_string(&Refusal::of(&err))?);
            bail!("not held")
        }
    }
}

fn held(place: &Place, text: &str) -> Result<()> {
    outlast_sigterm()?;
    let mut ask: Request = serde_json::from_str(text)?;
    let land = &ask.land;
    let cfg = &ask.cfg;
    let limit = wait(&cfg.answer_wait)?;
    let push = pidfd(place.push)?.context("the push is gone")?;
    let hub_wait = wait(&cfg.hub_wait)?;
    let runtime = hub::runtime()?;
    // Connect first: an absent hub then costs the forge no waiting.
    let reader = match land.evidence() {
        Some(_) => Some(hub::within(&runtime, hub_wait, hub::Reader::open(cfg))?),
        None => None,
    };
    // Every write of the forge waits from here: rebinding, dismissal, labels.
    let mut db = facts::Database::open(cfg, "BEGIN IMMEDIATE")?;
    let mut sources = ask.sources(&mut db)?;
    let record = || Record::open(place, ask.repo);
    // Any wait for the record's lock comes before the hub is read.
    let mut own = record()?;
    // `renew` may have come since the hook looked. From here on it waits: first
    // for this lock, then for the push that `prepare` writes down.
    ensure!(
        ask.receiver == identity(place, &ask.dir, ask.repo)?,
        "the attempt names another receiver"
    );
    if let Some(tasks) = &mut ask.tasks {
        let main = ask
            .all
            .iter()
            .find(|u| u.name == cfg.main())
            .context("missing main")?;
        tasks.destination(&ask.dir, cfg, main, land)?;
        land.verify_for(main, &ask.dir, cfg, Some(tasks))?;
    }
    // The hub shares no transaction with Git, so it is read last. A write that
    // it stored before this read refuses the attempt; a later one follows it.
    if let (Some((settings, hub)), Some(reader)) = (land.evidence(), reader) {
        settings_unchanged(settings, cfg)?;
        hub::within(
            &runtime,
            hub_wait,
            reader.finish(hub, ask.tasks.as_ref(), &ask.dir),
        )?;
    }
    drop(runtime);
    let (_dir, path) = socket(place)?;
    // Left by a holder that was killed. The number is free, so its push ended.
    let _ = std::fs::remove_file(&path);
    let line = UnixListener::bind(&path)?;
    for source in &mut sources {
        source.0.check()?;
    }
    db.check()?;
    let mut saved = cfg.answer_wait.clone();
    if sources.len() > 1 {
        saved.push_str(&format!("\n{}", sources.len() + 2));
    }
    std::fs::write(answer_wait(place), saved)?;
    own.prepare(&cfg.main(), &ask.all)?;
    drop(own);
    // Git goes on only if its hook reads this. An error here still refuses.
    let mut out = std::io::stdout();
    if let Err(err) = writeln!(out, "{HELD}").and_then(|()| out.flush()) {
        // The hook that would clear this is gone.
        clear(place);
        record()?.settle(&ask.all, false)?;
        return Err(err.into());
    }
    let hook = ended(&line, &push);
    let mut kept = true;
    for source in sources {
        kept &= source.release(limit);
    }
    kept &= db.release(limit);
    let _ = std::fs::remove_file(&path);
    if hook.is_none() {
        let _ = std::fs::remove_file(answer_wait(place));
        // Killed, so no hook can record how it ended, and none reads this error.
        let why = match record().and_then(|mut r| r.resolve()) {
            Ok(true) => None,
            Ok(false) => Some("its refs do not show that it landed".to_owned()),
            Err(err) => Some(format!("its end is not recorded: {err:#}")),
        };
        if let Some(why) = why {
            let mut told = Vec::new();
            for input in land.inputs() {
                let text = format!(
                    "the push that lands pull request {} at {} was killed, and {why}. Nothing lands \
                     until the operator has checked the repository and run `renew {}`",
                    input.pr, input.head, ask.repo
                );
                let member = Some((input.pr, input.head));
                told.push(report::tell(place, What::EndUnknown, member, &text));
            }
            report::send(place, told, true);
        }
    }
    // The hook reads until the connection closes.
    if let Some(mut hook) = hook
        && kept
    {
        hook.write_all(KEPT.as_bytes())?;
    }
    Ok(())
}
