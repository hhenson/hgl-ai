//! The forge's side of a landing (#2962). Git runs this program as the
//! `reference-transaction` and `pre-receive.d` hook of a protected repository.
//!
//! The lander pushes main and its mark in one atomic push. The new mark commit
//! states the attempt. In the `prepared` phase Git holds both target refs. The
//! hook then holds the forge's database and the source branch too, checks the
//! attempt against them and keeps them held until Git has committed or aborted.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    io::Read,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};

mod facts;
mod hold;
pub mod hub;
mod record;
mod report;

pub const MARK: &str = "refs/lander/mark";
const PROBE: &str = "refs/lander/probe/";
/// The first line of every mark, before the attempt.
const TITLE: &str = "lander mark";

/// `[receiver]` of the hook's file, read on every run. A file that does not
/// pass keeps the last one that did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The lander's numeric user ID on the forge.
    lander: u64,
    /// The forge's repository root and its SQLite database.
    repositories: PathBuf,
    database: PathBuf,
    #[serde(default = "main_branch")]
    main: String,
    /// Versions of the forge's tables that this program can read.
    #[serde(default = "schema")]
    schema: Vec<i64>,
    #[serde(default = "two_seconds")]
    database_wait: String,
    #[serde(default = "two_seconds")]
    source_wait: String,
    #[serde(default = "two_seconds")]
    hub_wait: String,
    /// How long the whole check may take, with the locks that it takes. Once it
    /// has passed only Git's own commit is left, and nothing interrupts that.
    /// A question waits no longer than this for a branch that moves.
    #[serde(default = "ten_seconds")]
    check_limit: String,
    /// After Git's commit: how long each lock may take to say that it was kept.
    #[serde(default = "two_seconds")]
    answer_wait: String,
    /// The root-owned landing settings, where they are on this host.
    #[serde(default)]
    landing_settings: Option<PathBuf>,
    /// A landing by the rules needs it. An override does not.
    #[serde(default)]
    hub: Option<Hub>,
}

/// The hub's address and the receiver's own credential file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hub {
    url: String,
    credential: PathBuf,
}

fn main_branch() -> String {
    "main".into()
}
fn schema() -> Vec<i64> {
    vec![305]
}
fn two_seconds() -> String {
    "2s".into()
}
fn ten_seconds() -> String {
    "10s".into()
}

fn wait(text: &str) -> Result<Duration> {
    hgl_ai_kit::settings::parse_duration(text)
        // `poll`, SQLite and Git all count in milliseconds of this size.
        .filter(|d| !d.is_zero() && i32::try_from(d.as_millis()).is_ok())
        .with_context(|| format!("{text:?} is not a wait from 1s to 24 days"))
}

impl Config {
    fn parse(text: &str, path: &Path) -> Result<Self> {
        let cfg: Self = hgl_ai_kit::settings::parse_at(text, path, "receiver")?;
        for figure in [
            &cfg.database_wait,
            &cfg.source_wait,
            &cfg.hub_wait,
            &cfg.check_limit,
            &cfg.answer_wait,
        ] {
            wait(figure)?;
        }
        ensure!(
            cfg.lander > 0
                && !cfg.main.is_empty()
                && !cfg.schema.is_empty()
                && cfg.repositories.is_absolute()
                && cfg.database.is_absolute(),
            "incomplete receiver settings"
        );
        Ok(cfg)
    }

    fn main(&self) -> String {
        format!("refs/heads/{}", self.main)
    }
}

/// Put `text` at `path` in one step that survives a crash.
fn replace(path: &Path, text: &str) -> Result<()> {
    use std::{fs::File, io::Write};
    let next = path.with_extension(format!("{}.new", std::process::id()));
    let mut file = File::create(&next)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&next, path)?;
    Ok(File::open(path.parent().context("no directory")?)?.sync_all()?)
}

/// Run `work` until `end` at the latest. What still runs then ends with this
/// process.
fn within<T: Send + 'static>(
    end: Instant,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tell.send(work());
    });
    match told.recv_timeout(end.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => bail!("refused: the check took too long"),
        Err(mpsc::RecvTimeoutError::Disconnected) => bail!("refused: the check broke off"),
    }
}

/// Git's own rule for a branch name.
fn branch(name: &str) -> Result<()> {
    output(Command::new("git").args(["check-ref-format", name]))
        .map(drop)
        .with_context(|| format!("{name:?} is not a branch"))
}

#[derive(Clone)]
pub struct Place {
    file: PathBuf,
    state: PathBuf,
    /// The Git process that runs the hook and waits for it.
    push: u32,
}

impl Place {
    fn good(&self) -> PathBuf {
        self.state.join("receiver.good.toml")
    }

    /// The guarded branch of the last good settings, in a file of its own: it
    /// stays guarded when both settings files are gone.
    fn target(&self) -> PathBuf {
        self.state.join("receiver.main")
    }

    fn known(&self) -> Option<String> {
        std::fs::read_to_string(self.target()).ok()
    }

    /// The settings as they are, for a wait. It takes no lock and keeps nothing.
    fn glance(&self) -> Option<Config> {
        [&self.file, &self.good()]
            .into_iter()
            .find_map(|path| Config::parse(&std::fs::read_to_string(path).ok()?, path).ok())
    }

    /// `check_limit` of the settings, or its default without any.
    fn check_limit(&self) -> Result<Duration> {
        wait(
            &self
                .glance()
                .map_or_else(ten_seconds, |cfg| cfg.check_limit),
        )
    }

    /// The settings, if the file is the last good one already.
    fn unchanged(&self) -> Option<Config> {
        let text = std::fs::read_to_string(&self.file).ok()?;
        let same = std::fs::read_to_string(self.good()).ok()? == text;
        let cfg = Config::parse(&text, &self.file).ok()?;
        (same && self.known()? == cfg.main()).then_some(cfg)
    }

    /// Alone among this receiver's processes until the file is dropped.
    fn lock(&self, name: &str) -> Result<std::fs::File> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.state.join(name))?;
        file.lock()?;
        Ok(file)
    }

    fn config(&self) -> Result<Config> {
        self.config_if(branch)
    }

    fn config_if(&self, valid: impl Fn(&str) -> Result<()>) -> Result<Config> {
        if let Some(cfg) = self.unchanged() {
            return Ok(cfg);
        }
        // One at a time, or an older text could become the last good one.
        let _one = self.lock("receiver.lock")?;
        let good = self.good();
        let kept = std::fs::read_to_string(&good).ok();
        let read = std::fs::read_to_string(&self.file)
            .map_err(anyhow::Error::from)
            .and_then(|text| {
                let cfg = Config::parse(&text, &self.file)?;
                if kept.as_ref() != Some(&text) {
                    valid(&cfg.main())?;
                    replace(&good, &text)?;
                }
                Ok(cfg)
            });
        let cfg = read.or_else(|err| {
            let text = format!("receiver settings refused, the last good ones stay: {err:#}");
            report::note_once(self, &text);
            Config::parse(&kept.context("no last good settings")?, &good)
        })?;
        if self.known().as_ref() != Some(&cfg.main()) {
            replace(&self.target(), &cfg.main())?;
        }
        Ok(cfg)
    }
}

/// What a mark commit states. Without `land` it only fences older pushes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    /// The receiver's own identity, from its answer to a probe.
    pub receiver: String,
    /// Makes every mark new, even with the same parent.
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub land: Option<Land>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Land {
    pub pr: u64,
    pub base: String,
    pub head: String,
    /// The source branch's newest move as the probe gave it. A return to the
    /// same commit is another visit.
    pub visit: String,
    /// What the rules were judged on. An override omits it: it sets evidence
    /// aside, never the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Evidence>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// Issues whose labels the evidence used.
    #[serde(default)]
    pub issues: Vec<u64>,
    /// Digest of the forge's review, thread and label state.
    pub facts: String,
    /// Every document, set of documents and event subject that was read.
    pub hub: Vec<hub::Bound>,
    /// SHA-256 of the landing settings file.
    pub settings: String,
}

impl Land {
    fn issues(&self) -> &[u64] {
        self.rules.as_ref().map_or(&[], |r| &r.issues)
    }
}

impl Evidence {
    /// The file is on this host or it is not: then the lander's own read stands.
    fn settings_unchanged(&self, cfg: &Config) -> Result<()> {
        use sha2::{Digest, Sha256};
        if let Some(file) = &cfg.landing_settings {
            let now = hex::encode(Sha256::digest(std::fs::read(file)?));
            ensure!(now == self.settings, "the landing settings changed");
        }
        Ok(())
    }
}

impl Attempt {
    pub fn message(&self) -> Result<String> {
        Ok(format!("{TITLE}\n\n{}\n", serde_json::to_string(self)?))
    }
}

/// The receiver's answer to a probe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub receiver: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub pr: u64,
    pub head: String,
    pub visit: String,
    pub facts: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Update {
    old: String,
    new: String,
    name: String,
}

fn updates(text: &str) -> Vec<Update> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.splitn(3, ' ');
            Some(Update {
                old: words.next()?.into(),
                new: words.next()?.into(),
                name: words.next()?.into(),
            })
        })
        .collect()
}

fn none(oid: &str) -> bool {
    oid.bytes().all(|b| b == b'0')
}

/// Git in the repository whose hook runs. It keeps the hook's environment, so
/// `pre-receive` sees the pushed objects before they are accepted.
fn git(args: &[&str]) -> Result<String> {
    output(Command::new("git").args(args))
}

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn parents(commit: &str) -> Result<Vec<String>> {
    let line = git(&["rev-list", "--no-walk", "--parents", commit, "--"])?;
    Ok(line.split_whitespace().skip(1).map(Into::into).collect())
}

fn attempt(mark: &str) -> Result<Attempt> {
    let text = git(&["show", "--no-patch", "--format=%B", mark, "--"])?;
    let body = text
        .strip_prefix(TITLE)
        .and_then(|t| t.strip_prefix("\n\n"))
        .context("the mark states no attempt")?;
    serde_json::from_str(body).context("the mark states no valid attempt")
}

/// The repository's identity. A copy of its refs, objects and even its files
/// has another: the inode and file system are read, never stored.
fn identity(place: &Place, dir: &Path, repo: u64) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let file = place.state.join(format!("{repo}.id"));
    let seed = std::fs::read_to_string(&file)
        .with_context(|| format!("repository {repo} has no receiver identity"))?;
    let machine = std::fs::read_to_string("/etc/machine-id")?;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut fs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends in NUL and `fs` is writable for the whole struct.
    ensure!(
        unsafe { libc::statvfs(path.as_ptr(), fs.as_mut_ptr()) } == 0,
        "cannot read the file system: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a zero return means that the call filled `fs`.
    let fsid = unsafe { fs.assume_init() }.f_fsid;
    let inode = std::fs::metadata(dir)?.ino();
    let text = format!(
        "{repo}\n{}\n{}\n{fsid}\n{inode}",
        seed.trim(),
        machine.trim()
    );
    Ok(hex::encode(Sha256::digest(text))[..32].to_owned())
}

fn here() -> Result<(PathBuf, u64)> {
    let dir = std::env::var_os("GIT_DIR").context("not run by Git")?;
    Ok((std::fs::canonicalize(dir)?, env_id("GITEA_REPO_ID")?))
}

fn env_id(key: &str) -> Result<u64> {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .with_context(|| format!("the forge gave no {key}"))
}

/// Check what can be checked from the pushed commits alone. `Some` is a landing
/// that still needs the forge's state. The identity holds only while the caller
/// has the record open: `renew` changes it under the same lock.
fn admit(place: &Place, cfg: &Config, all: &[Update]) -> Result<Option<hold::Request>> {
    let find = |name: &str| all.iter().find(|u| u.name == name);
    let (to_main, to_mark) = (find(&cfg.main()), find(MARK));
    let lander = env_id("GITEA_PUSHER_ID").is_ok_and(|id| id == cfg.lander);
    if !lander {
        // The owner's own merge. Branch protection decides on main.
        ensure!(to_mark.is_none(), "only the lander moves its mark");
        return Ok(None);
    }
    let mark = to_mark.context("the lander moves main only with its mark")?;
    ensure!(
        all.len() == 1 + usize::from(to_main.is_some()) && !none(&mark.new),
        "the lander moves main and its mark, and nothing else"
    );
    let stated = attempt(&mark.new)?;
    let previous = parents(&mark.new)?;
    ensure!(
        if none(&mark.old) {
            previous.is_empty()
        } else {
            previous == [mark.old.as_str()]
        },
        "the mark does not follow the previous one"
    );
    let (dir, repo) = here()?;
    ensure!(
        stated.receiver == identity(place, &dir, repo)?,
        "the attempt names another receiver"
    );
    let (main, land) = match (to_main, stated.land) {
        (None, None) => return Ok(None),
        (Some(main), Some(land)) => (main, land),
        _ => bail!("the mark and the pushed refs disagree"),
    };
    if let Some(rules) = &land.rules {
        ensure!(
            rules
                .hub
                .iter()
                .any(|b| b.stream == hgl_ai_kit::hub::EVENTS),
            "the attempt binds no events"
        );
    }
    ensure!(main.old == land.base, "main is not at the attempt's base");
    ensure!(
        parents(&main.new)? == [land.base.as_str(), land.head.as_str()],
        "the merge does not join the attempt's base and head"
    );
    let cfg = cfg.clone();
    Ok(Some(hold::Request {
        cfg,
        dir,
        repo,
        receiver: stated.receiver,
        land,
        all: all.to_vec(),
    }))
}

fn branches(all: &[Update]) -> bool {
    all.iter().any(|u| u.name.starts_with("refs/heads/"))
}

/// The settings, if a guarded ref is in `all`. Every other push goes on even if
/// they cannot be read. `known` names the branch to guard then.
fn concerns(
    all: &[Update],
    read: impl FnOnce() -> Result<Config>,
    known: impl FnOnce() -> Option<String>,
) -> Result<Option<Config>> {
    let has = |name: &str| all.iter().any(|u| u.name == name);
    if !has(MARK) && !branches(all) {
        return Ok(None);
    }
    match read() {
        Ok(cfg) => Ok((has(MARK) || has(&cfg.main())).then_some(cfg)),
        Err(err) => {
            // Without a name every branch could be main.
            if has(MARK) || known().is_none_or(|name| has(&name)) {
                return Err(err);
            }
            Ok(None)
        }
    }
}

/// Git holds its locks on the pushed refs from before `from` until this ends,
/// so `check_limit` counts from there.
fn prepared(place: &Place, all: Vec<Update>, from: Instant) -> Result<()> {
    if !all.iter().any(|u| u.name == MARK) && !branches(&all) {
        return Ok(());
    }
    let end = from + place.check_limit()?;
    let at = place.clone();
    let ask = within(end, move || {
        let Some(cfg) = concerns(&all, || at.config(), || at.known())? else {
            return Ok(None);
        };
        let mut record = match here() {
            Ok((_, repo)) => Some(record::Record::open(&at, repo)?),
            // Someone at the host's own shell. The next landing refuses it.
            Err(err) => {
                let text = format!("a guarded ref moves outside the forge: {err:#}");
                report::note(&at, &text);
                None
            }
        };
        let ask = admit(&at, &cfg, &all)?;
        if ask.is_none()
            && let Some(record) = &mut record
        {
            record.prepare(&cfg.main(), &all)?;
        }
        Ok(ask)
    })?;
    // A landing's holder opens the record again, checks the identity again and
    // writes the record itself.
    ask.map_or(Ok(()), |ask| hold::start(place, &ask, end))
}

/// Git has decided, so nothing here can fail the push. What went wrong is told.
fn ended(place: &Place, all: Vec<Update>, committed: bool) -> Result<()> {
    let mark = all.iter().find(|u| u.name == MARK).cloned();
    // Only a landing has a holder, and another transaction must not end it.
    let kept = mark.is_some() && hold::release(place);
    let settled = match here() {
        Ok((_, repo)) if mark.is_some() || branches(&all) => {
            let end = Instant::now() + place.check_limit()?;
            let at = place.clone();
            within(end, move || {
                record::Record::open(&at, repo)?.settle(&all, committed)
            })
            .context("the end of this push is not recorded")
        }
        _ => Ok(()),
    };
    if let Some(mark) = mark
        && committed
        && !kept
    {
        match attempt(&mark.new) {
            Ok(Attempt { land: None, .. }) => {}
            Ok(Attempt { land: Some(l), .. }) => {
                let text = format!(
                    "pull request {} landed at {}, but its locks were lost or gave no answer. \
                     Check that its source branch and its reviews did not change first",
                    l.pr, l.head
                );
                report::tell(place, Some((l.pr, &l.head)), &text);
            }
            Err(err) => {
                let text = format!("locks may be lost, mark {} is not read: {err:#}", mark.new);
                report::tell(place, None, &text);
            }
        }
    }
    if let Err(err) = settled {
        report::tell(place, None, &format!("{err:#}"));
    }
    Ok(())
}

fn pre_receive(place: &Place, all: &[Update]) -> Result<()> {
    if let Some(probe) = all.iter().find(|u| u.name.starts_with(PROBE)) {
        let cfg = place.config()?;
        ensure!(
            env_id("GITEA_PUSHER_ID")? == cfg.lander && all.len() == 1 && none(&probe.old),
            "only the lander asks, one question a push"
        );
        let (dir, repo) = here()?;
        record::Record::open(place, repo)?.check(&cfg.main())?;
        let source = match option("hgl-pr") {
            Some(pr) => {
                let issues = option("hgl-issues").unwrap_or_default();
                let issues = issues
                    .split(',')
                    .filter(|i| !i.is_empty())
                    .map(str::parse)
                    .collect::<Result<Vec<u64>, _>>()?;
                Some(facts::answer(&cfg, &dir, repo, pr.parse()?, &issues)?)
            }
            None => None,
        };
        let answer = Answer {
            receiver: identity(place, &dir, repo)?,
            source,
        };
        eprintln!("hgl-receiver {}", serde_json::to_string(&answer)?);
        // The question is never stored.
        bail!("answered");
    }
    if let Some(cfg) = concerns(all, || place.config(), || place.known())? {
        // The same check as in the transaction, without its locks. Only here
        // can the reason reach the lander.
        let ask = admit(place, &cfg, all)?;
        record::Record::open(place, here()?.1)?.check(&cfg.main())?;
        if let Some(ask) = ask {
            let land = &ask.land;
            let (now, _) = facts::read(&cfg, &ask.dir, ask.repo, land.pr, land.issues())?;
            now.require(land)?;
            if let Some(rules) = &land.rules {
                rules.settings_unchanged(&cfg)?;
                let runtime = hub::runtime()?;
                hub::within(&runtime, wait(&cfg.hub_wait)?, async {
                    let reader = hub::Reader::open(&cfg).await?;
                    reader.unchanged(&rules.hub).await
                })?;
            }
        }
    }
    Ok(())
}

fn option(key: &str) -> Option<String> {
    let count: usize = std::env::var("GIT_PUSH_OPTION_COUNT").ok()?.parse().ok()?;
    (0..count).find_map(|n| {
        let text = std::env::var(format!("GIT_PUSH_OPTION_{n}")).ok()?;
        Some(text.strip_prefix(key)?.strip_prefix('=')?.to_owned())
    })
}

/// Create the seed of repository `repo`'s identity, once. From here on the
/// receiver knows which branch it guards, even if the settings are lost.
fn init(place: &Place, repo: u64) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    place.config()?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(place.state.join(format!("{repo}.id")))
        .context("the repository already has an identity, or the state cannot be written")?;
    writeln!(file, "{}", hgl_ai_kit::hub::new_id())?;
    Ok(file.sync_all()?)
}

/// Give a restored repository another identity. Every attempt that names the old
/// one is void, and the record of its refs starts again. A push that the hook
/// has accepted can still commit, so it ends first.
fn renew(place: &Place, repo: u64) -> Result<()> {
    let file = place.state.join(format!("{repo}.id"));
    loop {
        let record = record::Record::open(place, repo)?;
        ensure!(file.is_file(), "repository {repo} has no identity to renew");
        let Some((push, process)) = record.running()? else {
            replace(&file, &format!("{}\n", hgl_ai_kit::hub::new_id()))?;
            return record.forget();
        };
        // The push needs the record to say how it ended.
        drop(record);
        eprintln!("waiting for push {push}: it was accepted and has not ended");
        // An interrupted wait starts again.
        let _ = hold::ready([process.as_raw_fd()], None);
    }
}

/// `receive --config FILE --state DIR --push PID PHASE`, where PID is the Git
/// process that runs the hook, the hook's own parent.
pub fn run(args: &[impl AsRef<OsStr>]) -> Result<()> {
    let from = Instant::now();
    let args: Vec<&OsStr> = args.iter().map(AsRef::as_ref).collect();
    let [a, file, b, state, c, push, phase, rest @ ..] = args.as_slice() else {
        bail!("usage: receive --config FILE --state DIR --push PID PHASE");
    };
    ensure!(
        *a == "--config" && *b == "--state" && *c == "--push",
        "unknown option"
    );
    let place = Place {
        file: file.into(),
        state: state.into(),
        push: push.to_str().context("push process")?.parse()?,
    };
    let stdin = || -> Result<String> {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok(text)
    };
    match (phase.to_str(), rest) {
        (Some("init"), [repo]) => init(&place, repo.to_str().context("repository ID")?.parse()?),
        (Some("renew"), [repo]) => renew(&place, repo.to_str().context("repository ID")?.parse()?),
        (Some("show"), []) => {
            println!("{}", serde_json::to_string_pretty(&place.config()?)?);
            // Apart from the settings, which a program may read.
            match std::fs::read_to_string(report::file(&place)) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
                log => {
                    eprint!("{}", log.unwrap_or_default());
                    Ok(())
                }
            }
        }
        (Some("hold"), []) => hold::serve(&place, &stdin()?),
        (Some("pre-receive"), []) => pre_receive(&place, &updates(&stdin()?)),
        (Some("prepared"), []) => prepared(&place, updates(&stdin()?), from),
        (Some(end @ ("committed" | "aborted")), []) => {
            ended(&place, updates(&stdin()?), end == "committed")
        }
        // Later versions of Git add phases. None of them decides.
        _ => stdin().map(drop),
    }
}

#[cfg(test)]
mod tests;
