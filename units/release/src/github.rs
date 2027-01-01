//! GitHub, where releases are published: the only module that speaks to it. Whatever is
//! done there is a [`Step`] on one repository of the list, with a token of its own that has
//! the rights of that step and no others ([`Client::step`]). It is in memory only: in a
//! header of a request, or in the environment of the one Git command that needs it.
//!
//! A write reads first what is there. What is right stays and counts as done, what is
//! missing is made once and read back, and what is wrong is refused: nothing is moved or
//! forced. So a step that was stopped anywhere can be done again.

pub mod app;
pub mod figures;
pub(crate) mod hosted;
pub mod http;
pub mod intake;
pub mod outcome;
pub mod proof;
pub mod sync;

use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use hgl_ai_kit::{
    Clock, Time,
    hub::{is_head, is_repo},
    way::Check,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use self::{
    app::{Installed, Rights, Token},
    figures::Public,
    http::{Method, Reply, Request, Transport},
};
use crate::{
    figures::{Kept as _, Live},
    git::{Git, Remote},
    list::{Entry, From, List},
    published::{IndexFile, Indexed, Page, Sum},
    redact::line,
    sources::{Answered, Github, Opened, Publisher, Tagged, Unanswered, WorkflowRun, wrong},
    tap::{Changed, Checked, Pull},
};

/// What a token is for. The rights are those that GitHub's documentation names for the
/// calls of the step; [`proof`] tries each of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Read refs, commits and releases.
    Read,
    /// Bring `main` up to the forge's. A commit can change a workflow, which needs a right
    /// of its own.
    Sync,
    /// Make the branch of a rehearsal.
    Branch,
    /// Put the tag of a release on its commit, which can hold a changed workflow too.
    Tag,
    /// Make the release page of a tag.
    Page,
    /// Start a workflow, or its failed jobs again.
    Start,
    /// Look at workflows and checks.
    Watch,
    /// Merge the pull request of the tap.
    Tap,
    /// Write to issues.
    Issue,
    /// Read what the public has open: GitHub gives issues and pull requests in one list.
    Intake,
}

impl Step {
    pub const ALL: [Self; 10] = [
        Self::Read,
        Self::Sync,
        Self::Branch,
        Self::Tag,
        Self::Page,
        Self::Start,
        Self::Watch,
        Self::Tap,
        Self::Issue,
        Self::Intake,
    ];

    pub fn word(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Sync => "sync",
            Self::Branch => "branch",
            Self::Tag => "tag",
            Self::Page => "page",
            Self::Start => "start",
            Self::Watch => "watch",
            Self::Tap => "tap",
            Self::Issue => "issue",
            Self::Intake => "intake",
        }
    }

    pub fn rights(self) -> Rights {
        let rights: &[(&str, &str)] = match self {
            Self::Read => &[("contents", "read")],
            Self::Sync | Self::Branch | Self::Tag => {
                &[("contents", "write"), ("workflows", "write")]
            }
            Self::Page => &[("contents", "write")],
            Self::Start => &[("actions", "write")],
            Self::Watch => &[("actions", "read"), ("checks", "read")],
            Self::Tap => &[
                ("checks", "read"),
                ("contents", "write"),
                // Merging it is a write to the contents.
                ("pull_requests", "read"),
            ],
            Self::Issue => &[("issues", "write")],
            Self::Intake => &[("issues", "read"), ("pull_requests", "read")],
        };
        owned(rights)
    }
}

fn owned(rights: &[(&str, &str)]) -> Rights {
    let owned = |(name, may): &(&str, &str)| ((*name).into(), (*may).into());
    rights.iter().map(owned).collect()
}

/// What a session's token is asked for: that of a step, or one of [`proof`]'s own.
struct Grant {
    word: &'static str,
    rights: Rights,
}

impl Grant {
    fn of(step: Step) -> Self {
        Self {
            word: step.word(),
            rights: step.rights(),
        }
    }
}

/// Where the client may go.
enum Reach {
    List,
    /// One repository that the list does not have, for [`proof`].
    Scratch(String),
}

/// Whether the list gives the repository this step.
fn listed(list: &List, repo: &str, step: Step) -> bool {
    let released = list.release(repo).is_some();
    // What changes on GitHub first is the tap.
    let tap = list.synced(repo).is_some_and(|s| s.from == From::Github);
    match step {
        Step::Read => released || list.synced(repo).is_some(),
        Step::Sync | Step::Issue | Step::Intake => list.to_github(repo),
        Step::Branch | Step::Tag | Step::Page | Step::Start => released,
        Step::Watch => released || tap,
        Step::Tap => tap,
    }
}

/// What a write found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Put {
    /// It was there and right.
    Was,
    Made,
}

fn first() -> u64 {
    1
}

/// One run of a workflow.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    #[serde(default = "first")]
    pub run_attempt: u64,
    #[serde(default)]
    pub name: Option<String>,
    /// The workflow's file, from the root of the repository. `@` and a ref can follow.
    pub path: String,
    pub event: String,
    /// The branch, or the tag that was pushed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub created_at: Option<Time>,
}

/// Whether it is sure that a branch, which is not there now, was not there when a run was made: by
/// all that GitHub has recorded of it from then on. It can only be gone if something ended it since.
/// So with nothing on record it was not there, and else only if the first that came after was its
/// creation. Times are of whole seconds, so nothing is read from the order within one, or from the
/// run's own.
fn had_no_branch(since: &[(Time, String)], made: Time) -> bool {
    let Some(first) = since.iter().map(|(at, _)| *at).min() else {
        return true;
    };
    let mut firsts = since.iter().filter(|(at, _)| *at == first);
    first != made && firsts.all(|(_, kind)| kind == "branch_creation")
}

impl Run {
    /// Whether it is of the workflow in this file of `.github/workflows/`.
    fn is_of(&self, file: &str) -> bool {
        let path = self.path.split('@').next().unwrap_or_default();
        path.strip_prefix(".github/workflows/") == Some(file)
    }

    /// Whether it is of the tag, as far as it says so itself. `None`: it could be of a branch
    /// with the same name as well.
    fn is_of_tag(&self, tag: &str) -> Option<bool> {
        match self.path.split_once('@') {
            Some((_, from)) if from == format!("refs/tags/{tag}") => Some(true),
            Some((_, from)) if from != tag && from != self.head_sha => Some(false),
            // Only a tag has a release page.
            _ => (self.event == "release").then_some(true),
        }
    }

    /// As the runs of a release read it.
    fn shown(self) -> WorkflowRun {
        WorkflowRun {
            id: self.id,
            attempt: self.run_attempt,
            url: line(&self.html_url),
            over: match self.over() {
                Ok(false) => None,
                Ok(true) => Some(Ok(())),
                Err(why) => Some(Err(why.to_string())),
            },
        }
    }

    /// Whether it is over, and with success. One that failed is an error with its address.
    pub fn over(&self) -> Result<bool> {
        if self.status != "completed" {
            return Ok(false);
        }
        let ending = self.conclusion.as_deref().unwrap_or("no conclusion");
        ensure!(
            ending == "success",
            "the workflow {} ended with {}: {}",
            line(self.name.as_deref().unwrap_or(&self.path)),
            line(ending),
            line(&self.html_url)
        );
        Ok(true)
    }
}

pub struct Client {
    figures: Arc<Live<Public>>,
    list: Arc<List>,
    reach: Reach,
    http: Arc<dyn Transport>,
    git: Arc<dyn Git>,
    clock: Arc<dyn Clock>,
}

/// One step on one repository.
pub struct Session<'a> {
    client: &'a Client,
    /// Those of the step's start.
    figures: Public,
    api: String,
    owner: String,
    repo: String,
    grant: Grant,
    /// Replaced before it ends: a step can last longer than a token.
    token: Mutex<Token>,
}

impl Client {
    pub fn new(
        figures: Arc<Live<Public>>,
        list: Arc<List>,
        http: Arc<dyn Transport>,
        git: Arc<dyn Git>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            figures,
            list,
            reach: Reach::List,
            http,
            git,
            clock,
        }
    }

    /// For one scratch repository in place of the list's.
    pub fn on_scratch(mut self, repo: &str) -> Result<Self> {
        ensure!(is_repo(repo), "REPO is not a repository name");
        let list = &self.list;
        ensure!(
            list.release(repo).is_none() && list.synced(repo).is_none(),
            "{repo} is in the release list: the proof changes its repository and takes no real one"
        );
        ensure!(
            repo.to_ascii_lowercase().contains("scratch"),
            "the proof changes its repository: it takes one with `scratch` in its name"
        );
        self.reach = Reach::Scratch(repo.to_owned());
        Ok(self)
    }

    fn now(&self) -> Time {
        self.clock.now()
    }

    /// Begin a step: a token for it, for this repository alone.
    pub async fn step(&self, repo: &str, step: Step) -> Result<Session<'_>> {
        let may = match &self.reach {
            Reach::List => listed(&self.list, repo, step),
            Reach::Scratch(scratch) => scratch == repo,
        };
        ensure!(
            may,
            "the release list does not give {repo} the step {}",
            step.word()
        );
        self.open(repo, Grant::of(step)).await
    }

    /// A token of the proof's own, which no step has: for the scratch repository alone.
    async fn apart(
        &self,
        repo: &str,
        word: &'static str,
        rights: &[(&str, &str)],
    ) -> Result<Session<'_>> {
        ensure!(
            matches!(&self.reach, Reach::Scratch(scratch) if scratch == repo),
            "only the proof has a token for {word}, on its scratch repository"
        );
        let rights = owned(rights);
        self.open(repo, Grant { word, rights }).await
    }

    async fn open(&self, repo: &str, grant: Grant) -> Result<Session<'_>> {
        let figures = self.figures.now(&self.list);
        let (api, owner) = place(&figures)?;
        let token = self.mint(&figures, &api, &owner, repo, &grant).await?;
        Ok(Session {
            client: self,
            figures,
            api,
            owner,
            repo: repo.to_owned(),
            grant,
            token: Mutex::new(token),
        })
    }

    /// The App as it is installed at the repository.
    pub async fn installed(&self, repo: &str) -> Result<Installed> {
        let figures = self.figures.now(&self.list);
        let (api, owner) = place(&figures)?;
        self.installed_at(&figures, &api, &owner, repo).await
    }

    async fn installed_at(
        &self,
        figures: &Public,
        api: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Installed> {
        let url = address(api, &["repos", owner, repo, "installation"], &[])?;
        let reply = self.as_app(figures, Method::GET, &url, None).await?;
        let installed: Installed = match reply.status {
            200 => serde_json::from_str(&reply.body)
                .map_err(|_| anyhow!("GitHub's answer is no installation"))?,
            404 => {
                let why = format!("the release App is not installed on {repo}");
                return Err(answered(&reply, why));
            }
            _ => {
                let why = said(&reply, figures, "the App's installation");
                return Err(answered(&reply, why));
            }
        };
        ensure!(
            installed.suspended_at.is_none(),
            "the release App is suspended at GitHub"
        );
        Ok(installed)
    }

    async fn mint(
        &self,
        figures: &Public,
        api: &str,
        owner: &str,
        repo: &str,
        grant: &Grant,
    ) -> Result<Token> {
        let installed = self.installed_at(figures, api, owner, repo).await?;
        let Grant { word, rights } = grant;
        let id = installed.id.to_string();
        let url = address(api, &["app", "installations", &id, "access_tokens"], &[])?;
        let wanted = app::wanted(repo, rights);
        let reply = self
            .as_app(figures, Method::POST, &url, Some(&wanted))
            .await?;
        let what = format!("a token for {word} on {repo}");
        if reply.status != 201 {
            return Err(answered(&reply, said(&reply, figures, &what)));
        }
        app::token(figures, &reply.body, owner, repo, rights, self.now())
    }

    /// A request with the App's own statement. Its answers are read by their status, and
    /// GitHub's words are shown without the statement.
    async fn as_app(
        &self,
        figures: &Public,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Reply> {
        let statement = app::statement(&figures.app, self.now())?;
        let request = Request {
            method,
            url,
            authorization: &statement.bearer(),
            body,
            max: figures.max_bytes,
            wait: limit(figures.answer_wait),
        };
        let mut reply = self.http.send(request).await?;
        if !(200..300).contains(&reply.status) {
            reply.body = statement.out_of(&reply.body);
        }
        Ok(reply)
    }

    /// For `health`: what is in force, and whether the key can be used. It asks GitHub
    /// nothing.
    fn health(&self) -> Check {
        let check = self.figures.check(&self.list);
        let figures = self.figures.now(&self.list);
        let ready = place(&figures).and_then(|_| app::check(&figures.app));
        match ready {
            Err(why) if check.level == hgl_ai_kit::way::Level::Ok => Check::warn(
                Public::NAME,
                format!(
                    "GitHub cannot be asked: {why:#}. In force: {}",
                    check.detail
                ),
                "mend [release.public] or [release.github] of the host file; it needs no restart",
            ),
            _ => check,
        }
    }
}

fn limit(wait: chrono::Duration) -> std::time::Duration {
    wait.to_std().unwrap_or_default()
}

/// Where the API is, and whose repositories.
fn place(figures: &Public) -> Result<(String, String)> {
    let set = |value: &Option<String>, key: &str| {
        let missing = || format!("[release.public] {key} is not set, so there is no GitHub");
        value.clone().with_context(missing)
    };
    set(&figures.web_base, "web_base")?;
    Ok((
        set(&figures.api_base, "api_base")?,
        set(&figures.owner, "owner")?,
    ))
}

/// An address below `base`, each part of its path encoded.
fn address(base: &str, path: &[&str], query: &[(&str, &str)]) -> Result<String> {
    let mut url = url::Url::parse(base).map_err(|_| anyhow!("api_base is no address"))?;
    // One of these would be left out of the path, which is then another.
    let plain = |part: &&str| !matches!(*part, "" | "." | "..");
    ensure!(path.iter().all(plain), "a name is no part of an address");
    url.path_segments_mut()
        .map_err(|()| anyhow!("api_base is no address"))?
        .pop_if_empty()
        .extend(path);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Ok(url.into())
}

/// GitHub's own words, for one line and of a limited length.
fn shown(words: &str, figures: &Public) -> String {
    line(words).chars().take(figures.max_message).collect()
}

fn is_limit(reply: &Reply) -> bool {
    reply.status == 429 || (reply.status == 403 && reply.spent)
}

/// The error of an answer, which has its status unless only the limit of requests is reached.
fn answered(reply: &Reply, why: String) -> anyhow::Error {
    let status = reply.status;
    match is_limit(reply) {
        true => anyhow!(why),
        false => Answered { status, why }.into(),
    }
}

/// GitHub's refusal in one line, with its own words where it gave some.
fn said(reply: &Reply, figures: &Public, what: &str) -> String {
    if is_limit(reply) {
        return format!("GitHub's limit of requests is reached ({what})");
    }
    let body: Option<Value> = serde_json::from_str(&reply.body).ok();
    let words = body.as_ref().and_then(|b| b["message"].as_str());
    let words = shown(words.unwrap_or_default(), figures);
    let colon = if words.is_empty() { "" } else { ": " };
    format!("GitHub answered {} to {what}{colon}{words}", reply.status)
}

/// The parents of a commit, in its order.
fn parents(commit: &Value) -> Vec<String> {
    let all = commit["parents"].as_array().into_iter().flatten();
    let all = all.filter_map(|parent| parent["sha"].as_str());
    all.map(str::to_owned).collect()
}

/// A branch or a tag as `heads/NAME` or `tags/NAME`, of plain characters alone.
fn ref_parts(name: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = name.split('/').collect();
    let plain = |part: &&str| {
        !part.is_empty()
            && !part.starts_with(['.', '-'])
            && !part.ends_with('.')
            && !part.ends_with(".lock")
            && !part.contains("..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    };
    ensure!(
        parts.len() > 1 && matches!(parts[0], "heads" | "tags") && parts.iter().all(plain),
        "not the name of a branch or a tag"
    );
    Ok(parts)
}

impl Session<'_> {
    /// The value of a header, with a new token if this one is near its end.
    async fn with_token<T>(&self, of: impl Fn(&app::Secret) -> T) -> Result<T> {
        let mut token = self.token.lock().await;
        if self.client.now() + self.figures.renew_before >= token.until {
            let (figures, api, owner) = (&self.figures, &self.api, &self.owner);
            let new = self
                .client
                .mint(figures, api, owner, &self.repo, &self.grant);
            *token = new.await?;
        }
        Ok(of(&token.secret))
    }

    async fn send(&self, method: Method, url: &str, body: Option<&Value>) -> Result<Reply> {
        let authorization = self.with_token(app::Secret::bearer).await?;
        self.send_as(&authorization, method, url, body).await
    }

    /// Send with this header. Nothing is waited for before the request itself goes out.
    async fn send_as(
        &self,
        authorization: &str,
        method: Method,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Reply> {
        let request = Request {
            method,
            url,
            authorization,
            body,
            max: self.figures.max_bytes,
            wait: limit(self.figures.answer_wait),
        };
        let mut reply = self.client.http.send(request).await?;
        if !(200..300).contains(&reply.status) {
            let token = authorization.trim_start_matches("Bearer ");
            reply.body = reply.body.replace(token, "[redacted]");
        }
        Ok(reply)
    }

    fn url(&self, path: &[&str], query: &[(&str, &str)]) -> Result<String> {
        let whole = [&["repos", &self.owner, &self.repo], path].concat();
        address(&self.api, &whole, query)
    }

    fn refused(&self, reply: &Reply, what: &str) -> anyhow::Error {
        let step = self.grant.word;
        let why = format!("{} [step {step}]", said(reply, &self.figures, what));
        answered(reply, why)
    }

    /// `None`: there is no such thing.
    async fn get(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Option<Value>> {
        let reply = self
            .send(Method::GET, &self.url(path, query)?, None)
            .await?;
        match reply.status {
            200 => Ok(Some(read(&reply)?)),
            404 => Ok(None),
            _ => Err(self.refused(&reply, &path.join("/"))),
        }
    }

    /// A whole list, or an error: never a part of one. `field` holds the entries, where the
    /// answer is not the list itself.
    async fn all(
        &self,
        path: &[&str],
        query: &[(&str, &str)],
        field: Option<&str>,
    ) -> Result<Vec<Value>> {
        let what = path.join("/");
        let (mut all, mut bytes) = (Vec::new(), 0);
        let mut pages = self.pages(path, query)?;
        while let Some(reply) = self.next(&mut pages, &what).await? {
            bytes += reply.body.len();
            ensure!(
                bytes <= self.figures.max_bytes,
                "GitHub's {what} has more than {} bytes",
                self.figures.max_bytes
            );
            all.extend(entries(&reply, &what, field)?);
        }
        Ok(all)
    }

    /// The first entry of a list that `is` takes, with no page read after it. One page is
    /// held at a time, so `max_bytes` is of each, and not of a list that only grows.
    async fn first(&self, path: &[&str], is: impl Fn(&Value) -> bool) -> Result<Option<Value>> {
        let what = path.join("/");
        let mut pages = self.pages(path, &[])?;
        while let Some(reply) = self.next(&mut pages, &what).await? {
            if let Some(found) = entries(&reply, &what, None)?.into_iter().find(&is) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The first page of a list, and how many were read.
    fn pages(&self, path: &[&str], query: &[(&str, &str)]) -> Result<(Option<String>, usize)> {
        let size = self.figures.page_size.to_string();
        let query = [query, &[("per_page", &size)]].concat();
        Ok((Some(self.url(path, &query)?), 0))
    }

    /// Read the next page. `None`: there is none.
    async fn next(
        &self,
        (next, pages): &mut (Option<String>, usize),
        what: &str,
    ) -> Result<Option<Reply>> {
        let Some(url) = next.take() else {
            return Ok(None);
        };
        *pages += 1;
        ensure!(
            *pages <= self.figures.max_pages,
            "GitHub's {what} has more than {} pages",
            self.figures.max_pages
        );
        let reply = self.send(Method::GET, &url, None).await?;
        if reply.status != 200 {
            return Err(self.refused(&reply, what));
        }
        *next = http::next_page(&reply, &self.api)?;
        Ok(Some(reply))
    }

    /// A write that has to succeed. `Value::Null`: without a body.
    async fn write(&self, method: Method, path: &[&str], body: &Value) -> Result<Value> {
        let body = (!body.is_null()).then_some(body);
        let reply = self.send(method, &self.url(path, &[])?, body).await?;
        if !(200..300).contains(&reply.status) {
            return Err(self.refused(&reply, &path.join("/")));
        }
        match reply.body.is_empty() {
            true => Ok(Value::Null),
            false => read(&reply),
        }
    }

    /// The repository for Git.
    async fn remote(&self) -> Result<Remote> {
        let web = self.figures.web_base.as_deref().unwrap_or_default();
        let repo = format!("{}.git", self.repo);
        Ok(Remote {
            url: address(web, &[&self.owner, &repo], &[])?,
            authorization: Some(self.with_token(app::Secret::basic).await?),
            main: "main".into(),
        })
    }

    /// The commit under `heads/NAME` or `tags/NAME`, through an annotated tag too.
    pub async fn at(&self, name: &str) -> Result<Option<String>> {
        let path = [&["git", "ref"][..], &ref_parts(name)?].concat();
        let Some(mut held) = self.get(&path, &[]).await? else {
            return Ok(None);
        };
        let whole = format!("refs/{name}");
        ensure!(
            held["ref"] == whole.as_str(),
            "GitHub answered with another ref"
        );
        // A tag of a tag is unheard of, but allowed.
        for _ in 0..self.figures.max_tag_depth {
            let object = &held["object"];
            let sha = object["sha"].as_str().filter(|sha| is_head(sha));
            let sha = sha
                .context("GitHub gave a ref without its commit")?
                .to_owned();
            match object["type"].as_str() {
                Some("commit") => return Ok(Some(sha)),
                Some("tag") => {
                    let tag = self.get(&["git", "tags", &sha], &[]).await?;
                    held = tag.context("GitHub does not have the tag under a ref")?;
                }
                _ => return Err(wrong(format!("GitHub's {name} is at no commit"))),
            }
        }
        Err(wrong(format!(
            "GitHub's {name} is a tag of a tag, with no commit in the first {}: `max_tag_depth` of \
             [release.public]",
            self.figures.max_tag_depth
        )))
    }

    /// Put a branch or a tag at `commit`, which the unit's copy of the repository has.
    /// `from`: where it is now; `None`: it is not there yet. A tag is never moved, and a
    /// branch only forward.
    pub async fn put(&self, name: &str, commit: &str, from: Option<&str>) -> Result<Put> {
        ensure!(is_head(commit), "not a commit");
        ensure!(
            from.is_none() || name.starts_with("heads/"),
            "a tag is never moved"
        );
        let held = self.at(name).await?;
        if held.as_deref() == Some(commit) {
            return Ok(Put::Was);
        }
        self.holds(name, held.as_deref(), from)?;
        let git = &self.client.git;
        let remote = self.remote().await?;
        let whole = format!("refs/{name}");
        let pushed = git.push(&self.repo, &remote, &whole, commit, from).await;
        // The answer to a push can be lost: what counts is what is there.
        let held = self.at(name).await?;
        if held.as_deref() == Some(commit) {
            return Ok(Put::Made);
        }
        pushed.with_context(|| format!("GitHub did not take {name} [step {}]", self.grant.word))?;
        // Git says that it is done, and GitHub's API can be behind: a later try sees it.
        ensure!(
            held.is_some(),
            "GitHub took {name} of {} and does not show it yet",
            self.repo
        );
        self.holds(name, held.as_deref(), Some(commit))?;
        Ok(Put::Made)
    }

    fn holds(&self, name: &str, held: Option<&str>, expected: Option<&str>) -> Result<()> {
        if held == expected {
            return Ok(());
        }
        let word = |at: Option<&str>| at.unwrap_or("no commit").to_owned();
        let why = format!(
            "GitHub's {name} of {} is at {}, not at {}",
            self.repo,
            word(held),
            word(expected)
        );
        // A branch can come right by itself or by a new read; a tag does not.
        match name.starts_with("tags/") {
            true => Err(wrong(why)),
            false => Err(anyhow!(why)),
        }
    }

    /// Whether `main` holds the commit, also when it went on since.
    pub async fn on_main(&self, commit: &str) -> Result<bool> {
        ensure!(is_head(commit), "not a commit");
        let main = self.at("heads/main").await?;
        let main = main.with_context(|| format!("GitHub's {} has no main", self.repo))?;
        self.behind(&main, commit).await
    }

    /// Whether GitHub's `main`, a commit that it has, holds `commit`.
    async fn behind(&self, main: &str, commit: &str) -> Result<bool> {
        if main == commit {
            return Ok(true);
        }
        // Seen from `main`, a commit that it holds is only behind. The second page leaves
        // out the files, which can be many.
        let range = format!("{main}...{commit}");
        let query = [("page", "2"), ("per_page", "1")];
        let Some(compared) = self.get(&["compare", &range], &query).await? else {
            return Ok(false);
        };
        match compared["status"].as_str() {
            Some("behind" | "identical") => Ok(true),
            Some("ahead" | "diverged") => Ok(false),
            _ => bail!("GitHub's comparison says nothing"),
        }
    }

    pub async fn tags(&self) -> Result<Vec<String>> {
        let tags = self.all(&["tags"], &[], None).await?;
        let name = |tag: &Value| tag["name"].as_str().map(str::to_owned);
        let names: Option<_> = tags.iter().map(name).collect();
        names.context("GitHub gave a tag without a name")
    }

    pub async fn tagged(&self, tag: &str) -> Result<Tagged> {
        let commit = self.at(&format!("tags/{tag}")).await?;
        let commit = commit.with_context(|| format!("GitHub has no tag {tag}"))?;
        let held = self.get(&["git", "commits", &commit], &[]).await?;
        let held = held.context("GitHub does not have the commit under a tag")?;
        let tree = held["tree"]["sha"].as_str().filter(|sha| is_head(sha));
        let at = held["committer"]["date"].as_str().map(str::parse::<Time>);
        match (tree, at) {
            (Some(tree), Some(Ok(at))) => Ok(Tagged {
                tree: tree.to_owned(),
                parents: parents(&held),
                commit,
                at,
            }),
            _ => bail!("GitHub gave a commit without its tree or time"),
        }
    }

    /// The runs of workflows at a commit.
    pub async fn runs(&self, commit: &str) -> Result<Vec<Run>> {
        ensure!(is_head(commit), "not a commit");
        let query = [("head_sha", commit)];
        let runs = self
            .all(&["actions", "runs"], &query, Some("workflow_runs"))
            .await?;
        let read = |run| serde_json::from_value::<Run>(run).ok();
        let runs: Option<Vec<Run>> = runs.into_iter().map(read).collect();
        let runs = runs.context("GitHub gave a run that cannot be read")?;
        Ok(runs.into_iter().filter(|r| r.head_sha == commit).collect())
    }

    /// The newest run at `commit` of the workflow in `file` that `event` started for this
    /// branch or tag. One commit can have runs of other workflows too.
    pub async fn run(
        &self,
        file: &str,
        commit: &str,
        event: &str,
        name: &str,
    ) -> Result<Option<Run>> {
        let runs = self.runs(commit).await?.into_iter();
        Ok(runs
            .filter(|r| r.is_of(file) && r.event == event && r.head_branch.as_deref() == Some(name))
            .max_by_key(|r| r.id))
    }

    /// Wait until that run is over with success, `run_wait` at most.
    pub async fn finished(&self, file: &str, commit: &str, event: &str, name: &str) -> Result<Run> {
        let until = self.client.now() + self.figures.run_wait;
        loop {
            let run = self.run(file, commit, event, name).await?;
            if let Some(run) = &run
                && run.over()?
            {
                return Ok(run.clone());
            }
            let now = self.client.now();
            if now >= until {
                let waited = self.figures.run_wait.num_seconds();
                match run {
                    None => bail!("{file} has not started for {name} in {waited}s"),
                    Some(run) => bail!(
                        "{file} for {name} is not over in {waited}s: {}",
                        line(&run.html_url)
                    ),
                }
            }
            let next = now + self.figures.poll_every;
            self.client.clock.until(next.min(until)).await;
        }
    }

    /// Start the workflow of a file on a branch, unless one is there for it at `commit`.
    pub async fn start(&self, file: &str, branch: &str, commit: &str) -> Result<Put> {
        ref_parts(&format!("heads/{branch}"))?;
        let there = self.run(file, commit, "workflow_dispatch", branch);
        if there.await?.is_some() {
            return Ok(Put::Was);
        }
        self.dispatch(file, branch, None).await?;
        Ok(Put::Made)
    }

    async fn dispatch(&self, file: &str, branch: &str, until: Option<Time>) -> Result<()> {
        ref_parts(&format!("heads/{branch}"))?;
        let path = ["actions", "workflows", file, "dispatches"];
        let body = json!({ "ref": branch });
        self.ask(&path, Some(&body), until).await
    }

    /// Run the failed jobs of a run again. It keeps its id and gets its next attempt.
    async fn rerun_failed(&self, run: u64, until: Option<Time>) -> Result<()> {
        let id = run.to_string();
        let path = ["actions", "runs", &id, "rerun-failed-jobs"];
        self.ask(&path, None, until).await
    }

    /// Ask for what GitHub shows only later. [`Unanswered`]: it may come all the same. From `until`
    /// on it is not sent.
    async fn ask(&self, path: &[&str], body: Option<&Value>, until: Option<Time>) -> Result<()> {
        let url = self.url(path, &[])?;
        // Without a token nothing is sent. A new one can take long, so the limit is looked at after
        // it, and no other one is asked for.
        let authorization = self.with_token(app::Secret::bearer).await?;
        ensure!(
            until.is_none_or(|until| self.client.now() < until),
            "the limit is past, so GitHub is not asked"
        );
        let reply = self.send_as(&authorization, Method::POST, &url, body);
        let reply = reply.await.context(Unanswered)?;
        match reply.status {
            200..300 => Ok(()),
            _ => Err(self.refused(&reply, &path.join("/"))),
        }
    }

    /// The file of the workflow with this name. GitHub knows a new one only some time after it
    /// came to `main`.
    async fn file_of(&self, workflow: &str) -> Result<String> {
        let path = ["actions", "workflows"];
        let all = self.all(&path, &[], Some("workflows")).await?;
        let named = |w: &&Value| w["name"] == workflow && w["state"] != "deleted";
        let file = |w: &Value| {
            let path = w["path"].as_str()?.strip_prefix(".github/workflows/")?;
            Some(path.to_owned())
        };
        let files: Option<Vec<_>> = all.iter().filter(named).map(file).collect();
        let files = files.context("GitHub gave a workflow without its file")?;
        let repo = &self.repo;
        match &files[..] {
            [file] => Ok(file.clone()),
            [] => bail!("GitHub knows no workflow `{workflow}` of {repo}"),
            _ => bail!(
                "GitHub knows several workflows `{workflow}` of {repo}: {}",
                line(&files.join(", "))
            ),
        }
    }

    /// What GitHub has recorded of a branch from `from` on. An error too where its record of the
    /// whole repository does not go back beyond that: an empty answer alone says nothing.
    async fn activity(&self, branch: &str, from: Time) -> Result<Vec<(Time, String)>> {
        let what = "activity";
        let mut pages = self.pages(&[what], &[("direction", "desc")])?;
        let (mut found, mut last): (Vec<_>, Option<Time>) = (Vec::new(), None);
        while let Some(reply) = self.next(&mut pages, what).await? {
            // The whole page is looked at before any of it counts.
            let mut page = Vec::new();
            for entry in entries(&reply, what, None)? {
                let at = entry["timestamp"].as_str().map(str::parse::<Time>);
                let kind = entry["activity_type"].as_str();
                let (Some(Ok(at)), Some(kind), Some(of)) = (at, kind, entry["ref"].as_str()) else {
                    bail!("GitHub gave an activity that cannot be read");
                };
                ensure!(
                    last.is_none_or(|last| at <= last),
                    "GitHub's {what} is not in the order of its times"
                );
                last = Some(at);
                page.push((at, kind.to_owned(), of == branch));
            }
            for (at, kind, is_its) in page {
                if at < from {
                    return Ok(found);
                }
                if is_its {
                    found.push((at, kind));
                }
            }
        }
        bail!("GitHub's {what} does not go back to {from}")
    }

    /// The checks at a commit, by name, each with its conclusion once it is over.
    pub async fn checks(&self, commit: &str) -> Result<Vec<(String, Option<String>)>> {
        ensure!(is_head(commit), "not a commit");
        let path = ["commits", commit, "check-runs"];
        let runs = self.all(&path, &[], Some("check_runs")).await?;
        let read = |run: &Value| {
            let conclusion = run["conclusion"].as_str().map(str::to_owned);
            Some((run["name"].as_str()?.to_owned(), conclusion))
        };
        let checks: Option<_> = runs.iter().map(read).collect();
        checks.context("GitHub gave a check without a name")
    }

    /// The release page of a tag that is at `commit`, if there is one. One that is a draft,
    /// is for another commit or lacks this `title` is an error. The note can have been mended
    /// since, so it is not compared.
    async fn has_page(&self, tag: &str, commit: &str, title: Option<&str>) -> Result<bool> {
        let there = match self.get(&["releases", "tags", tag], &[]).await? {
            Some(page) => Some(page),
            // A draft is in the list alone.
            None => self.first(&["releases"], |p| p["tag_name"] == tag).await?,
        };
        let Some(page) = there else {
            return Ok(false);
        };
        let refuse = |why: String| {
            let repo = &self.repo;
            Err(wrong(format!(
                "GitHub's release page of {tag} of {repo} {why}"
            )))
        };
        if page["draft"] == true {
            return refuse("is a draft: publish it or take it away".into());
        }
        if let Some(title) = title.filter(|title| page["name"] != *title) {
            let name = shown(page["name"].as_str().unwrap_or_default(), &self.figures);
            return refuse(format!("has the title `{name}`, not `{title}`"));
        }
        // A branch there says nothing: GitHub goes by the tag, once there is one.
        let at = page["target_commitish"].as_str().filter(|at| is_head(at));
        match at {
            Some(at) if at != commit => refuse(format!("is for {at}, not for {commit}")),
            _ => Ok(true),
        }
    }

    /// Make the release page of a tag that is at `commit`. Without the tag GitHub would
    /// make one, on whatever its `main` is.
    pub async fn page(&self, tag: &str, commit: &str, title: &str, note: &str) -> Result<Put> {
        let held = self.at(&format!("tags/{tag}")).await?;
        // The step before made it, and GitHub's API can be behind: a later try sees it.
        ensure!(
            held.is_some(),
            "GitHub does not show the tag {tag} of {} yet, so it gets no release page",
            self.repo
        );
        self.holds(&format!("tags/{tag}"), held.as_deref(), Some(commit))?;
        if self.has_page(tag, commit, Some(title)).await? {
            return Ok(Put::Was);
        }
        let body = json!({
            "tag_name": tag, "target_commitish": commit, "name": title, "body": note,
        });
        let made = self.write(Method::POST, &["releases"], &body).await;
        // As with a push: what counts is what is there.
        if self.has_page(tag, commit, Some(title)).await? {
            return Ok(Put::Made);
        }
        made?;
        bail!("GitHub took the release page of {tag} and does not show it yet")
    }

    /// Merge a pull request, only at `head`.
    pub async fn merge(&self, number: u64, head: &str) -> Result<Put> {
        ensure!(is_head(head), "not a commit");
        let id = number.to_string();
        let merged = async || -> Result<bool> {
            let pull = self.get(&["pulls", &id], &[]).await?;
            let pull = pull.with_context(|| format!("GitHub has no pull request {number}"))?;
            if pull["head"]["sha"] != head || pull["base"]["ref"] != "main" {
                return Err(wrong(format!(
                    "GitHub's pull request {number} is not at {head} for main: it is not merged"
                )));
            }
            match (pull["merged"].as_bool(), pull["state"].as_str()) {
                (Some(true), _) => Ok(true),
                (Some(false), Some("open")) => Ok(false),
                _ => Err(wrong(format!(
                    "GitHub's pull request {number} was closed and not merged"
                ))),
            }
        };
        if merged().await? {
            return Ok(Put::Was);
        }
        let body = json!({ "sha": head, "merge_method": "merge" });
        let done = self
            .write(Method::PUT, &["pulls", &id, "merge"], &body)
            .await;
        // As with a push: what counts is what is there.
        if merged().await? {
            return Ok(Put::Made);
        }
        done?;
        bail!("GitHub did not merge pull request {number}")
    }
}

/// The entries of one page of a list.
fn entries(reply: &Reply, what: &str, field: Option<&str>) -> Result<Vec<Value>> {
    let mut page = read(reply)?;
    let entries = match field {
        None => page.take(),
        Some(field) => page[field].take(),
    };
    match entries {
        Value::Array(entries) => Ok(entries),
        _ => bail!("GitHub's {what} is no list"),
    }
}

fn read(reply: &Reply) -> Result<Value> {
    serde_json::from_str(&reply.body).map_err(|_| anyhow!("GitHub's answer is not JSON"))
}

#[async_trait]
impl Github for Client {
    async fn tags(&self, repo: &str) -> Result<Vec<String>> {
        self.step(repo, Step::Read).await?.tags().await
    }

    async fn tagged(&self, repo: &str, tag: &str) -> Result<Tagged> {
        self.step(repo, Step::Read).await?.tagged(tag).await
    }

    async fn on_main(&self, repo: &str, commit: &str) -> Result<bool> {
        self.step(repo, Step::Read).await?.on_main(commit).await
    }

    async fn is_synced(&self, repo: &str, main: &str) -> Result<bool> {
        self.synced(repo, main).await
    }

    async fn bring_up(&self, repo: &str, main: &str, by: &str) -> Result<String> {
        self.sync(repo, main, by).await
    }

    async fn take_main(&self, repo: &str) -> Result<String> {
        self.take(repo).await
    }

    async fn branch(&self, repo: &str, branch: &str, commit: &str) -> Result<()> {
        let name = format!("heads/{branch}");
        let make = self.step(repo, Step::Branch).await?;
        let held = make.at(&name).await?;
        make.put(&name, commit, held.as_deref()).await.map(drop)
    }

    async fn rehearsal(
        &self,
        repo: &str,
        workflow: &str,
        branch: &str,
        commit: &str,
    ) -> Result<Option<WorkflowRun>> {
        let watch = self.step(repo, Step::Watch).await?;
        let file = watch.file_of(workflow).await?;
        let run = watch.run(&file, commit, "workflow_dispatch", branch);
        Ok(run.await?.map(Run::shown))
    }

    async fn rehearse(&self, repo: &str, workflow: &str, branch: &str) -> Result<()> {
        let start = self.step(repo, Step::Start).await?;
        let file = start.file_of(workflow).await?;
        start.dispatch(&file, branch, None).await
    }

    async fn opened(&self, repo: &str, from: Time) -> Result<Vec<Opened>> {
        self.public_items(repo, from).await
    }

    fn check(&self) -> Option<Check> {
        Some(self.health())
    }
}

impl Client {
    /// GitHub takes a name for a branch or a tag, and shows a run by the name alone. So with a
    /// branch of the tag's name nothing is started, and no run counts.
    async fn no_such_branch(&self, repo: &str, tag: &str) -> Result<()> {
        let read = self.step(repo, Step::Read).await?;
        let branch = read.at(&format!("heads/{tag}")).await?;
        ensure!(
            branch.is_none(),
            "GitHub's {repo} has a branch with the name of the tag {tag}, so a run of one cannot \
             be told from a run of the other: take the branch away"
        );
        Ok(())
    }
}

#[async_trait]
impl Publisher for Client {
    async fn tag_at(&self, repo: &str, tag: &str) -> Result<Option<String>> {
        let read = self.step(repo, Step::Read).await?;
        read.at(&format!("tags/{tag}")).await
    }

    async fn put_tag(&self, repo: &str, tag: &str, commit: &str) -> Result<()> {
        let make = self.step(repo, Step::Tag).await?;
        let name = format!("tags/{tag}");
        make.put(&name, commit, None).await.map(drop)
    }

    async fn has_page(&self, repo: &str, tag: &str, commit: &str) -> Result<bool> {
        let read = self.step(repo, Step::Read).await?;
        read.has_page(tag, commit, None).await
    }

    async fn make_page(
        &self,
        repo: &str,
        tag: &str,
        commit: &str,
        title: &str,
        note: &str,
    ) -> Result<()> {
        let page = self.step(repo, Step::Page).await?;
        page.page(tag, commit, title, note).await.map(drop)
    }

    async fn run_of(
        &self,
        repo: &str,
        workflow: &str,
        event: &str,
        tag: &str,
        commit: &str,
    ) -> Result<Option<WorkflowRun>> {
        self.no_such_branch(repo, tag).await?;
        let watch = self.step(repo, Step::Watch).await?;
        let file = watch.file_of(workflow).await?;
        let its = |run: &Run| {
            run.is_of(&file) && run.event == event && run.head_branch.as_deref() == Some(tag)
        };
        let runs = watch.runs(commit).await?.into_iter().filter(its);
        let mut runs: Vec<_> = runs.collect();
        runs.sort_by_key(|run| std::cmp::Reverse(run.id));
        for run in runs {
            let is_its = match run.is_of_tag(tag) {
                Some(is_its) => is_its,
                // A branch that is gone can have made it, and so can the tag. To pass over it could
                // bring back an older run in the place of the tag's newest.
                None => {
                    let made = run.created_at;
                    let made = made.context("GitHub gave a run without its time")?;
                    let read = self.step(repo, Step::Read).await?;
                    let since = read.activity(&format!("refs/heads/{tag}"), made).await;
                    let page = line(&run.html_url);
                    let unsure = format!("whether {page} is of the tag {tag} cannot be told");
                    let since = since.with_context(|| unsure.clone())?;
                    ensure!(
                        had_no_branch(&since, made),
                        "{unsure}: a branch had that name then. If the run is the branch's, delete \
                         it on GitHub"
                    );
                    true
                }
            };
            if is_its {
                return Ok(Some(run.shown()));
            }
        }
        Ok(None)
    }

    async fn has_run(&self, repo: &str, run: u64) -> Result<bool> {
        let watch = self.step(repo, Step::Watch).await?;
        let held = watch
            .get(&["actions", "runs", &run.to_string()], &[])
            .await?;
        let Some(held) = held else { return Ok(false) };
        ensure!(held["id"] == run, "GitHub answered with another run");
        Ok(true)
    }

    async fn start_on_tag(
        &self,
        repo: &str,
        workflow: &str,
        tag: &str,
        until: Option<Time>,
    ) -> Result<()> {
        self.no_such_branch(repo, tag).await?;
        let start = self.step(repo, Step::Start).await?;
        let file = start.file_of(workflow).await?;
        start.dispatch(&file, tag, until).await
    }

    async fn rerun_failed(&self, repo: &str, run: u64, until: Option<Time>) -> Result<()> {
        let start = self.step(repo, Step::Start).await?;
        start.rerun_failed(run, until).await
    }

    fn can_check(&self, r: &Entry) -> Result<()> {
        self.has_places(r)
    }

    async fn released(&self, repo: &str, tag: &str) -> Result<Option<Page>> {
        self.step(repo, Step::Read).await?.released(tag).await
    }

    async fn file(&self, repo: &str, id: u64) -> Result<Sum> {
        self.step(repo, Step::Read).await?.file(id).await
    }

    async fn indexed(&self, package: &str, version: &str) -> Result<Option<Indexed>> {
        self.at_index(package, version).await
    }

    async fn index_file(&self, file: &IndexFile) -> Result<Sum> {
        self.read_indexed(file).await
    }

    async fn marketed(&self, plugin: &str, version: &str) -> Result<Option<String>> {
        self.at_market(plugin, version).await
    }

    async fn pulls(&self, tap: &str, branch: &str) -> Result<Vec<Pull>> {
        self.step(tap, Step::Tap).await?.pulls(branch).await
    }

    async fn changed(&self, tap: &str, pull: &Pull) -> Result<Vec<Changed>> {
        self.step(tap, Step::Tap).await?.changed(pull).await
    }

    async fn first_commit(&self, tap: &str, number: u64) -> Result<String> {
        self.step(tap, Step::Tap).await?.first_commit(number).await
    }

    async fn text(&self, tap: &str, path: &str, at: &str) -> Result<Option<String>> {
        self.step(tap, Step::Read).await?.text(path, at).await
    }

    async fn checked(&self, tap: &str, head: &str) -> Result<Vec<Checked>> {
        self.step(tap, Step::Watch).await?.checked(head).await
    }

    async fn merge(&self, tap: &str, number: u64, head: &str) -> Result<()> {
        let merge = self.step(tap, Step::Tap).await?;
        merge.merge(number, head).await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_which_steps_a_repository_has() {
        let list = List::own().unwrap();
        let steps = |repo: &str| {
            let has = |step: &Step| listed(&list, repo, *step);
            let steps = Step::ALL.into_iter().filter(has);
            steps.map(Step::word).collect::<Vec<_>>().join(" ")
        };
        let released = "read sync branch tag page start watch issue intake";
        for release in &list.releases {
            assert_eq!(steps(&release.repo), released, "{}", release.repo);
        }
        for sync in &list.sync {
            let its = match sync.from {
                From::Forge => "read sync issue intake",
                From::Github => "read watch tap",
            };
            assert_eq!(steps(&sync.repo), its, "{}", sync.repo);
        }
        assert_eq!(steps("another"), "");
    }

    #[test]
    fn a_name_stays_one_part_of_an_address() {
        let of = |path: &[&str]| address("https://api.example/v3/", path, &[("a", "b&c")]);
        assert_eq!(
            of(&["x y", "a/b?c"]).unwrap(),
            "https://api.example/v3/x%20y/a%2Fb%3Fc?a=b%26c"
        );
        assert!(of(&["a", ".."]).is_err() && of(&[""]).is_err());
        assert_eq!(
            ref_parts("heads/release/1.2").unwrap(),
            ["heads", "release", "1.2"]
        );
        for bad in [
            "main",
            "heads/",
            "heads//a",
            "tags/a..b",
            "tags/.a",
            "tags/-a",
            "tags/a.lock",
            "tags/a b",
            "tags/a:b",
            "tags/a^",
            "notes/a",
            "tags/a?b",
            "tags/é",
        ] {
            assert!(ref_parts(bad).is_err(), "{bad}");
        }
    }
}
