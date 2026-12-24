//! `hgl-ai release github-proof REPO`: whether the App may do on GitHub what the unit will
//! ask of it. GitHub's documentation names the right for each call; here each call is made
//! once, on a scratch repository, with the token of its own step. It is the owner's or the
//! operator's to run, since it needs the App's key.
//!
//! Every name in it is new, so a run that was stopped is simply run again.

use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{
    clock::utc_stamp,
    command::{Done, WithValue},
};
use serde_json::{Value, json};

use super::{Client, Method, Put, Session, Step, app::Rights};
use crate::redact::line;

const WORKFLOW: &str = "hgl-ai-proof.yml";

/// To open the pull request that `tap` merges. In the tap a workflow opens it, so no step
/// of the unit has this right.
const OPEN: &[(&str, &str)] = &[("contents", "read"), ("pull_requests", "write")];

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
            false => format!("and more than the unit uses: {}", list(more)),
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
        let name = format!("refs/tags/narrow-{}", self.stamp);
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
        ensure!(seen.main == main, "main moved while the proof ran");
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
        let name = format!("release/proof-{}", self.stamp);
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
        let name = format!("proof-{}", self.stamp);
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

    async fn tap(&self, main: &str) -> Result<(String, String)> {
        let name = format!("proof-tap-{}", self.stamp);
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
        Ok((name, format!("pull request {number} was merged at {head}")))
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

    /// Take away what the proof made beside `main`. What is not there is gone.
    async fn clean(&self, tag: Option<&str>, branches: &[String]) -> Result<((), String)> {
        let page = self.step(Step::Page).await?;
        if let Some(tag) = tag
            && let Some(made) = page.get(&["releases", "tags", tag], &[]).await?
        {
            let id = made["id"].as_u64().context("a release page has no id")?;
            page.write(Method::DELETE, &["releases", &id.to_string()], &Value::Null)
                .await?;
        }
        let tags = self.step(Step::Tag).await?;
        let names = branches.iter().map(|b| format!("heads/{b}"));
        let names: Vec<_> = names.chain(tag.map(|t| format!("tags/{t}"))).collect();
        for name in &names {
            if tags.at(name).await?.is_some() {
                let path = [&["git", "refs"][..], &super::ref_parts(name)?].concat();
                tags.write(Method::DELETE, &path, &Value::Null).await?;
            }
        }
        Ok(((), "the branches, the tag and its page are gone".into()))
    }

    async fn run(&mut self) {
        let end = self.rights().await;
        self.note("rights", end);
        let end = self.read().await;
        let after_read = [
            "narrow",
            "sync",
            "bypass",
            "branch",
            "start",
            "watch",
            "tag",
            "tag starts",
            "page",
            "tap",
            "issue",
        ];
        let Some(main) = self.note("read", end) else {
            return self.open(&after_read, "`read` failed");
        };
        let end = self.narrow(&main).await;
        self.note("narrow", end);
        let end = self.sync(&main).await;
        let mut branches = Vec::new();
        let mut made = None;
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
                branches.push(branch);
            } else {
                self.open(&["start", "watch"], "`branch` failed");
            }
            let end = self.tag(&commit).await;
            made = self.note("tag", end);
            if let Some(tag) = &made {
                let end = self.tag_starts(tag, &commit).await;
                self.note("tag starts", end);
                let end = self.page(tag, &commit).await;
                self.note("page", end);
            } else {
                self.open(&["tag starts", "page"], "`tag` failed");
            }
            let end = self.tap(&commit).await;
            branches.extend(self.note("tap", end));
        } else {
            self.open(&after_read[2..10], "`sync` failed");
        }
        let end = self.issue().await;
        self.note("issue", end);
        let end = self.clean(made.as_deref(), &branches).await;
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
