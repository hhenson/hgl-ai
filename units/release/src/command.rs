//! `hgl-ai release status`, `plan REPO`, `prepare REPO [VERSION]` and `github-proof REPO`.
//! The first two only read; the third asks the service; the last runs in the unit's login,
//! which has the App's key ([`crate::github::proof`]).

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

const TEXT: &str = "usage: hgl-ai release <serve|status|plan REPO|prepare REPO [VERSION] [--wait 15m]\
     |github-proof SCRATCH_REPO>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Serve,
    Status,
    Plan(String),
    Prepare {
        repo: String,
        version: Option<String>,
        /// How long the service has to answer. The first run of a repository copies it.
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
        ["status"] => Ok(Cmd::Status),
        ["plan", repo] if is_repo(repo) => Ok(Cmd::Plan((*repo).to_owned())),
        ["plan", _] => Err(usage("REPO is not a repository name".into())),
        ["plan"] => Err(usage("plan needs a repository".into())),
        ["prepare", rest @ ..] => prepare_words(rest).map_err(usage),
        ["github-proof", repo] if is_repo(repo) => Ok(Cmd::GithubProof((*repo).to_owned())),
        ["github-proof", ..] => Err(usage("github-proof needs a scratch repository".into())),
        [] => Err(usage("release needs a command".into())),
        _ => Err(usage("unknown command".into())),
    }
}

fn prepare_words(words: &[&str]) -> Result<Cmd, String> {
    let mut wait = Duration::minutes(15);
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
    let until = whole_second_up(hub.clock().now() + wait);
    let answer = hub.request(Draft::new("req.release.run", body), until);
    let Answer::Reply(m) = answer.await? else {
        bail!(
            "no answer in {}s; `hgl-ai release status` says whether a run has started",
            wait.num_seconds()
        );
    };
    let (_, reply) = Reply::of(&m.body).context("the answer is no reply")?;
    if reply.state == State::Refused {
        bail!("refused: {}", reply.reason.unwrap_or_default());
    }
    let text = format!("{repo}: a run is prepared; `hgl-ai release status` shows it\n");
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

pub async fn status(hub: &dyn Hub, list: &List) -> Result<Done> {
    status::status(hub, list).await
}
