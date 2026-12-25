//! `hgl-ai release github-proof REPO`: whether the App may do on GitHub what the unit will
//! ask of it. GitHub's documentation names the right for each call; here each call is made
//! once, on a scratch repository, with the token of its own step. It is the owner's or the
//! operator's to run, since it needs the App's key.
//!
//! Every name in it is new, so a run that was stopped is simply run again.

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{
    Time,
    clock::utc_stamp,
    command::{Done, WithValue},
};
use serde_json::{Value, json};

use super::{Client, Method, Put, Session, Step, app::Rights};
use crate::{git::Refused, redact::line};

const WORKFLOW: &str = "hgl-ai-proof.yml";

/// To open the pull request that `tap` merges. In the tap a workflow opens it, so no step
/// of the unit has this right.
const OPEN: &[(&str, &str)] = &[("contents", "read"), ("pull_requests", "write")];

/// The rights of `branch` and `tag` without the one that they are given on a guess.
const ALONE: &[(&str, &str)] = &[("contents", "write")];

/// What the proof makes beside `main`, each with the stamp of the run after it.
const BRANCH: &str = "release/proof";
const TAG: &str = "proof";
/// Like [`TAG`], but no tag that starts the workflow.
const TAG_NARROW: &str = "narrow";
const BRANCH_ALONE: &str = "release/alone";
const TAG_ALONE: &str = "alone";
const BRANCH_TAP: &str = "proof-tap";

/// What came of one part.
#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    Proved(String),
    /// It could not be tried, or shows nothing here.
    Open(String),
    Failed(String),
}

impl End {
    fn word(&self) -> &'static str {
        match self {
            Self::Proved(_) => "proved",
            Self::Open(_) => "not proved",
            Self::Failed(_) => "failed",
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Proved(text) | Self::Open(text) | Self::Failed(text) => text,
        }
    }
}

struct Proof<'a> {
    client: &'a Client,
    repo: &'a str,
    stamp: String,
    ends: Vec<(&'static str, End)>,
}

/// The workflow of the proof. It has no right and no secret, and prints one line. Its text
/// is new each time, so that each push of it changes a workflow.
fn workflow(stamp: &str) -> String {
    format!(
        "# Made by `hgl-ai release github-proof`, {stamp}.\n\
         name: hgl-ai proof\n\
         on:\n  workflow_dispatch:\n  push:\n    tags: ['proof-*']\n\
         permissions: {{}}\n\
         jobs:\n  proof:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo {stamp}\n"
    )
}

/// The rights of all steps together, and [`OPEN`].
fn needed() -> Rights {
    let mut needed = super::owned(OPEN);
    for (name, may) in Step::ALL.into_iter().flat_map(Step::rights) {
        let held = needed.entry(name).or_insert_with(|| may.clone());
        if may == "write" {
            *held = may;
        }
    }
    needed
}

impl Proof<'_> {
    /// Note how a part ended, and pass on what it found.
    fn note<T>(&mut self, part: &'static str, end: Result<(T, String)>) -> Option<T> {
        let (found, end) = match end {
            Ok((found, text)) => (Some(found), End::Proved(text)),
            Err(e) => (None, End::Failed(line(&format!("{e:#}")))),
        };
        self.ends.push((part, end));
        found
    }

    fn open(&mut self, parts: &[&'static str], why: &str) {
        let open = |part: &&'static str| (*part, End::Open(why.to_owned()));
        self.ends.extend(parts.iter().map(open));
    }

    async fn step(&self, step: Step) -> Result<Session<'_>> {
        self.client.step(self.repo, step).await
    }

    /// The name of this run for one of the names above.
    fn named(&self, what: &str) -> String {
        format!("{what}-{}", self.stamp)
    }

    /// Every ref that a run makes beside `main`.
    fn refs(&self) -> Vec<String> {
        let branches = [BRANCH, BRANCH_ALONE, BRANCH_TAP].map(|b| ("heads", b));
        let tags = [TAG, TAG_ALONE, TAG_NARROW].map(|t| ("tags", t));
        let refs = branches.into_iter().chain(tags);
        refs.map(|(kind, what)| format!("{kind}/{}", self.named(what)))
            .collect()
    }

    async fn rights(&self) -> Result<((), String)> {
        let held = self.client.installed(self.repo).await?.permissions;
        let needed = needed();
        let has = |name: &str, may: &str| {
            let held = held.get(name).map(String::as_str);
            held == Some(may) || (may == "read" && held == Some("write"))
        };
        let list = |rights: Vec<String>| rights.join(", ");
        let missing = needed.iter().filter(|(name, may)| !has(name, may));
        let missing: Vec<_> = missing.map(|(name, may)| format!("{name} {may}")).collect();
        ensure!(missing.is_empty(), "the App lacks {}", list(missing));
        let more = held.iter().filter(|(name, may)| {
            *name != "metadata"
                && !needed
                    .get(*name)
                    .is_some_and(|need| need == *may || need == "write")
        });
        let more: Vec<_> = more.map(|(name, may)| format!("{name} {may}")).collect();
        let more = match more.is_empty() {
            true => "and nothing more".into(),
            false => {
                // GitHub gave their names.
                let figures = self.client.figures.now(&self.client.list);
                let more = super::shown(&list(more), &figures);
                format!("and more than the unit uses: {more}")
            }
        };
        let all = needed.iter().map(|(name, may)| format!("{name} {may}"));
        Ok(((), format!("the App has {}, {more}", list(all.collect()))))
    }

    async fn read(&self) -> Result<(String, String)> {
        let read = self.step(Step::Read).await?;
        let main = read.at("heads/main").await?;
        let main = main.context("the scratch repository has no main: make one commit there")?;
        let tags = read.tags().await?.len();
        ensure!(
            read.on_main(&main).await?,
            "GitHub's main does not hold itself"
        );
        let nowhere = "0123456789abcdef0123456789abcdef01234567";
        ensure!(
            !read.on_main(nowhere).await?,
            "GitHub's main holds a commit that there is not"
        );
        let text = format!("main is at {main}; {tags} tags");
        Ok((main, text))
    }

    /// A token has no more than its step: that of `read` makes no tag.
    async fn narrow(&self, main: &str) -> Result<((), String)> {
        let read = self.step(Step::Read).await?;
        let name = format!("refs/tags/{}", self.named(TAG_NARROW));
        let url = read.url(&["git", "refs"], &[])?;
        let body = json!({ "ref": name, "sha": main });
        let reply = read.send(Method::POST, &url, Some(&body)).await?;
        match reply.status {
            403 | 404 => Ok((
                (),
                format!("the token of `read` cannot write ({})", reply.status),
            )),
            200..300 => bail!("the token of `read` made {name}: it has more than its step"),
            _ => Err(read.refused(&reply, "a write with the token of `read`")),
        }
    }

    async fn sync(&self, main: &str) -> Result<(String, String)> {
        let sync = self.step(Step::Sync).await?;
        let git = &self.client.git;
        let seen = git.fetch(self.repo, &sync.remote().await?).await?;
        ensure!(seen == main, "main moved while the proof ran");
        let path = format!(".github/workflows/{WORKFLOW}");
        let files = [(path.as_str(), &*workflow(&self.stamp))];
        let subject = format!("Proof {}", self.stamp);
        let commit = git.change(self.repo, main, &files, &subject).await?;
        let put = sync.put("heads/main", &commit, Some(main)).await?;
        ensure!(put == Put::Made, "main was there before it was pushed");
        let read = self.step(Step::Read).await?;
        ensure!(
            read.on_main(main).await?,
            "the commit before is no longer on main"
        );
        let text = format!("a push with a changed workflow moved main to {commit}");
        Ok((commit, text))
    }

    /// Whether the push went past a rule: without one it shows nothing.
    async fn bypass(&mut self) {
        let rules = async {
            let read = self.step(Step::Read).await?;
            read.all(&["rules", "branches", "main"], &[], None).await
        };
        let end = match rules.await {
            Err(e) => End::Failed(line(&format!("{e:#}"))),
            Ok(rules) => {
                let kinds = rules.iter().filter_map(|rule| rule["type"].as_str());
                let stops = ["pull_request", "update", "required_status_checks"];
                let kinds: Vec<_> = kinds.filter(|kind| stops.contains(kind)).collect();
                match kinds.is_empty() {
                    true => End::Open(
                        "no ruleset of the scratch repository closes main (pull_request, update \
                         or required_status_checks): add one with the App in its bypass list, \
                         and run this again"
                            .into(),
                    ),
                    false => End::Proved(format!("the push went past {}", line(&kinds.join(", ")))),
                }
            }
        };
        self.ends.push(("bypass", end));
    }

    async fn branch(&self, commit: &str) -> Result<(String, String)> {
        let name = self.named(BRANCH);
        let branch = self.step(Step::Branch).await?;
        branch.put(&format!("heads/{name}"), commit, None).await?;
        let text = format!("{name} is at {commit}");
        Ok((name, text))
    }

    async fn start(&self, branch: &str, commit: &str) -> Result<((), String)> {
        let start = self.step(Step::Start).await?;
        let until = self.client.now() + start.figures.run_wait;
        // GitHub knows a new workflow only some time after its push.
        let workflow = ["actions", "workflows", WORKFLOW];
        while start.get(&workflow, &[]).await?.is_none() {
            let now = self.client.now();
            ensure!(now < until, "GitHub does not know {WORKFLOW}");
            let next = now + start.figures.poll_every;
            self.client.clock.until(next.min(until)).await;
        }
        start.start(WORKFLOW, branch, commit).await?;
        Ok(((), format!("{WORKFLOW} was started on {branch}")))
    }

    async fn watch(&self, branch: &str, commit: &str) -> Result<((), String)> {
        let watch = self.step(Step::Watch).await?;
        let run = watch.finished(WORKFLOW, commit, "workflow_dispatch", branch);
        let run = run.await?;
        let checks = watch.checks(commit).await?;
        ensure!(!checks.is_empty(), "GitHub shows no check at {commit}");
        let text = format!("{} ended well, with its check", line(&run.html_url));
        Ok(((), text))
    }

    async fn tag(&self, commit: &str) -> Result<(String, String)> {
        let name = self.named(TAG);
        let whole = format!("tags/{name}");
        let tag = self.step(Step::Tag).await?;
        tag.put(&whole, commit, None).await?;
        ensure!(
            tag.put(&whole, commit, None).await? == Put::Was,
            "the tag was made twice"
        );
        let text = format!("{name} is at {commit}");
        Ok((name, text))
    }

    /// GitHub starts no workflow for a push with its workflows' own token, so this has to be
    /// seen for the App's.
    async fn tag_starts(&self, tag: &str, commit: &str) -> Result<((), String)> {
        let watch = self.step(Step::Watch).await?;
        let run = watch.finished(WORKFLOW, commit, "push", tag).await?;
        let text = format!("the tag started {}, which ended well", line(&run.html_url));
        Ok(((), text))
    }

    async fn page(&self, tag: &str, commit: &str) -> Result<((), String)> {
        let page = self.step(Step::Page).await?;
        page.page(tag, commit, tag, "A proof, and no release.")
            .await?;
        ensure!(
            page.page(tag, commit, tag, "").await? == Put::Was,
            "the release page was made twice"
        );
        Ok(((), format!("{tag} has a release page")))
    }

    /// Whether `step`, which puts `name` on a commit that `main` has, needs `workflows write`:
    /// the same push without it. Either answer is a proof; which one it was, the text says.
    async fn alone(&self, step: Step, name: &str, commit: &str) -> Result<((), String)> {
        let word = "a push with `contents write` alone";
        let alone = self.client.apart(self.repo, word, ALONE).await?;
        let step = step.word();
        match alone.put(name, commit, None).await {
            Ok(_) => Ok((
                (),
                format!("{word} was taken: `{step}` does not need `workflows write`"),
            )),
            // GitHub names the right that is missing. Any other failure says nothing of it.
            Err(e) => match e.downcast_ref::<Refused>() {
                Some(refused) if refused.0.contains("workflow") => {
                    let why = super::shown(&refused.to_string(), &alone.figures);
                    let text =
                        format!("{word} was refused: `{step}` needs `workflows write` ({why})");
                    Ok(((), text))
                }
                _ => Err(e),
            },
        }
    }

    async fn tap(&self, main: &str) -> Result<((), String)> {
        let name = self.named(BRANCH_TAP);
        let tap = self.step(Step::Tap).await?;
        let files = [("proof.txt", &*format!("{}\n", self.stamp))];
        let git = &self.client.git;
        let head = git.change(self.repo, main, &files, &name).await?;
        tap.put(&format!("heads/{name}"), &head, None).await?;
        let body = json!({ "title": name, "head": name, "base": "main", "body": "A proof." });
        let open = self
            .client
            .apart(self.repo, "the proof's pull request", OPEN);
        let pull = open.await?.write(Method::POST, &["pulls"], &body).await?;
        let number = pull["number"].as_u64();
        let number = number.context("GitHub gave a pull request without a number")?;
        tap.checks(&head).await?;
        tap.merge(number, &head).await?;
        Ok(((), format!("pull request {number} was merged at {head}")))
    }

    async fn issue(&self) -> Result<((), String)> {
        let issue = self.step(Step::Issue).await?;
        let title = format!("Proof {}", self.stamp);
        let made = issue
            .write(Method::POST, &["issues"], &json!({ "title": title }))
            .await?;
        let number = made["number"].as_u64();
        let number = number.context("GitHub gave an issue without a number")?;
        let close = json!({ "state": "closed" });
        issue
            .write(Method::PATCH, &["issues", &number.to_string()], &close)
            .await?;
        Ok(((), format!("issue {number} was opened and closed")))
    }

    async fn intake(&self) -> Result<((), String)> {
        let intake = self.step(Step::Intake).await?;
        let open = intake.opened(Time::UNIX_EPOCH).await?.len();
        Ok((
            (),
            format!("the list of what is open was read; of the public: {open}"),
        ))
    }

    /// Take away what the proof may have made beside `main`, by the names that it uses: also
    /// what a part made that then failed. What is not there is gone, and one that cannot be
    /// taken away does not keep the others.
    async fn clean(&self) -> Result<((), String)> {
        let mut left = Vec::new();
        if let Err(e) = self.clean_page().await {
            left.push(format!("the release page may be left: {e:#}"));
        }
        match self.step(Step::Tag).await {
            Ok(tags) => {
                for name in self.refs() {
                    if let Err(e) = Self::clean_ref(&tags, &name).await {
                        left.push(format!("{name} may be left: {e:#}"));
                    }
                }
            }
            Err(e) => {
                left.push(format!("{} may be left: {e:#}", self.refs().join(", ")));
            }
        }
        ensure!(left.is_empty(), "{}", left.join("; "));
        Ok(((), "the branches, the tags and the page are gone".into()))
    }

    async fn clean_page(&self) -> Result<()> {
        let page = self.step(Step::Page).await?;
        let tag = self.named(TAG);
        let Some(made) = page.get(&["releases", "tags", &tag], &[]).await? else {
            return Ok(());
        };
        let id = made["id"].as_u64().context("a release page has no id")?;
        let path = ["releases", &id.to_string()];
        page.write(Method::DELETE, &path, &Value::Null).await?;
        Ok(())
    }

    async fn clean_ref(tags: &Session<'_>, name: &str) -> Result<()> {
        if tags.at(name).await?.is_some() {
            let path = [&["git", "refs"][..], &super::ref_parts(name)?].concat();
            tags.write(Method::DELETE, &path, &Value::Null).await?;
        }
        Ok(())
    }

    async fn run(&mut self) {
        let end = self.rights().await;
        self.note("rights", end);
        let end = self.read().await;
        // The parts that need the commit of `sync`.
        let after_sync = [
            "bypass",
            "branch",
            "start",
            "watch",
            "tag",
            "tag starts",
            "page",
            "branch alone",
            "tag alone",
            "tap",
        ];
        let Some(main) = self.note("read", end) else {
            let why = "`read` failed";
            self.open(&["narrow", "sync"], why);
            self.open(&after_sync, why);
            return self.open(&["issue", "intake"], why);
        };
        let end = self.narrow(&main).await;
        self.note("narrow", end);
        let end = self.sync(&main).await;
        if let Some(commit) = self.note("sync", end) {
            self.bypass().await;
            let end = self.branch(&commit).await;
            if let Some(branch) = self.note("branch", end) {
                let end = self.start(&branch, &commit).await;
                match self.note("start", end) {
                    None => self.open(&["watch"], "`start` failed"),
                    Some(()) => {
                        let end = self.watch(&branch, &commit).await;
                        self.note("watch", end);
                    }
                }
            } else {
                self.open(&["start", "watch"], "`branch` failed");
            }
            let end = self.tag(&commit).await;
            if let Some(tag) = self.note("tag", end) {
                let end = self.tag_starts(&tag, &commit).await;
                self.note("tag starts", end);
                let end = self.page(&tag, &commit).await;
                self.note("page", end);
            } else {
                self.open(&["tag starts", "page"], "`tag` failed");
            }
            let name = format!("heads/{}", self.named(BRANCH_ALONE));
            let end = self.alone(Step::Branch, &name, &commit).await;
            self.note("branch alone", end);
            let name = format!("tags/{}", self.named(TAG_ALONE));
            let end = self.alone(Step::Tag, &name, &commit).await;
            self.note("tag alone", end);
            let end = self.tap(&commit).await;
            self.note("tap", end);
        } else {
            self.open(&after_sync, "`sync` failed");
        }
        let end = self.issue().await;
        self.note("issue", end);
        let end = self.intake().await;
        self.note("intake", end);
        let end = self.clean().await;
        self.note("clean", end);
    }
}

/// Try every step. It is an error unless each was proved, with all of them shown.
pub async fn prove(client: &Client, repo: &str) -> Result<Done> {
    let mut proof = Proof {
        client,
        repo,
        stamp: utc_stamp(client.now()).to_ascii_lowercase(),
        ends: Vec::new(),
    };
    proof.run().await;
    let ends = &proof.ends;
    let row =
        |(part, end): &(&str, End)| json!({ "part": part, "end": end.word(), "text": end.text() });
    let value = json!({ "repo": repo, "parts": ends.iter().map(row).collect::<Vec<_>>() });
    let text: String = ends
        .iter()
        .map(|(part, end)| format!("{:<10}  {part}: {}\n", end.word(), end.text()))
        .collect();
    let open = ends
        .iter()
        .filter(|(_, end)| !matches!(end, End::Proved(_)));
    match open.count() {
        0 => Ok(Done::new(value, text)),
        n => {
            let why = anyhow::anyhow!("{n} of {} parts were not proved", ends.len());
            Err(WithValue::new(why, value).text(text).into())
        }
    }
}
