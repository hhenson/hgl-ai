//! The unit's own bare copy of one repository. The commands and their
//! environment are v3's lander's (`units/lander/src/git.rs`, from v2's
//! `crates/forge/src/forge/git.rs`): no ambient configuration, no hooks, and a credential
//! only in the environment of the one command that needs it. Here the copy stays between
//! two runs. A push goes to GitHub alone ([`Git`]), and moves nothing but what it names,
//! from where it was seen.

use std::{
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use async_trait::async_trait;
use hgl_ai_kit::hub::is_head;
use tokio::io::AsyncWriteExt as _;

use crate::{
    figures::Live,
    github::figures::Public,
    list::List,
    redact::line,
    sources::{Landing, Pin, Seen, wrong},
};

const MAIN: &str = "refs/forge/main";
const TAGS: &str = "refs/forge/tags/";
/// Where [`Copy::change`] keeps its commit.
const CHANGE: &str = "refs/release/change";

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
    /// Bring the copy of a repository up to the remote.
    async fn fetch(&self, repo: &str, remote: &Remote) -> Result<Seen>;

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

/// The copies of one directory.
pub struct Copies {
    dir: PathBuf,
    figures: Arc<Live<Public>>,
    list: Arc<List>,
}

impl Copies {
    pub fn new(dir: PathBuf, figures: Arc<Live<Public>>, list: Arc<List>) -> Self {
        Self { dir, figures, list }
    }

    fn copy(&self, repo: &str) -> Copy {
        let wait = self.figures.now(&self.list).git_wait;
        // The client has checked the name: it is one part of a path.
        let dir = self.dir.join(format!("{repo}.git"));
        Copy::at(dir, wait.to_std().unwrap_or_default())
    }
}

#[async_trait]
impl Git for Copies {
    async fn fetch(&self, repo: &str, remote: &Remote) -> Result<Seen> {
        self.copy(repo).fetch(remote).await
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

pub struct Copy {
    dir: PathBuf,
    /// How long one command may take.
    wait: Duration,
}

impl Copy {
    pub fn at(dir: PathBuf, wait: Duration) -> Self {
        Self { dir, wait }
    }

    /// Bring the copy up to the remote. One that cannot take what the remote has, such as
    /// one that a stopped fetch left locked, is made anew once; one whose remote does not
    /// answer stays.
    pub async fn fetch(&self, remote: &Remote) -> Result<Seen> {
        if self.try_fetch(remote).await.is_err() {
            self.make().await?;
            let ask = ["ls-remote", "--heads", "--", &remote.url];
            self.checked(&ask, Some(remote), None).await?;
            tokio::fs::remove_dir_all(&self.dir)
                .await
                .context("the copy cannot be removed")?;
            self.try_fetch(remote).await?;
        }
        let main = self.checked(&["rev-parse", "--verify", MAIN], None, None);
        let main = main.await?.trim().to_owned();
        ensure!(is_head(&main), "git gave no commit for main");
        let format = format!("--format=%(refname:lstrip={})", TAGS.matches('/').count());
        let list = ["for-each-ref", &format, TAGS];
        let tags = self.checked(&list, None, None).await?;
        let tags = tags.lines().map(str::to_owned).collect();
        Ok(Seen { main, tags })
    }

    async fn make(&self) -> Result<()> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .context("the copy cannot be made")?;
        let init = ["init", "--bare", "--quiet", "--template="];
        self.checked(&init, None, None).await.map(drop)
    }

    async fn try_fetch(&self, remote: &Remote) -> Result<()> {
        self.make().await?;
        let main = format!("+refs/heads/{}:{MAIN}", remote.main);
        let tags = format!("+refs/tags/*:{TAGS}*");
        let fetch = [
            "fetch",
            "--quiet",
            "--no-tags",
            "--prune",
            "--",
            &remote.url,
            &main,
            &tags,
        ];
        self.checked(&fetch, Some(remote), None).await.map(drop)
    }

    /// The first-parent line up to `upto`, the oldest first.
    pub async fn line(&self, upto: &str) -> Result<Vec<Landing>> {
        ensure!(is_head(upto), "not a commit");
        let format = "--format=%H %T %s";
        let log = ["log", "--first-parent", "--reverse", format, upto, "--"];
        let out = self.raw(&log, None, None).await?;
        ensure!(out.status.success(), "git log failed");
        // A subject need not be UTF-8.
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .map(|line| {
                let mut parts = line.splitn(3, ' ');
                let mut next = || parts.next().unwrap_or_default().to_owned();
                let landing = Landing {
                    commit: next(),
                    tree: next(),
                    subject: next(),
                };
                let whole = is_head(&landing.commit) && is_head(&landing.tree);
                whole.then_some(landing).context("git log gave no commit")
            })
            .collect()
    }

    /// The text of each `(commit, path)`. `None`: there is no such file.
    pub async fn texts(&self, files: &[(&str, &str)]) -> Result<Vec<Option<String>>> {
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
        let asked: String = names.iter().map(|name| format!("{name}\n")).collect();
        let args = ["cat-file", "--batch=%(objecttype) %(objectsize)"];
        let out = self.raw(&args, None, Some(asked.as_bytes())).await?;
        ensure!(out.status.success(), "git cat-file failed");
        read_batch(&out.stdout, &names)
    }

    /// The submodules of a commit: v2's `gitlinks_of` and `read_gitmodules`
    /// (`crates/release/src/release_back/git.rs`).
    pub async fn pins(&self, commit: &str) -> Result<Vec<Pin>> {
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
                .ok_or_else(|| wrong("the cut has a submodule that cannot be read"))?;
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
        let text = text
            .filter(|_| out.status.success())
            .ok_or_else(|| wrong("the cut has submodules and no .gitmodules that can be read"))?;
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

    /// A commit on top of `onto` that has these files. It is written without a work tree.
    pub async fn change(
        &self,
        onto: &str,
        files: &[(&str, &str)],
        subject: &str,
    ) -> Result<String> {
        ensure!(is_head(onto), "not a commit");
        let plain = |path: &str| !path.is_empty() && !path.contains(['\n', '"']);
        ensure!(
            files.iter().all(|(path, _)| plain(path)),
            "not the path of a file"
        );
        let data = |text: &str| format!("data {}\n{text}\n", text.len());
        let mut import = format!(
            "commit {CHANGE}\ncommitter hgl-ai release <release@example.invalid> now\n{}from {onto}\n",
            data(subject)
        );
        for (path, text) in files {
            import += &format!("M 100644 inline {path}\n{}", data(text));
        }
        let args = [
            "fast-import",
            "--quiet",
            "--force",
            "--done",
            "--date-format=now",
        ];
        let import = format!("{import}done\n");
        self.checked(&args, None, Some(import.as_bytes())).await?;
        let made = ["rev-parse", "--verify", CHANGE];
        let made = self.checked(&made, None, None).await?.trim().to_owned();
        ensure!(is_head(&made), "git gave no commit");
        Ok(made)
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
        let why = line(why.unwrap_or("no reason was given"));
        Err(anyhow!("git push failed: {why}"))
    }

    async fn checked(
        &self,
        args: &[&str],
        remote: Option<&Remote>,
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let out = self.raw(args, remote, stdin).await?;
        // Its error output can name the address, so it is left out.
        ensure!(out.status.success(), "git {} failed", args[0]);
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
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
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
