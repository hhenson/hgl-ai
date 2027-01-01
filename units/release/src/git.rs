//! The unit's own bare copy of one repository. The commands and their
//! environment are v3's lander's (`units/lander/src/git.rs`, from v2's
//! `crates/forge/src/forge/git.rs`): no ambient configuration, no hooks, and a credential
//! only in the environment of the one command that needs it. Here the copy stays between
//! two runs. A push moves nothing but what it names, from where it was seen.
//!
//! One copy serves the forge and GitHub, since a sync needs the commits of both. What each
//! has is under refs of its own, so GitHub's is never taken for the forge's, and a copy has
//! one writer at a time ([`Shelf`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use hgl_ai_kit::{Time, hub::is_head};
use regex::Regex;
use tokio::{
    io::AsyncWriteExt as _,
    sync::{OwnedRwLockWriteGuard, RwLock},
};

use crate::{
    figures::Live,
    github::figures::Public,
    list::List,
    redact::line,
    sources::{Extra, Landing, Pin, Seen, wrong_by},
};

const MAIN: &str = "refs/forge/main";
const TAGS: &str = "refs/forge/tags/";
/// GitHub's `main`. Its tags are not fetched: they are asked of its API.
const PUBLIC: &str = "refs/github/main";
/// Where [`Copy::change`] and [`Copy::join`] keep their commit.
const CHANGE: &str = "refs/release/change";
/// Who makes a commit of the proof.
const PROVER: &str = "hgl-ai release <release@example.invalid>";

/// The server did not take a push, in its words for the ref.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "git push failed: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// What Git's words for an error say of the copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// Nothing, as of a full disk, a refusal or a server that is away. A new copy would meet it
    /// too.
    No,
    /// It may be damaged, or what the remote has or sent is. Only the copy itself can tell.
    Maybe,
    /// It is locked or damaged, so only a new one can take what the remote has.
    Yes,
}

/// A command of Git that ended with an error.
#[derive(Debug)]
struct Failed {
    name: String,
    /// What Git said, without an address or a credential.
    why: Option<String>,
    fault: Fault,
}

impl Failed {
    fn new(name: &str, stderr: &[u8], dir: &Path, remote: Option<&Remote>) -> Self {
        let text = String::from_utf8_lossy(stderr);
        Self {
            name: name.to_owned(),
            why: cause(&text, dir, remote),
            fault: fault(&text),
        }
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "git {} failed", self.name)?;
        self.why.iter().try_for_each(|why| write!(f, ": {why}"))
    }
}

impl std::error::Error for Failed {}

/// The most characters of Git's words that are shown.
const MOST: usize = 400;

/// The last two errors that Git named, or else its last line. Two, since the last one is often
/// only what came of the one before, such as `invalid index-pack output` after a full disk.
fn cause(text: &str, dir: &Path, remote: Option<&Remote>) -> Option<String> {
    let lines = text.split(['\n', '\r']).map(str::trim);
    let lines: Vec<_> = lines.filter(|line| !line.is_empty()).collect();
    let errors = lines.iter().filter_map(|line| {
        let of = |kind| line.strip_prefix(kind);
        of("fatal: ").or_else(|| of("error: "))
    });
    let errors: Vec<_> = errors.collect();
    let said = match errors.len() {
        0 => (*lines.last()?).to_owned(),
        n => errors[n.saturating_sub(2)..].join("; "),
    };
    // Cut after the masking: a part of an address would not be known for one.
    let shown = line(&masked(&said, dir, remote));
    Some(shown.chars().take(MOST).collect())
}

/// Without the address of the remote, its host and its credential, nor where the copy is.
fn masked(said: &str, dir: &Path, remote: Option<&Remote>) -> String {
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"[A-Za-z][A-Za-z0-9+.-]*://[^\s'"]+"#).expect("address pattern")
    });
    let mut said = said.to_owned();
    if let Some(remote) = remote {
        let secret = remote.authorization.as_deref();
        let secret = secret.and_then(|value| value.split_whitespace().last());
        if let Some(secret) = secret {
            said = said.replace(secret, "[redacted]");
        }
    }
    said = ADDRESS.replace_all(&said, "[address]").into_owned();
    let host = remote.and_then(|remote| url::Url::parse(&remote.url).ok());
    let host = host.as_ref().and_then(url::Url::host_str);
    if let Some(host) = host.map(|host| host.trim_matches(['[', ']'])) {
        // A name of one word, such as `git`, can also be a part of another.
        let whole = Regex::new(&format!(r"(?i)\b{}\b", regex::escape(host)));
        said = match whole {
            Ok(whole) if !host.contains(':') => whole.replace_all(&said, "[address]").into_owned(),
            _ => said.replace(host, "[address]"),
        };
    }
    match dir.to_str().filter(|dir| !dir.is_empty()) {
        Some(dir) => said.replace(dir, "[copy]"),
        None => said,
    }
}

/// What the words of a failed command say of the copy.
fn fault(text: &str) -> Fault {
    const ELSEWHERE: [&str; 5] = [
        "No space left on device",
        "Disk quota exceeded",
        "Permission denied",
        "Read-only file system",
        "Too many open files",
    ];
    // Of a lock, a ref or a file of the copy, which no remote has a part in.
    const YES: [&str; 9] = [
        ".lock': File exists",
        // Git 2.53 says this of a ref whose lock is there, and the next of `a` beside `a/b`.
        "failed: reference already exists",
        "failed: refname conflict",
        "; cannot create 'refs/",
        "reference broken",
        "broken ref",
        "bad object refs/",
        "does not point to a valid object",
        // An object, with its file.
        "(stored in ",
    ];
    const MAYBE: [&str; 18] = [
        "cannot lock ref",
        "not a git repository",
        "unexpected line in",
        "bad config",
        "bad shallow line",
        "bad object",
        "bad ref",
        "bad tree",
        "invalid sha1 pointer",
        "is corrupt",
        "object corrupt or missing",
        "loose object",
        "unable to unpack",
        "missing blob",
        "missing tree",
        "missing commit",
        "unable to parse object",
        "did not send all necessary objects",
    ];
    // What the server says of itself is not about the copy.
    let own = || text.lines().filter(|line| !line.starts_with("remote:"));
    let says = |words: &[&str]| own().any(|line| words.iter().any(|word| line.contains(word)));
    if says(&ELSEWHERE) {
        Fault::No
    } else if says(&YES) {
        Fault::Yes
    } else if says(&MAYBE) {
        Fault::Maybe
    } else {
        Fault::No
    }
}

/// Where a repository is fetched from, with the value of its `Authorization` header.
pub struct Remote {
    pub url: String,
    pub authorization: Option<String>,
    /// Its main branch.
    pub main: String,
}

/// What [`crate::github`] asks of Git. The unit's tests run on a scripted one.
#[async_trait]
pub trait Git: Send + Sync {
    /// Bring GitHub's `main` into the copy of a repository, and say where it is.
    async fn fetch(&self, repo: &str, remote: &Remote) -> Result<String>;

    /// See [`Copy::beyond`].
    async fn beyond(&self, repo: &str, of: &str, without: &str) -> Result<Vec<Extra>>;

    /// See [`Copy::join`].
    async fn join(
        &self,
        repo: &str,
        onto: &str,
        main: &str,
        by: &str,
        message: &str,
    ) -> Result<String>;

    /// The tree of a commit of the copy.
    async fn tree(&self, repo: &str, commit: &str) -> Result<String>;

    /// Make a commit in the copy: `onto` with these files, each `(path, text)`.
    async fn change(
        &self,
        repo: &str,
        onto: &str,
        files: &[(&str, &str)],
        subject: &str,
    ) -> Result<String>;

    /// Put `commit` of the copy under `name`, a whole `refs/...`, where the remote has it at
    /// `from`, which `commit` follows. `None`: where the remote does not have it.
    async fn push(
        &self,
        repo: &str,
        remote: &Remote,
        name: &str,
        commit: &str,
        from: Option<&str>,
    ) -> Result<()>;
}

/// The copies in one directory, one for each repository. Whoever uses the directory shares
/// this: a command that writes to a copy has it alone, and those that read it share it.
pub struct Shelf {
    dir: PathBuf,
    locks: Mutex<BTreeMap<String, Arc<RwLock<()>>>>,
}

impl Shelf {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            locks: Mutex::default(),
        })
    }

    /// `repo`: a name that was checked, since it is one part of a path. `wait`: how long
    /// one command may take, once it has the copy.
    pub fn copy(&self, repo: &str, wait: chrono::Duration) -> Copy {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        Copy {
            dir: self.dir.join(format!("{repo}.git")),
            lock: locks.entry(repo.to_owned()).or_default().clone(),
            wait: wait.to_std().unwrap_or_default(),
        }
    }
}

/// GitHub's side of the copies.
pub struct Copies {
    shelf: Arc<Shelf>,
    figures: Arc<Live<Public>>,
    list: Arc<List>,
}

impl Copies {
    pub fn new(shelf: Arc<Shelf>, figures: Arc<Live<Public>>, list: Arc<List>) -> Self {
        Self {
            shelf,
            figures,
            list,
        }
    }

    fn copy(&self, repo: &str) -> Copy {
        // The client has checked the name.
        self.shelf.copy(repo, self.figures.now(&self.list).git_wait)
    }
}

#[async_trait]
impl Git for Copies {
    async fn fetch(&self, repo: &str, remote: &Remote) -> Result<String> {
        self.copy(repo).fetch_public(remote).await
    }

    async fn beyond(&self, repo: &str, of: &str, without: &str) -> Result<Vec<Extra>> {
        self.copy(repo).beyond(of, without).await
    }

    async fn join(
        &self,
        repo: &str,
        onto: &str,
        main: &str,
        by: &str,
        message: &str,
    ) -> Result<String> {
        self.copy(repo).join(onto, main, by, message).await
    }

    async fn tree(&self, repo: &str, commit: &str) -> Result<String> {
        self.copy(repo).tree(commit).await
    }

    async fn change(
        &self,
        repo: &str,
        onto: &str,
        files: &[(&str, &str)],
        subject: &str,
    ) -> Result<String> {
        self.copy(repo).change(onto, files, subject).await
    }

    async fn push(
        &self,
        repo: &str,
        remote: &Remote,
        name: &str,
        commit: &str,
        from: Option<&str>,
    ) -> Result<()> {
        self.copy(repo).push(remote, name, commit, from).await
    }
}

/// A writer's hold on a copy, which what it started can share.
type Alone = Arc<OwnedRwLockWriteGuard<()>>;

/// One copy. Each of its functions takes the lock once, and calls no other that does.
pub struct Copy {
    dir: PathBuf,
    /// A writer has it alone.
    lock: Arc<RwLock<()>>,
    /// How long one command may take.
    wait: Duration,
}

impl Copy {
    /// Bring the copy up to the forge: its `main` and its tags.
    pub async fn fetch(&self, remote: &Remote) -> Result<Seen> {
        let alone = self.alone().await;
        let tags = format!("+refs/tags/*:{TAGS}*");
        let main = self.bring(&alone, remote, MAIN, &[&tags]).await?;
        let format = format!("--format=%(refname:lstrip={})", TAGS.matches('/').count());
        let list = ["for-each-ref", &format, TAGS];
        let tags = self.checked(&list, None, None).await?;
        let tags = tags.lines().map(str::to_owned).collect();
        Ok(Seen { main, tags })
    }

    /// Bring GitHub's `main` into the copy, and nothing of the forge's with it.
    pub async fn fetch_public(&self, remote: &Remote) -> Result<String> {
        let alone = self.alone().await;
        self.bring(&alone, remote, PUBLIC, &[]).await
    }

    async fn alone(&self) -> Alone {
        Arc::new(self.lock.clone().write_owned().await)
    }

    /// Take the copy away. That goes on where the caller is dropped, and nobody else has the copy
    /// before its end.
    async fn remove(&self, alone: &Alone) -> Result<()> {
        let (dir, alone) = (self.dir.clone(), alone.clone());
        let removed = tokio::task::spawn_blocking(move || {
            let _alone = alone;
            std::fs::remove_dir_all(dir)
        });
        removed.await?.context("the copy cannot be removed")
    }

    /// Bring the remote's `main` to the ref `main`, with `more`, and give its commit. A copy
    /// that is locked, as a stopped fetch leaves it, or damaged is made anew once, if the remote
    /// answers. After any other failure, and one that took too long, it stays: to
    /// fetch everything again would take longer still. A new copy has nothing of the other side:
    /// what needs both fails then, and is right after the next look.
    async fn bring(
        &self,
        alone: &Alone,
        remote: &Remote,
        main: &str,
        more: &[&str],
    ) -> Result<String> {
        if let Err(e) = self.try_fetch(remote, main, more).await {
            let hurt = match e.downcast_ref::<Failed>().map(|e| e.fault) {
                Some(Fault::Yes) => true,
                Some(Fault::Maybe) => self.is_damaged().await,
                Some(Fault::No) | None => false,
            };
            if !hurt {
                return Err(e);
            }
            tracing::warn!(why = %e, "the copy is made anew");
            let ask = ["ls-remote", "--heads", "--", &remote.url];
            // Beside the copy: in one that is damaged Git can fail before it asks.
            let beside = Self {
                dir: self.dir.parent().context("the copy has no place")?.into(),
                lock: Arc::default(),
                wait: self.wait,
            };
            beside.checked(&ask, Some(remote), None).await?;
            self.remove(alone).await?;
            self.try_fetch(remote, main, more).await?;
        }
        self.commit_at(main).await
    }

    /// Whether something that the copy's own refs need is missing or cannot be read. No remote has
    /// a part in this. One that takes too long, or ends for another reason, says nothing.
    async fn is_damaged(&self) -> bool {
        let walk = ["rev-list", "--objects", "--quiet", "--all"];
        let walked = self.checked(&walk, None, None).await;
        let failed = walked.as_ref().err().and_then(|e| e.downcast_ref());
        failed.is_some_and(|e: &Failed| e.fault != Fault::No)
    }

    /// The commit under a tag of the forge, as the last [`Self::fetch`] saw it. `None`: it has no
    /// such tag.
    pub async fn tag_at(&self, tag: &str) -> Result<Option<String>> {
        let _shared = self.lock.read().await;
        ensure!(is_plain_tag(tag), "not the name of a tag");
        let name = format!("{TAGS}{tag}");
        let list = ["for-each-ref", "--format=%(refname)", &name];
        let listed = self.checked(&list, None, None).await?;
        match listed.lines().any(|line| line == name) {
            true => Ok(Some(self.commit_at(&format!("{name}^{{commit}}")).await?)),
            false => Ok(None),
        }
    }

    async fn commit_at(&self, name: &str) -> Result<String> {
        let parse = ["rev-parse", "--verify", name];
        let at = self.checked(&parse, None, None).await?;
        let at = at.trim().to_owned();
        ensure!(is_head(&at), "git gave no commit");
        Ok(at)
    }

    async fn make(&self) -> Result<()> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .context("the copy cannot be made")?;
        let init = ["init", "--bare", "--quiet", "--template="];
        self.checked(&init, None, None).await.map(drop)
    }

    async fn try_fetch(&self, remote: &Remote, main: &str, more: &[&str]) -> Result<()> {
        self.make().await?;
        let main = format!("+refs/heads/{}:{main}", remote.main);
        // It takes away only what is gone under the refs that are named.
        let fetch = ["fetch", "--quiet", "--no-tags", "--prune", "--"];
        let fetch = [&fetch[..], &[&remote.url, &main], more].concat();
        self.checked(&fetch, Some(remote), None).await.map(drop)
    }

    /// The first-parent line up to `upto`, the oldest first.
    pub async fn line(&self, upto: &str) -> Result<Vec<Landing>> {
        let _shared = self.lock.read().await;
        ensure!(is_head(upto), "not a commit");
        let format = "--format=%H %T %P%x00%s";
        let log = ["log", "--first-parent", "--reverse", format, upto, "--"];
        let out = self.raw(&log, None, None).await?;
        ensure!(out.status.success(), "git log failed");
        // A subject need not be UTF-8.
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .map(|line| {
                let (ids, subject) = line.split_once('\0').unwrap_or_default();
                let mut ids = ids.split(' ').map(str::to_owned);
                let landing = Landing {
                    commit: ids.next().unwrap_or_default(),
                    tree: ids.next().unwrap_or_default(),
                    // The first parent is the landing before.
                    second: ids.nth(1),
                    subject: subject.to_owned(),
                };
                let whole = is_head(&landing.commit) && is_head(&landing.tree);
                whole.then_some(landing).context("git log gave no commit")
            })
            .collect()
    }

    /// The text of each `(commit, path)`. `None`: the commit has no such file. A commit that
    /// the copy lacks, as one made anew for GitHub does, is an error: the next look brings it.
    pub async fn texts(&self, files: &[(&str, &str)]) -> Result<Vec<Option<String>>> {
        let _shared = self.lock.read().await;
        let names: Vec<String> = files
            .iter()
            .map(|(at, path)| format!("{at}:{path}"))
            .collect();
        ensure!(
            files.iter().all(|(at, _)| is_head(at)) && !names.iter().any(|n| n.contains('\n')),
            "invalid Git object name"
        );
        if names.is_empty() {
            return Ok(Vec::new());
        }
        // Of a commit that is not there, `cat-file` says the same as of a file that is not.
        let commits: BTreeSet<_> = files.iter().map(|(at, _)| *at).collect();
        let asked: String = commits
            .iter()
            .map(|at| format!("{at}^{{commit}}\n"))
            .collect();
        let args = ["cat-file", "--batch-check=%(objectname)"];
        let held = self.checked(&args, None, Some(asked.as_bytes())).await?;
        ensure!(
            held.lines().eq(commits),
            "the copy lacks a commit that is to be read"
        );
        let asked: String = names.iter().map(|name| format!("{name}\n")).collect();
        let args = ["cat-file", "--batch=%(objecttype) %(objectsize)"];
        let out = self.raw(&args, None, Some(asked.as_bytes())).await?;
        ensure!(out.status.success(), "git cat-file failed");
        read_batch(&out.stdout, &names)
    }

    /// The submodules of a commit: v2's `gitlinks_of` and `read_gitmodules`
    /// (`crates/release/src/release_back/git.rs`).
    pub async fn pins(&self, commit: &str) -> Result<Vec<Pin>> {
        let _shared = self.lock.read().await;
        ensure!(is_head(commit), "not a commit");
        let tree = self
            .raw(&["ls-tree", "-r", "-z", commit], None, None)
            .await?;
        ensure!(tree.status.success(), "git ls-tree failed");
        let mut pins = Vec::new();
        for entry in tree.stdout.split(|b| *b == 0) {
            let Some(rest) = entry.strip_prefix(b"160000 commit ") else {
                continue;
            };
            let text = std::str::from_utf8(rest).ok();
            let (commit, path) = text
                .and_then(|text| text.split_once('\t'))
                .filter(|(commit, _)| is_head(commit))
                .ok_or_else(|| {
                    wrong_by(
                        "submodule",
                        None,
                        "the cut has a submodule that cannot be read",
                    )
                })?;
            pins.push(Pin {
                path: path.to_owned(),
                commit: commit.to_owned(),
                url: None,
            });
        }
        if pins.is_empty() {
            return Ok(pins);
        }
        let blob = format!("{commit}:.gitmodules");
        let get = ["config", "--blob", &blob, "--null", "--get-regexp"];
        let get = [&get[..], &[r"^submodule\..*\.(path|url)$"]].concat();
        let out = self.raw(&get, None, None).await?;
        let text = std::str::from_utf8(&out.stdout).ok();
        let text = text.filter(|_| out.status.success()).ok_or_else(|| {
            wrong_by(
                "submodule",
                None,
                "the cut has submodules and no .gitmodules that can be read",
            )
        })?;
        let mut modules = std::collections::BTreeMap::<&str, [Option<&str>; 2]>::new();
        for (key, value) in text.split('\0').filter_map(|kv| kv.split_once('\n')) {
            let Some((name, field)) = key.rsplit_once('.') else {
                continue;
            };
            modules.entry(name).or_default()[usize::from(field == "url")] = Some(value);
        }
        for pin in &mut pins {
            let module = modules.values().find(|m| m[0] == Some(&pin.path));
            pin.url = module.and_then(|m| m[1]).map(str::to_owned);
        }
        Ok(pins)
    }

    /// The commits that `of` holds and `without` does not, the oldest first.
    pub async fn beyond(&self, of: &str, without: &str) -> Result<Vec<Extra>> {
        let _shared = self.lock.read().await;
        ensure!(is_head(of) && is_head(without), "not a commit");
        let not = format!("^{without}");
        let format = "--format=%H %T %ct %P";
        let log = ["log", "--topo-order", "--reverse", format, of, &not, "--"];
        let log = self.checked(&log, None, None).await?;
        let (mut all, mut second) = (Vec::new(), String::new());
        for row in log.lines() {
            let words: Vec<_> = row.split(' ').collect();
            let [commit, tree, at, parents @ ..] = &words[..] else {
                bail!("git log gave no commit")
            };
            let at = at.parse().ok().and_then(|at| Time::from_timestamp(at, 0));
            if let Some(parent) = parents.get(1) {
                second += &format!("{parent}^{{tree}}\n");
            }
            all.push(Extra {
                commit: (*commit).to_owned(),
                tree: (*tree).to_owned(),
                at: at.context("git log gave no time")?,
                second: parents.get(1).map(|p| ((*p).to_owned(), String::new())),
            });
        }
        if second.is_empty() {
            return Ok(all);
        }
        let ask = ["cat-file", "--batch-check=%(objectname)"];
        let trees = self.checked(&ask, None, Some(second.as_bytes())).await?;
        let mut trees = trees.lines();
        for (_, tree) in all.iter_mut().filter_map(|extra| extra.second.as_mut()) {
            let held = trees.next().filter(|tree| is_head(tree));
            *tree = held.context("git gave no tree for a parent")?.to_owned();
        }
        Ok(all)
    }

    pub async fn tree(&self, commit: &str) -> Result<String> {
        let _shared = self.lock.read().await;
        ensure!(is_head(commit), "not a commit");
        self.commit_at(&format!("{commit}^{{tree}}")).await
    }

    /// A commit on top of `onto` that has these files.
    pub async fn change(
        &self,
        onto: &str,
        files: &[(&str, &str)],
        subject: &str,
    ) -> Result<String> {
        let _alone = self.lock.write().await;
        let plain = |path: &str| !path.is_empty() && !path.contains(['\n', '"']);
        ensure!(
            files.iter().all(|(path, _)| plain(path)),
            "not the path of a file"
        );
        let file = |(path, text): &(&str, &str)| format!("M 100644 inline {path}\n{}", data(text));
        let files: String = files.iter().map(file).collect();
        self.make_commit(onto, None, PROVER, subject, &files).await
    }

    /// A commit with the parents `onto` and `main` and the tree of `main`: it brings a
    /// `main` at `onto` up to `main`, and both histories stay. `by`: `NAME <ADDRESS>`.
    pub async fn join(&self, onto: &str, main: &str, by: &str, message: &str) -> Result<String> {
        let _alone = self.lock.write().await;
        ensure!(is_head(main), "not a commit");
        let tree = self.commit_at(&format!("{main}^{{tree}}")).await?;
        // The whole tree: an empty path is its root.
        let whole = format!("M 040000 {tree} \"\"\n");
        self.make_commit(onto, Some(main), by, message, &whole)
            .await
    }

    /// Write a commit without a work tree.
    async fn make_commit(
        &self,
        onto: &str,
        merged: Option<&str>,
        by: &str,
        message: &str,
        files: &str,
    ) -> Result<String> {
        ensure!(is_head(onto), "not a commit");
        ensure!(is_person(by), "not NAME <ADDRESS>");
        let merged = merged.map_or_else(String::new, |main| format!("merge {main}\n"));
        let import = format!(
            "commit {CHANGE}\ncommitter {by} now\n{}from {onto}\n{merged}{files}done\n",
            data(message)
        );
        let args = [
            "fast-import",
            "--quiet",
            "--force",
            "--done",
            "--date-format=now",
        ];
        self.checked(&args, None, Some(import.as_bytes())).await?;
        self.commit_at(CHANGE).await
    }

    /// v2's `push` and `update_branch_if` (`crates/forge/src/forge/github/git.rs`): the
    /// server refuses unless the ref is where `from` says. That option alone would also let
    /// a branch be moved back, so it has to be behind `commit` first.
    pub async fn push(
        &self,
        remote: &Remote,
        name: &str,
        commit: &str,
        from: Option<&str>,
    ) -> Result<()> {
        // It changes nothing here, but the copy must stay while it runs.
        let _shared = self.lock.read().await;
        ensure!(is_head(commit) && from.is_none_or(is_head), "not a commit");
        if let Some(from) = from {
            let behind = ["merge-base", "--is-ancestor", from, commit];
            let behind = self.raw(&behind, None, None).await?;
            ensure!(
                behind.status.success(),
                "the new commit does not follow the one that is there"
            );
        }
        let lease = format!("--force-with-lease={name}:{}", from.unwrap_or_default());
        let what = format!("{commit}:{name}");
        let push = ["push", "--porcelain", &lease, "--", &remote.url, &what];
        let out = self.raw(&push, Some(remote), None).await?;
        if out.status.success() {
            return Ok(());
        }
        // Of its output only the line of the ref: another one has the address.
        let said = String::from_utf8_lossy(&out.stdout);
        let why = said.lines().find_map(|line| {
            let line = line.strip_prefix("!\t")?;
            line.split_once('\t').map(|(_, why)| why)
        });
        Err(Refused(line(why.unwrap_or("no reason was given"))).into())
    }

    async fn checked(
        &self,
        args: &[&str],
        remote: Option<&Remote>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let out = self.raw(args, remote, stdin).await?;
        if !out.status.success() {
            return Err(Failed::new(args[0], &out.stderr, &self.dir, remote).into());
        }
        String::from_utf8(out.stdout).map_err(|_| anyhow!("git produced non-UTF-8 output"))
    }

    async fn raw(
        &self,
        args: &[&str],
        remote: Option<&Remote>,
        stdin: Option<&[u8]>,
    ) -> Result<Output> {
        let name = args[0];
        let mut cmd = command(&self.dir, remote)?;
        cmd.args(args).stdin(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("could not run git {name}: {}", e.kind()))?;
        let mut pipe = child.stdin.take().expect("stdin configured as piped");
        let input = stdin.unwrap_or_default();
        let write = async move {
            // One that ends before it has read all says so by its status.
            let _ = pipe.write_all(input).await;
        };
        let run = async { tokio::join!(write, child.wait_with_output()).1 };
        // Dropped by the time-out, the child is killed.
        tokio::time::timeout(self.wait, run)
            .await
            .map_err(|_| anyhow!("git {name} timed out"))?
            .map_err(|e| anyhow!("git {name} failed: {}", e.kind()))
    }
}

/// Whether it is a tag of plain characters, which no command takes for a pattern.
pub fn is_plain_tag(tag: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-+".contains(&b);
    !tag.is_empty() && !tag.starts_with(['.', '-']) && tag.bytes().all(plain)
}

/// A text for `fast-import`, by its length.
fn data(text: &str) -> String {
    format!("data {}\n{text}\n", text.len())
}

/// Whether Git can write it as who made a commit: `NAME <ADDRESS>` on one line.
pub fn is_person(by: &str) -> bool {
    let parts = by.strip_suffix('>').and_then(|by| by.split_once(" <"));
    let plain = |part: &str| {
        !part.is_empty()
            && part.trim() == part
            && !part.contains(|c: char| c.is_control() || matches!(c, '<' | '>'))
    };
    parts.is_some_and(|(name, address)| {
        plain(name) && plain(address) && !address.contains(char::is_whitespace)
    })
}

fn command(dir: &Path, remote: Option<&Remote>) -> Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(dir).arg("--git-dir=.");
    for setting in [
        "core.hooksPath=/dev/null",
        "core.attributesFile=/dev/null",
        "credential.helper=",
        "gc.autoDetach=false",
        "maintenance.autoDetach=false",
    ] {
        cmd.args(["-c", setting]);
    }
    for name in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_ATTR_SOURCE",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        // A trace can go to a file, and hold the credential.
        "GIT_TRACE",
        "GIT_TRACE_CURL",
        "GIT_TRACE_PACKET",
        "GIT_TRACE_REDACT",
        "GIT_TRACE2",
        "GIT_TRACE2_EVENT",
        "GIT_TRACE2_PERF",
        "GIT_CURL_VERBOSE",
    ] {
        cmd.env_remove(name);
    }
    cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
        // Its errors are read, so they are in the words that are looked for.
        .env("LC_ALL", "C")
        .env_remove("LANGUAGE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(remote) = remote
        && let Some(authorization) = &remote.authorization
    {
        let url = url::Url::parse(&remote.url).map_err(|_| anyhow!("invalid forge address"))?;
        let origin = url.origin().ascii_serialization();
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "a credential goes over HTTP only"
        );
        // A redirect would take the header along.
        cmd.args(["-c", "http.followRedirects=false"])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader"))
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: {authorization}"),
            );
    }
    Ok(cmd)
}

/// The answer of `cat-file --batch` with a type and a size in each header. A file that is
/// no UTF-8 is read as far as it can be: no version or name is in the rest.
fn read_batch(out: &[u8], names: &[String]) -> Result<Vec<Option<String>>> {
    let bad = || anyhow!("incomplete Git objects");
    let mut rest = out;
    let mut texts = Vec::new();
    for name in names {
        let end = rest.iter().position(|b| *b == b'\n').ok_or_else(bad)?;
        let (header, tail) = (&rest[..end], &rest[end + 1..]);
        if header.strip_prefix(name.as_bytes()) == Some(b" missing") {
            texts.push(None);
            rest = tail;
            continue;
        }
        let header = std::str::from_utf8(header).map_err(|_| bad())?;
        let (kind, size) = header.split_once(' ').ok_or_else(bad)?;
        let size = size.parse().map_err(|_| bad())?;
        let (text, tail) = tail.split_at_checked(size).ok_or_else(bad)?;
        rest = tail.strip_prefix(b"\n").ok_or_else(bad)?;
        // A directory is no file.
        let text = String::from_utf8_lossy(text).into_owned();
        texts.push((kind == "blob").then_some(text));
    }
    ensure!(rest.is_empty(), "unexpected Git objects");
    Ok(texts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    #[test]
    fn who_makes_a_commit_is_one_name_and_one_address() {
        assert!(is_person(PROVER) && is_person("A <a@b>"));
        for bad in [
            "",
            "A",
            "<a@b>",
            " <a@b>",
            "A <>",
            "A <a b>",
            "A <a@b> ",
            "A\nB <a@b>",
            "A <a@b>\nfrom x>",
            "A <b> <a@b>",
        ] {
            assert!(!is_person(bad), "{bad:?}");
        }
    }

    /// As Git writes them, 2.53 and some before it.
    #[test]
    fn an_error_says_its_cause_and_no_address_or_credential() {
        let remote = Remote {
            url: "https://forge.example:3000/some/hgraph.git".into(),
            authorization: Some("token not-a-real-one".into()),
            main: "main".into(),
        };
        let dir = Path::new("/srv/copies/hgraph.git");
        let said = |text: &str| {
            let e = Failed::new("fetch", text.as_bytes(), dir, Some(&remote));
            (e.to_string(), e.fault)
        };
        for (text, shown, fault) in [
            (
                "fatal: unable to access 'https://forge.example:3000/some/hgraph.git/': Could not \
                 resolve host: forge.example\n",
                "unable to access '[address]': Could not resolve host: [address]",
                Fault::No,
            ),
            (
                "remote: Unauthorized, a bad object\nfatal: Authentication failed for \
                 'https://forge.example:3000/some/hgraph.git/'\n",
                "Authentication failed for '[address]'",
                Fault::No,
            ),
            (
                "fatal: write error: No space left on device\nfatal: fetch-pack: invalid \
                 index-pack output\n",
                "write error: No space left on device; fetch-pack: invalid index-pack output",
                Fault::No,
            ),
            (
                "error: cannot lock ref 'refs/forge/main': Unable to create \
                 '/srv/copies/hgraph.git/refs/forge/main.lock': File exists.\n\nAnother git \
                 process seems to be running in this repository.\n",
                "cannot lock ref 'refs/forge/main': Unable to create \
                 '[copy]/refs/forge/main.lock': File exists.",
                Fault::Yes,
            ),
            (
                "error: fetching ref refs/forge/main failed: reference already exists\n",
                "fetching ref refs/forge/main failed: reference already exists",
                Fault::Yes,
            ),
            (
                "fatal: bad object refs/forge/main\nerror: \
                 https://forge.example:3000/some/hgraph.git did not send all necessary objects\n",
                "bad object refs/forge/main; [address] did not send all necessary objects",
                Fault::Yes,
            ),
            (
                "error: unable to create file x.lock: No space left on device\nerror: cannot \
                 lock ref 'refs/forge/main'\n",
                "unable to create file x.lock: No space left on device; cannot lock ref \
                 'refs/forge/main'",
                Fault::No,
            ),
            (
                "error: refs/forge/main does not point to a valid object!\n",
                "refs/forge/main does not point to a valid object!",
                Fault::Yes,
            ),
            // By these words alone it can be the remote that lacks something.
            (
                "error: https://forge.example:3000/some/hgraph.git did not send all necessary \
                 objects\n",
                "[address] did not send all necessary objects",
                Fault::Maybe,
            ),
            (
                "fatal: pack is corrupt (SHA1 mismatch)\nfatal: fetch-pack: invalid index-pack \
                 output\n",
                "pack is corrupt (SHA1 mismatch); fetch-pack: invalid index-pack output",
                Fault::Maybe,
            ),
            ("it said not-a-real-one\n", "it said [redacted]", Fault::No),
        ] {
            assert_eq!(said(text), (format!("git fetch failed: {shown}"), fault));
        }
        assert_eq!(said(""), ("git fetch failed".into(), Fault::No));
        let long = said(&format!("fatal: {}", "a b ".repeat(500))).0;
        assert_eq!(long.len(), "git fetch failed: ".len() + MOST);
    }

    #[test]
    fn a_copy_has_one_writer_and_another_copy_does_not_wait_for_it() {
        let wait = chrono::Duration::minutes(1);
        let shelf = Shelf::new("none".into());
        let (one, same) = (shelf.copy("a", wait), shelf.copy("a", wait));
        let reads = one.lock.try_read().unwrap();
        assert!(same.lock.try_read().is_ok() && same.lock.try_write().is_err());
        drop(reads);
        let _writes = one.lock.try_write().unwrap();
        assert!(same.lock.try_read().is_err());
        assert!(shelf.copy("b", wait).lock.try_write().is_ok());
    }

    #[tokio::test]
    async fn a_copy_that_is_taken_away_is_nobodys_until_it_is_gone() {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("release-copy").unwrap();
        let shelf = Shelf::new(dir.path().into());
        let copy = shelf.copy("a", chrono::Duration::minutes(1));
        for i in 0..50 {
            std::fs::create_dir_all(copy.dir.join(format!("refs/{i}"))).unwrap();
        }
        let alone = copy.alone().await;
        // It is dropped once the removal has begun.
        drop(copy.remove(&alone).now_or_never());
        drop(alone);
        let _next = copy.lock.read().await;
        assert!(!copy.dir.exists());
    }

    #[test]
    fn a_batch_has_one_whole_text_for_each_name() {
        let names = [
            "a:x".to_owned(),
            "a:gone".into(),
            "a:y".into(),
            "a:d".into(),
        ];
        let whole = b"blob 4\nb\n\nc\na:gone missing\nblob 0\n\ntree 2\n\xff\n\n";
        let texts = read_batch(whole, &names).unwrap();
        assert_eq!(
            texts,
            [Some("b\n\nc".into()), None, Some(String::new()), None]
        );
        for bad in [
            &b""[..],
            b"blob 4\nb\n\nc\na:gone missing\n",
            b"blob 9\nb\n\nc\na:gone missing\nblob 0\n\n",
            b"blob 4\nb\n\nc\na:gone missing\nblob 0\n\nmore",
        ] {
            assert!(read_batch(bad, &names).is_err());
        }
        assert!(read_batch(b"a:x missing\nmore", &names[..1]).is_err());
    }
}
