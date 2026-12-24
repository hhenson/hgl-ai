//! `hgl-ai release status`, `plan REPO`, `prepare REPO [VERSION]`, `sync REPO` and
//! `github-proof REPO`. The first two only read; the next two ask the service; the last runs
//! in the unit's login, which has the App's key ([`crate::github::proof`]).

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply,
    clock::whole_second_up,
    command::{Ctx, Done, Usage},
    hub::is_repo,
    settings::parse_duration,
    way::State,
};
use serde_json::json;

use crate::{list::List, plan, status};

const TEXT: &str = "usage: hgl-ai release <serve|status [--wait 10s]|plan REPO\
     |prepare REPO [VERSION] [--wait 15m]|sync REPO [--wait 15m]|github-proof SCRATCH_REPO>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Serve,
    Status {
        /// How long the service has to say how the sync stands.
        wait: Duration,
    },
    Plan(String),
    Prepare {
        repo: String,
        version: Option<String>,
        /// How long the service has to answer. The first run of a repository copies it.
        wait: Duration,
    },
    Sync {
        repo: String,
        /// How long the service has to answer: a request before it can take its time.
        wait: Duration,
    },
    /// Try the App's rights on a scratch repository.
    GithubProof(String),
}

/// Read the arguments. The front passes its group word on, and that word alone is a usage
/// error; the program with no words serves.
pub fn parse(ctx: &Ctx) -> Result<Cmd> {
    let usage = |why: String| -> anyhow::Error { Usage(format!("{why}\n{TEXT}")).into() };
    if ctx.request.is_some() {
        return Err(usage("release takes no --request".into()));
    }
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    match args.strip_prefix(&["release"]).unwrap_or(&args) {
        [] if args.is_empty() => Ok(Cmd::Serve),
        ["serve"] => Ok(Cmd::Serve),
        ["status", rest @ ..] => match words(rest, Duration::seconds(10)).map_err(usage)? {
            (names, wait) if names.is_empty() => Ok(Cmd::Status { wait }),
            _ => Err(usage("status takes no name".into())),
        },
        ["plan", repo] if is_repo(repo) => Ok(Cmd::Plan((*repo).to_owned())),
        ["plan", _] => Err(usage("REPO is not a repository name".into())),
        ["plan"] => Err(usage("plan needs a repository".into())),
        ["prepare", rest @ ..] => prepare_words(rest).map_err(usage),
        ["sync", rest @ ..] => match words(rest, Duration::minutes(15)).map_err(usage)? {
            (names, wait) if names.len() == 1 && is_repo(names[0]) => {
                let repo = names[0].to_owned();
                Ok(Cmd::Sync { repo, wait })
            }
            _ => Err(usage("sync needs one repository".into())),
        },
        ["github-proof", repo] if is_repo(repo) => Ok(Cmd::GithubProof((*repo).to_owned())),
        ["github-proof", ..] => Err(usage("github-proof needs a scratch repository".into())),
        [] => Err(usage("release needs a command".into())),
        _ => Err(usage("unknown command".into())),
    }
}

/// The names among the words, and `--wait` or else its default.
fn words<'a>(words: &[&'a str], wait: Duration) -> Result<(Vec<&'a str>, Duration), String> {
    let mut wait = wait;
    let mut names = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if *word == "--wait" {
            let given = words.next().and_then(|w| parse_duration(w));
            wait = given
                .and_then(|d| Duration::from_std(d).ok())
                .filter(|d| (Duration::seconds(1)..=Duration::days(1)).contains(d))
                .ok_or("--wait needs a duration from 1s to 1d")?;
        } else if word.starts_with('-') {
            return Err("unknown option".into());
        } else {
            names.push(*word);
        }
    }
    Ok((names, wait))
}

fn prepare_words(rest: &[&str]) -> Result<Cmd, String> {
    let (names, wait) = words(rest, Duration::minutes(15))?;
    let (repo, version) = match names[..] {
        [repo] => (repo, None),
        [repo, version] => (repo, Some(version.to_owned())),
        _ => return Err("prepare needs a repository, and at most a version".into()),
    };
    if !is_repo(repo) {
        return Err("REPO is not a repository name".into());
    }
    let repo = repo.to_owned();
    Ok(Cmd::Prepare {
        repo,
        version,
        wait,
    })
}

/// Ask the service for a run. It publishes nothing.
pub async fn prepare(
    hub: &dyn Hub,
    repo: &str,
    version: Option<&str>,
    wait: Duration,
) -> Result<Done> {
    let mut body = json!({ "action": "prepare", "repo": repo });
    if let Some(version) = version {
        body["version"] = json!(version);
    }
    ask(hub, body, wait, "a run is prepared").await
}

/// Ask the service to sync a repository now. It changes nothing but `main` on one side.
pub async fn sync(hub: &dyn Hub, repo: &str, wait: Duration) -> Result<Done> {
    let body = json!({ "action": "sync", "repo": repo });
    ask(hub, body, wait, "the sync has started").await
}

/// One `req.release.run`, with what its `accepted` means.
async fn ask(hub: &dyn Hub, body: serde_json::Value, wait: Duration, means: &str) -> Result<Done> {
    let repo = body["repo"].as_str().unwrap_or_default().to_owned();
    let until = whole_second_up(hub.clock().now() + wait);
    let answer = hub.request(Draft::new("req.release.run", body), until);
    let Answer::Reply(m) = answer.await? else {
        bail!(
            "no answer in {}s; `hgl-ai release status` says what has started",
            wait.num_seconds()
        );
    };
    let (_, reply) = Reply::of(&m.body).context("the answer is no reply")?;
    if reply.state == State::Refused {
        bail!("refused: {}", reply.reason.unwrap_or_default());
    }
    let text = format!("{repo}: {means}; `hgl-ai release status` shows it\n");
    Ok(Done::new(
        json!({ "repo": repo, "state": reply.state }),
        text,
    ))
}

/// By the list alone: no hub and no settings.
pub fn plan(list: &List, repo: &str) -> Result<Done> {
    let (value, text) = plan::plan(list, repo).ok_or_else(|| {
        anyhow!("{repo} is not in the release list, so it is neither released nor synced")
    })?;
    Ok(Done::new(value, text))
}

/// The runs are on the hub. How the sync stands only the service knows, so it is asked, and
/// the runs are shown also where it does not answer.
pub async fn status(hub: &dyn Hub, list: &List, wait: Duration) -> Result<Done> {
    let synced = status::synced(hub, wait).await;
    status::status(hub, list, &synced).await
}
