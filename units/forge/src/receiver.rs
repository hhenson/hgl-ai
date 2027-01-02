//! The forge's side of a landing (#2962). Git runs this program as the
//! `reference-transaction` and `pre-receive.d` hook of a protected repository.
//!
//! The lander pushes main and its mark in one atomic push. The new mark commit
//! states the attempt. In the `prepared` phase Git holds both target refs. The
//! hook then holds the forge's database and every source branch, checks the
//! attempt against them and keeps them held until Git has committed or aborted.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::OsStr,
    io::Read,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock, mpsc},
    time::{Duration, Instant},
};

mod attempt;
mod facts;
mod flow;
mod hold;
pub mod hub;
mod index;
mod record;
mod report;
mod train;
mod unique;

use report::What;
use train::Mark;

pub use attempt::{Answer, Attempt, By, Evidence, Land, Refusal, Source};

pub const MARK: &str = "refs/lander/mark";
const LANDER: &str = "refs/lander";
const PROBE: &str = "refs/lander/probe/";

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
    /// Number of unit/platform pairs whose evidence is read together.
    #[serde(default = "gate_parallelism")]
    gate_parallelism: std::num::NonZeroUsize,
    /// How long the whole check may take, with the locks that it takes. Once it
    /// has passed only Git's own commit is left, and nothing interrupts that.
    /// A question waits no longer than this for a branch that moves.
    #[serde(default = "ten_seconds")]
    check_limit: String,
    /// After Git's commit: how long each lock may take to say that it was kept.
    #[serde(default = "two_seconds")]
    answer_wait: String,
    /// The repositories where a rules landing requires a v4 proof.
    #[serde(default)]
    unit_train_repositories: Vec<String>,
    /// Protected lander defaults for compile trains. Live rules take precedence.
    /// setting: empty | file | receiver: independent push verification
    #[serde(default)]
    train_repositories: Vec<String>,
    /// Protected proof for the groups of a repository: `compile` or `full`.
    /// setting: empty | file | receiver: independent push verification
    #[serde(default)]
    group_proof: std::collections::BTreeMap<String, String>,
    /// The repositories where a repository train of one may land with a v9 mark.
    #[serde(default)]
    repository_train_repositories: Vec<String>,
    /// The repository for which Builder injects the gate judge.
    judge_repository: Option<String>,
    /// Per-read ceilings for unit train inputs, in bytes.
    #[serde(default = "one_mib")]
    max_gate_file_bytes: usize,
    #[serde(default = "one_mib")]
    max_gate_diff_bytes: usize,
    #[serde(default = "four_mib")]
    max_gate_tree_bytes: usize,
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
fn gate_parallelism() -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(8).unwrap()
}
fn one_mib() -> usize {
    1 << 20
}
fn four_mib() -> usize {
    4 << 20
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
        let mut named = std::collections::BTreeSet::new();
        for name in &cfg.train_repositories {
            ensure!(
                hgl_ai_kit::hub::is_repo(name) && named.insert(name.to_ascii_lowercase()),
                "invalid or repeated train repository"
            );
        }
        named.clear();
        for (name, proof) in &cfg.group_proof {
            ensure!(
                hgl_ai_kit::hub::is_repo(name)
                    && named.insert(name.to_ascii_lowercase())
                    && matches!(proof.as_str(), "compile" | "full"),
                "invalid group proof default"
            );
        }
        for (kind, names) in [
            ("unit", &cfg.unit_train_repositories),
            ("repository", &cfg.repository_train_repositories),
        ] {
            let mut named = std::collections::BTreeSet::new();
            ensure!(
                names.iter().all(|name| hgl_ai_kit::hub::is_repo(name)
                    && named.insert(name.to_ascii_lowercase())),
                "invalid or repeated {kind} train repository"
            );
        }
        ensure!(
            cfg.judge_repository.as_deref().map_or(
                cfg.unit_train_repositories.is_empty(),
                hgl_ai_kit::hub::is_repo
            ),
            "unit trains require the builder's judge repository"
        );
        ensure!(
            cfg.lander > 0
                && cfg.max_gate_file_bytes > 0
                && cfg.max_gate_diff_bytes > 0
                && cfg.max_gate_tree_bytes > 0
                && !cfg.main.is_empty()
                && !cfg.schema.is_empty()
                && cfg.repositories.is_absolute()
                && cfg.database.is_absolute(),
            "incomplete receiver settings"
        );
        Ok(cfg)
    }

    fn repository_train(&self, name: &str) -> bool {
        self.repository_train_repositories
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(name))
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
    /// The nonce of the attempt that this push states, once it has been read.
    nonce: Arc<OnceLock<(String, bool)>>,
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

fn checked_settings(settings: &str, file: &Path) -> Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(file)?;
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == settings,
        "the landing settings changed"
    );
    Ok(bytes)
}

/// Only the older versions can rely on the lander's own read.
fn settings_unchanged(settings: &str, cfg: &Config) -> Result<()> {
    if let Some(file) = &cfg.landing_settings {
        checked_settings(settings, file)?;
    }
    Ok(())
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

/// The ref `under` and every ref below it, with their objects.
fn refs(under: &str) -> Result<HashMap<String, String>> {
    let text = git(&["for-each-ref", "--format=%(objectname) %(refname)", under])?;
    Ok(listed(&text))
}

/// Lines of an object and a ref. Git's own file has others too, for a comment
/// or the object of a tag.
fn listed(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter(|line| !line.starts_with(['#', '^']))
        .filter_map(|line| line.split_once(' '))
        .map(|(oid, name)| (name.to_owned(), oid.to_owned()))
        .collect()
}

/// What tells a step of Git's `pack-refs` from a move.
struct Refs {
    now: HashMap<String, String>,
    packed: HashMap<String, String>,
    /// Someone holds Git's lock on `packed-refs`.
    locked: bool,
    committed: bool,
}

impl Refs {
    fn read(committed: bool) -> Result<Self> {
        let dir = PathBuf::from(std::env::var_os("GIT_DIR").context("not run by Git")?);
        let packed = match std::fs::read_to_string(dir.join("packed-refs")) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            text => text?,
        };
        Ok(Self {
            now: refs("refs")?,
            packed: listed(&packed),
            locked: dir.join("packed-refs.lock").try_exists()?,
            committed,
        })
    }

    /// `pack-refs` first writes each ref to `packed-refs`, which looks like a
    /// creation. It keeps that file locked until its `committed` hook has ended,
    /// which a creation does not. Then it removes the ref's own file, which looks
    /// like a deletion. A real deletion keeps `packed-refs` locked until it has
    /// committed.
    fn stands(&self, u: &Update) -> bool {
        let is = |refs: &HashMap<String, String>, oid: &String| refs.get(&u.name) == Some(oid);
        match (none(&u.old), none(&u.new), self.committed) {
            (true, false, false) => is(&self.now, &u.new),
            (true, false, true) => self.locked && is(&self.packed, &u.new),
            (false, true, false) => !self.locked && is(&self.packed, &u.old),
            (false, true, true) => is(&self.now, &u.old),
            _ => false,
        }
    }
}

/// `all` without the refs that Git only packs. `gc` after a push does that, with
/// the environment of the push.
fn moves(mut all: Vec<Update>, committed: bool) -> Result<Vec<Update>> {
    if all.iter().any(|u| none(&u.old) != none(&u.new)) {
        let refs = Refs::read(committed)?;
        all.retain(|u| !refs.stands(u));
    }
    Ok(all)
}

fn parents(commit: &str) -> Result<Vec<String>> {
    let line = git(&[
        "--no-replace-objects",
        "rev-list",
        "--no-walk",
        "--parents",
        commit,
        "--",
    ])?;
    // A blob can show the same message as a root mark, but rev-list
    // emits no commit for it. A peeled tag names a different object.
    let mut fields = line.split_whitespace();
    ensure!(fields.next() == Some(commit), "expected a commit object");
    Ok(fields.map(Into::into).collect())
}

fn attempt(place: &Place, mark: &str) -> Result<Mark> {
    let text = git(&[
        "--no-replace-objects",
        "show",
        "--no-patch",
        "--format=%B",
        mark,
        "--",
    ])?;
    Mark::read(&text, |nonce, scoped| {
        let _ = place.nonce.set((nonce.into(), scoped));
    })
}

/// The repository's identity. A copy of its refs, objects and even its files
/// has another: the inode and file system are read, never stored.
fn identity(place: &Place, dir: &Path, repo: u64) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let file = place.state.join(format!("{repo}.id"));
    let seed = std::fs::read_to_string(&file).with_context(|| {
        format!("repository {repo} has no receiver identity: run `init {repo}`")
    })?;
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
        ensure!(
            !landers(all),
            "only the lander moves its mark and the refs beside it"
        );
        return Ok(None);
    }
    let mark = to_mark.context("the lander moves main only with its mark")?;
    // Read first, so that each refusal of the lander's push can state its nonce.
    let stated = attempt(place, &mark.new);
    ensure!(
        all.len() == 1 + usize::from(to_main.is_some()) && !none(&mark.new),
        "the lander moves main and its mark, and nothing else"
    );
    let mut stated = stated?;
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
    if let Some((_, hub)) = land.evidence() {
        ensure!(
            hub.iter().any(|b| b.stream == hgl_ai_kit::hub::EVENTS),
            "the attempt binds no events"
        );
    }
    if let Some(tasks) = &mut stated.tasks {
        tasks.history = place.state.join("forge-history-v2.sqlite");
        tasks.destination(&dir, cfg, main, &land)?;
    }
    land.verify_for(main, &dir, cfg, stated.tasks.as_ref())?;
    let cfg = cfg.clone();
    Ok(Some(hold::Request {
        cfg,
        dir,
        repo,
        receiver: stated.receiver,
        tasks: stated.tasks,
        land,
        all: all.to_vec(),
    }))
}

/// A ref at or below `refs/lander`. Any of them could keep Git from making the
/// mark.
fn landers(all: &[Update]) -> bool {
    all.iter().any(|u| {
        u.name
            .strip_prefix(LANDER)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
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
    let lander = landers(all);
    if !lander && !branches(all) {
        return Ok(None);
    }
    match read() {
        Ok(cfg) => Ok((lander || has(&cfg.main())).then_some(cfg)),
        Err(err) => {
            // Without a name every branch could be main.
            if lander || known().is_none_or(|name| has(&name)) {
                return Err(err);
            }
            Ok(None)
        }
    }
}

/// Git holds its locks on the pushed refs from before `from` until this ends,
/// so `check_limit` counts from there.
fn prepared(place: &Place, all: Vec<Update>, from: Instant) -> Result<()> {
    if !landers(&all) && !branches(&all) {
        return Ok(());
    }
    let end = from + place.check_limit()?;
    let at = place.clone();
    let ask = within(end, move || {
        let all = moves(all, false)?;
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
    let all = if committed && (landers(&all) || branches(&all)) {
        // Unread, each counts as a move: at worst that is one report too many.
        moves(all.clone(), true).unwrap_or(all)
    } else {
        all
    };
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
    let landing = mark.is_some();
    let mut told = Vec::new();
    if let Some(mark) = mark
        && committed
        && !kept
    {
        match attempt(place, &mark.new) {
            Ok(Mark { land: None, .. }) => {}
            Ok(Mark {
                land: Some(landing),
                ..
            }) => {
                for l in landing.inputs() {
                    let text = format!(
                        "pull request {} landed at {}, but its locks were lost or gave no answer. \
                         Check that its source branch and its reviews did not change first",
                        l.pr, l.head
                    );
                    let land = Some((l.pr, l.head));
                    told.push(report::tell(place, What::LocksLost, land, &text));
                }
            }
            Err(err) => {
                let text = format!("locks may be lost, mark {} is not read: {err:#}", mark.new);
                told.push(report::tell(place, What::LocksLost, None, &text));
            }
        }
    }
    if let Err(err) = settled {
        let text = format!("{err:#}");
        told.push(report::tell(place, What::EndUnrecorded, None, &text));
    }
    report::send(place, told, landing);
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
        let source = attempt::question(&probe.name, option)?
            .map(|(pr, issues)| facts::answer(&cfg, &dir, repo, pr, &issues))
            .transpose()?;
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
            for input in land.inputs() {
                let (now, _) = facts::read(&cfg, &ask.dir, ask.repo, input.pr, input.issues)?;
                now.require(&input)?;
            }
            if let Some((settings, hub)) = land.evidence() {
                settings_unchanged(settings, &cfg)?;
                let runtime = hub::runtime()?;
                hub::within(&runtime, wait(&cfg.hub_wait)?, async {
                    let reader = hub::Reader::open(&cfg).await?;
                    reader.finish(hub, ask.tasks.as_ref(), &ask.dir).await
                })?;
            }
        }
    }
    Ok(())
}

/// A refused push that states an attempt gives its reason as a
/// `receiver-refusal.v1` or v2 too. The early check's reaches the lander. The one in
/// the transaction is certain only in the forge's log.
fn state_refusal(place: &Place, all: &[Update], result: Result<()>) -> Result<()> {
    if let Err(err) = &result
        && all.iter().any(|u| u.name == MARK)
    {
        let named = place.nonce.get();
        let refusal = Refusal::of(err).stated(named.map(|(nonce, _)| nonce));
        let prefix = if named.is_some_and(|(_, scoped)| *scoped) {
            "hgl-refused-v2"
        } else {
            "hgl-refused"
        };
        eprintln!("{prefix} {}", serde_json::to_string(&refusal)?);
    }
    result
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
fn renew(place: &Place, repo: u64, reason: &str) -> Result<()> {
    let file = place.state.join(format!("{repo}.id"));
    loop {
        ensure!(
            file.is_file(),
            "repository {repo} has no identity to renew: run `init {repo}`"
        );
        let record = record::Record::open_to_renew(place, repo)?;
        let Some((push, process)) = record.running(None)? else {
            replace(&file, &format!("{}\n", hgl_ai_kit::hub::new_id()))?;
            let before = record.line()?;
            record.forget(place)?;
            let text = format!("repository {repo} was renewed: {reason}. Its record was {before}");
            report::note(place, &text);
            return Ok(());
        };
        // The push needs the record to say how it ended.
        drop(record);
        eprintln!(
            "waiting for push {push}: it was accepted and has not ended. If it hangs, end that process"
        );
        // An interrupted wait starts again.
        let _ = hold::ready([process.as_raw_fd()], None);
    }
}

/// What stalls repository `repo`, and the way past it. It changes nothing.
fn tell_state(place: &Place, repo: u64) -> Result<()> {
    let cfg = place.config()?;
    let dir = facts::repository(&mut facts::Database::open(&cfg, "BEGIN")?, &cfg, repo)?;
    let record = record::Record::open(place, repo)?;
    let mut now = std::collections::BTreeMap::new();
    for name in record.names() {
        let ask = ["for-each-ref", "--format=%(objectname) %(refname)", name];
        // Git lists the refs below it too, also where it is gone itself.
        let mut all = listed(&output(facts::git_in(&dir).args(ask))?);
        now.insert(name.clone(), all.remove(name).unwrap_or_default());
    }
    let runs = record.running(None)?.map(|(push, _)| push);
    println!("{}{}", record.places(&now), record.case(&now, runs));
    Ok(())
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
        nonce: Arc::default(),
    };
    let stdin = || -> Result<String> {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok(text)
    };
    match (phase.to_str(), rest) {
        (Some("init"), [repo]) => init(&place, repo.to_str().context("repository ID")?.parse()?),
        (Some("state"), [repo]) => {
            tell_state(&place, repo.to_str().context("repository ID")?.parse()?)
        }
        (Some("renew"), [repo, more @ ..]) => {
            let reason = match more {
                [] => "no reason given",
                [flag, text] if *flag == "--reason" => text.to_str().context("the reason")?,
                _ => bail!("usage: renew N [--reason TEXT]"),
            };
            renew(
                &place,
                repo.to_str().context("repository ID")?.parse()?,
                reason,
            )
        }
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
        (Some("pre-receive"), []) => {
            let all = updates(&stdin()?);
            let result = state_refusal(&place, &all, pre_receive(&place, &all));
            // Such a push ends here: a question always, a landing if it is refused.
            let lander = |u: &Update| u.name == MARK || u.name.starts_with(PROBE);
            if result.is_err() && all.iter().any(lander) {
                report::send(&place, Vec::new(), true);
            }
            result
        }
        (Some("prepared"), []) => {
            let all = updates(&stdin()?);
            state_refusal(&place, &all, prepared(&place, all.clone(), from))
        }
        (Some(end @ ("committed" | "aborted")), []) => {
            ended(&place, updates(&stdin()?), end == "committed")
        }
        // Later versions of Git add phases. None of them decides.
        _ => stdin().map(drop),
    }
}

#[cfg(test)]
mod tests;
