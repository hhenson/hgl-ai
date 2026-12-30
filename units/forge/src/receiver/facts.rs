//! The forge's own state for one pull request, read from its database and from
//! the source repository. The caller decides what is locked while it is read.
use super::{Config, Source, hold::Locker, output, train::Input, wait};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Datelike, SecondsFormat};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

/// One transaction on the forge's database, in a `sqlite3` process of its own.
/// The transaction ends with this value.
pub(super) struct Database(Locker);

const END: &str = "-- end";

impl Database {
    pub fn check(&mut self) -> Result<()> {
        self.0.check()
    }

    /// With `begin` `BEGIN IMMEDIATE` every write of the forge waits.
    pub fn open(cfg: &Config, begin: &str) -> Result<Self> {
        // The program would make an empty file in place of a missing one.
        ensure!(cfg.database.is_file(), "the forge's database is missing");
        Self::at(&cfg.database, begin, wait(&cfg.database_wait)?)
    }

    pub(super) fn at(path: &Path, begin: &str, timeout: Duration) -> Result<Self> {
        let program = Locker::start(
            Command::new("sqlite3")
                .args(["-batch", "-bail", "-init", "/dev/null"])
                .arg(path),
        );
        let mut db = Self(program.context("cannot run sqlite3")?);
        let ms = timeout.as_millis();
        db.text(&format!(".mode json\n.timeout {ms}\n{begin};"))
            .context("the forge's database is in use")?;
        Ok(db)
    }

    /// The rows as the program's own JSON; empty without a row.
    pub(super) fn text(&mut self, sql: &str) -> Result<String> {
        let ask = self.0.ask.as_mut().context("no pipe")?;
        writeln!(ask, "{sql}\n.print \"{END}\"")?;
        ask.flush()?;
        let mut text = String::new();
        loop {
            let from = text.len();
            // It ends at its first error.
            ensure!(
                self.0.say.read_line(&mut text)? > 0,
                "the forge's database gave no answer"
            );
            if text[from..].trim_end() == END {
                text.truncate(from);
                return Ok(text);
            }
        }
    }

    fn row<T: DeserializeOwned>(&mut self, sql: &str) -> Result<Option<T>> {
        let mut rows = self.rows(sql)?;
        ensure!(rows.len() <= 1, "more than one row");
        Ok(rows.pop())
    }

    pub(super) fn rows<T: DeserializeOwned>(&mut self, sql: &str) -> Result<Vec<T>> {
        let text = self.text(sql)?;
        if text.is_empty() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// End the transaction. True if it was open, and so locked, until now.
    pub fn release(mut self, limit: Duration) -> bool {
        // The program ends at its first error, as without a transaction.
        let text = format!("ROLLBACK;\n.print \"{END}\"\n");
        self.0.release(&text, END, limit)
    }
}

#[derive(serde::Deserialize)]
struct Number {
    n: i64,
}

#[derive(serde::Deserialize)]
struct Names {
    owner: String,
    name: String,
}

#[derive(serde::Deserialize)]
struct Pull {
    issue: i64,
    source: u64,
    branch: String,
    base: String,
    merged: i64,
    closed: i64,
    flow: i64,
}

/// The columns that say who wrote a row. The name and the kind of account are
/// the user's own and can change without the row.
fn author(id: &str) -> String {
    format!(
        "{id}, original_author_id, hex(original_author) AS original_author, \
         (SELECT hex(u.lower_name) || ' ' || u.type FROM user u WHERE u.id = {id}) AS author"
    )
}

/// The branch that a pull request's head really is.
pub(super) struct Binding {
    /// A path through `open`, so it stays valid if the forge renames the
    /// repository: Git then still removes the lock that it made.
    pub dir: PathBuf,
    pub branch: String,
    repo: u64,
    issue: i64,
    open: File,
}

/// A path to the open directory for this process and for those that it starts.
fn through(dir: &File) -> Result<PathBuf> {
    let fd = dir.as_raw_fd();
    // SAFETY: the descriptor is open. Without its flag a new process keeps it.
    ensure!(
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == 0,
        "cannot share the source repository"
    );
    Ok(format!("/proc/self/fd/{fd}").into())
}

pub(super) fn repository(db: &mut Database, cfg: &Config, id: u64) -> Result<PathBuf> {
    let row: Option<Names> = db.row(&format!(
        "SELECT u.lower_name AS owner, r.lower_name AS name FROM repository r \
         JOIN user u ON u.id = r.owner_id WHERE r.id = {id};"
    ))?;
    let at = row.with_context(|| format!("the forge has no repository {id}"))?;
    let path = cfg.repositories.join(at.owner);
    Ok(std::fs::canonicalize(
        path.join(format!("{}.git", at.name)),
    )?)
}

pub(super) fn bind(
    db: &mut Database,
    cfg: &Config,
    dir: &Path,
    repo: u64,
    pr: u64,
) -> Result<Binding> {
    let version: Option<Number> = db.row("SELECT version AS n FROM version;")?;
    let version = version.context("the forge's tables have no version")?.n;
    ensure!(
        cfg.schema.contains(&version),
        "the forge's tables are version {version}, which the settings do not allow. Once this \
         program is known to read them, add {version} to `schema` in [receiver]"
    );
    ensure!(
        repository(db, cfg, repo)? == dir,
        "repository {repo} is not this one"
    );
    let row: Option<Pull> = db.row(&format!(
        "SELECT p.issue_id AS issue, p.head_repo_id AS source, p.head_branch AS branch, \
         p.base_branch AS base, p.has_merged AS merged, i.is_closed AS closed, p.flow AS flow \
         FROM pull_request p JOIN issue i ON i.id = p.issue_id AND i.repo_id = p.base_repo_id \
         WHERE p.base_repo_id = {repo} AND p.\"index\" = {pr};"
    ))?;
    let at = row.with_context(|| format!("the forge has no pull request {pr} here"))?;
    ensure!(
        at.merged == 0 && at.closed == 0 && at.base == cfg.main,
        "pull request {pr} is not open onto {}",
        cfg.main
    );
    // A head pushed to `refs/for/` has no branch of its own to hold.
    ensure!(at.flow == 0, "pull request {pr} has no source branch");
    let open = File::open(repository(db, cfg, at.source)?)?;
    Ok(Binding {
        dir: through(&open)?,
        open,
        branch: format!("refs/heads/{}", at.branch),
        repo: at.source,
        issue: at.issue,
    })
}

/// The entries of the newest move's second, and that second. Its own entry alone
/// can repeat when a branch leaves and returns within a second. Older ones may
/// expire.
pub(super) fn newest(log: &str, head: &str) -> Result<(String, i64)> {
    let time = |line: &str| {
        let who = line.split('\t').next()?;
        Some(who.rsplit(' ').nth(1)?.to_owned())
    };
    let last = log
        .lines()
        .next_back()
        .context("the source branch's history is empty or expired: push a new commit to it")?;
    ensure!(
        last.split(' ').nth(1) == Some(head),
        "the branch history does not end at the head"
    );
    let at = time(last).context("the branch history has no time")?;
    let same: Vec<&str> = log
        .lines()
        .rev()
        .take_while(|line| time(line).as_ref() == Some(&at))
        .collect();
    Ok((same.join("\n"), at.parse()?))
}

/// The time as Git writes it into a branch's history: the kernel's coarse clock,
/// which is a little behind the exact one.
fn clock() -> Result<(i64, Duration)> {
    let mut now = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `now` is writable for the whole struct.
    let read = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, now.as_mut_ptr()) };
    ensure!(read == 0, "clock: {}", std::io::Error::last_os_error());
    // SAFETY: a zero return means that the call filled `now`.
    let now = unsafe { now.assume_init() };
    Ok((now.tv_sec, Duration::from_nanos(now.tv_nsec.try_into()?)))
}

/// How much is left of the second `moved` at the time `now`. `None`: it is over.
pub(super) fn left(moved: i64, now: (i64, Duration)) -> Result<Option<Duration>> {
    ensure!(
        moved <= now.0,
        "the source branch's newest move is later than the forge's clock"
    );
    Ok((moved == now.0).then(|| Duration::from_secs(1).saturating_sub(now.1)))
}

/// Git in another repository, free of the hook's own environment and hooks.
pub(super) fn git_in(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.args(["-c", "core.hooksPath=/dev/null", "--git-dir"])
        .arg(dir);
    cmd
}

impl Binding {
    /// Group locks by the directory we actually opened. A rename can
    /// precede the Forge database update.
    pub fn directory(&self) -> Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = self.open.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }

    fn head(&self) -> Result<String> {
        output(git_in(&self.dir).args(["rev-parse", "--verify", "--end-of-options", &self.branch]))
            .map(|s| s.trim().to_owned())
            .with_context(|| format!("the source branch {} is gone", self.branch))
    }

    /// The branch's newest move, and its second. Git writes it with the ref
    /// itself, so it never lags as webhooks and the timeline do. Only the text
    /// counts: `git gc` puts the same text in another file.
    fn visit(&self, head: &str) -> Result<(String, i64)> {
        let log = std::fs::read_to_string(self.dir.join("logs").join(&self.branch))
            .context("the source branch has no history")?;
        let (newest, moved) = newest(&log, head)?;
        let text = format!("{}\n{}\n{newest}", self.repo, self.branch);
        Ok((hex::encode(Sha256::digest(text)), moved))
    }

    /// Everything the forge holds that the evidence can rest on, as `facts` of
    /// `receiver-answer.v1` lists it. Each input of the blocking count is here:
    /// an edit can turn a P2 into a P1, the lowest comment at a place opens its
    /// thread, and the opener's name and commit say if and where it blocks. The
    /// risk evidence also rests on what any text of the pull request closes, in
    /// each repository of the forge, and on who added and removed each label.
    /// Whatever else is new on a subject counts too, of any kind.
    fn digest(&self, db: &mut Database, repo: u64, issues: &[u64]) -> Result<String> {
        let mut ids = vec![self.issue];
        for n in issues {
            let row: Option<Number> = db.row(&format!(
                "SELECT id AS n FROM issue WHERE repo_id = {repo} AND \"index\" = {n};"
            ))?;
            ids.push(
                row.with_context(|| format!("the forge has no issue {n} here"))?
                    .n,
            );
        }
        let pull = self.issue;
        // The forge records a closing reference on the issue that it closes,
        // whichever text has it: 1 closes, 2 reopens.
        let closes = format!("FROM comment WHERE ref_issue_id = {pull} AND ref_action IN (1, 2)");
        let closing: Vec<Number> = db.rows(&format!(
            "SELECT DISTINCT issue_id AS n {closes} ORDER BY n;"
        ))?;
        ids.extend(closing.iter().map(|issue| issue.n));
        // An attempt may name the issues in another order than its question.
        ids.sort_unstable();
        ids.dedup();
        let mut hash = Sha256::new();
        for query in [
            format!(
                "SELECT hex(name) AS title, hex(content) AS text FROM issue WHERE id = {pull};"
            ),
            // An ordinary comment can name an issue that is on record already.
            format!(
                "SELECT id, hex(content) AS text FROM comment \
                 WHERE issue_id = {pull} AND type = 0 ORDER BY id;"
            ),
            format!("SELECT id, issue_id, ref_action {closes} ORDER BY id;"),
        ] {
            hash.update(db.text(&query)?);
            hash.update(END);
        }
        for id in ids {
            for query in [
                format!(
                    "SELECT id, repo_id, \"index\", is_closed, is_pull FROM issue WHERE id = {id};"
                ),
                format!(
                    "SELECT l.id, l.name FROM issue_label i JOIN label l ON l.id = i.label_id \
                     WHERE i.issue_id = {id} ORDER BY l.id;"
                ),
                // The whole timeline: any record since is a new one.
                format!(
                    "SELECT count(*) AS records, max(id) AS last FROM comment \
                     WHERE issue_id = {id};"
                ),
                // The history of the labels, which outlives them.
                format!(
                    "SELECT id, {}, label_id, hex(content) AS added, created_unix, \
                     (SELECT hex(l.name) FROM label l WHERE l.id = label_id) AS label \
                     FROM comment WHERE issue_id = {id} AND type = 7 ORDER BY id;",
                    author("poster_id")
                ),
                format!(
                    "SELECT id, type, {}, reviewer_team_id, official, commit_id, stale, \
                     dismissed, hex(content) AS text FROM review \
                     WHERE issue_id = {id} ORDER BY id;",
                    author("reviewer_id")
                ),
                format!(
                    "SELECT id, type, {}, review_id, hex(tree_path) AS path, line, \
                     commit_sha, old_ref, resolve_doer_id, invalidated, \
                     hex(content) AS text FROM comment \
                     WHERE issue_id = {id} AND type IN (21, 22) ORDER BY id;",
                    author("poster_id")
                ),
            ] {
                hash.update(db.text(&query)?);
                hash.update(END);
            }
        }
        Ok(hex::encode(hash.finalize()))
    }

    /// With the second of the branch's newest move.
    pub(super) fn source(
        &self,
        db: &mut Database,
        repo: u64,
        pr: u64,
        issues: &[u64],
    ) -> Result<(Source, i64)> {
        let head = self.head()?;
        let (visit, moved) = self.visit(&head)?;
        let facts = self.digest(db, repo, issues)?;
        let source = Source {
            pr,
            head,
            visit,
            moved: None,
            facts,
        };
        Ok((source, moved))
    }
}

/// Read without any lock on the source: never an acceptance.
pub(super) fn read(
    cfg: &Config,
    dir: &Path,
    repo: u64,
    pr: u64,
    issues: &[u64],
) -> Result<(Source, i64)> {
    let mut db = Database::open(cfg, "BEGIN")?;
    bind(&mut db, cfg, dir, repo, pr)?.source(&mut db, repo, pr, issues)
}

/// The answer to a question. A branch that is deleted and made again within a
/// second has the same history as before. So the visit is told only once its
/// second was over when it was read: whatever is made later has a later time.
pub(super) fn answer(
    cfg: &Config,
    dir: &Path,
    repo: u64,
    pr: u64,
    issues: &[u64],
) -> Result<Source> {
    let end = Instant::now() + wait(&cfg.check_limit)?;
    loop {
        // Before the history is read.
        let now = clock()?;
        let (mut source, moved) = read(cfg, dir, repo, pr, issues)?;
        let Some(left) = left(moved, now)? else {
            source.moved = DateTime::from_timestamp(moved, 0)
                .filter(|at| (0..=9999).contains(&at.year()))
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true));
            return Ok(source);
        };
        if Instant::now() + left > end {
            bail!("the source branch still moves: ask again");
        }
        std::thread::sleep(left);
    }
}

impl Source {
    pub(super) fn require(&self, land: &Input<'_>) -> Result<()> {
        ensure!(self.pr == land.pr, "wrong pull request");
        ensure!(self.head == land.head, "the head moved");
        ensure!(
            self.visit == land.visit,
            "the branch moved since the attempt's visit"
        );
        ensure!(
            land.facts.is_none_or(|facts| facts == self.facts),
            "reviews, threads or labels changed on the forge"
        );
        Ok(())
    }
}

impl Binding {
    /// The digest binds the labels, but cannot tell whether one is a hold.
    pub(super) fn check_holds(
        &self,
        db: &mut Database,
        land: &serde_json::Value,
        pr: u64,
    ) -> Result<()> {
        let member = land["members"]
            .as_array()
            .and_then(|ms| ms.iter().find(|m| m["pr"] == pr))
            .context("missing member")?;
        if super::flow::needs(member, "no-hold") {
            #[derive(serde::Deserialize)]
            struct Label {
                name: String,
            }
            let labels:Vec<Label>=db.rows(&format!("SELECT l.name FROM issue_label i JOIN label l ON l.id=i.label_id WHERE i.issue_id={};",self.issue))?;
            for label in labels {
                super::flow::unheld(land, &label.name).with_context(|| format!("PR {pr}"))?
            }
        }
        Ok(())
    }
}
