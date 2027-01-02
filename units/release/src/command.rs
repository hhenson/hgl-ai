//! `hgl-ai release status [REPO]`, `intake [REPO]`, `plan REPO`, `prepare REPO [VERSION]`,
//! `sync REPO`, `again REPO`, `withdraw REPO`, `abandon REPO VERSION`, `override`
//! ([`crate::way`]), `github-proof REPO` and `hosted STEP`. The first three only read; `github-proof`
//! runs in the unit's login, which has the App's key ([`crate::github::proof`]), and `hosted` in the
//! workflow on GitHub ([`crate::hosted`]). The others ask the service.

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

use crate::{
    hosted::Step,
    list::List,
    plan, run, status,
    way::{self, Order},
};

const TEXT: &str = "usage: hgl-ai release <serve|status [REPO] [--wait 10s] [--json]\
     |intake [REPO] [--json]|plan REPO\
     |prepare REPO [VERSION] [--wait 15m]|sync REPO [--wait 15m]|again REPO [--wait 15m]\
     |withdraw REPO [--reason REASON] [--wait 15m]\
     |abandon REPO VERSION [--reason REASON] [--wait 15m]|override [WAY ITEM ...]\
     |github-proof SCRATCH_REPO\
     |hosted <plan|verify|publish|formula --out FILE|package TARGET|tap>>";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Serve,
    Status {
        /// Only this one. `None`: every repository.
        repo: Option<String>,
        /// How long the service has to say how the sync stands.
        wait: Duration,
    },
    /// What was taken in from GitHub, of one repository or of all.
    Intake(Option<String>),
    Plan(String),
    Prepare {
        repo: String,
        version: Option<String>,
        /// How long the service has to answer. External reads run beside the messages and settle
        /// on the kit's retry interval (30s by default), so `--wait` should allow at least one
        /// retry interval; the default is 15m.
        wait: Duration,
    },
    Sync {
        repo: String,
        /// How long the service has to answer: a request before it can take its time.
        wait: Duration,
    },
    Act(Act),
    /// The ways of `override`.
    Ways,
    Override(Order),
    /// Try the App's rights on a scratch repository.
    GithubProof(String),
    /// A step of the workflow on GitHub.
    Hosted(Step),
}

/// `again`, `withdraw` or `abandon`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Act {
    pub action: &'static str,
    pub repo: String,
    /// Of `abandon`.
    pub version: Option<String>,
    pub reason: Option<String>,
    /// How long the service has to answer: a look at a run before it can take its time.
    pub wait: Duration,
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
        ["status", rest @ ..] => {
            let (names, wait) = words(rest, Duration::seconds(10)).map_err(usage)?;
            let repo = one_or_all("status", &names).map_err(usage)?;
            Ok(Cmd::Status { repo, wait })
        }
        ["intake", rest @ ..] => one_or_all("intake", rest).map(Cmd::Intake).map_err(usage),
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
        ["again", rest @ ..] => act_words("again", rest).map_err(usage),
        ["withdraw", rest @ ..] => act_words("withdraw", rest).map_err(usage),
        ["abandon", rest @ ..] => act_words("abandon", rest).map_err(usage),
        ["override"] => Ok(Cmd::Ways),
        ["override", rest @ ..] => way::parse(rest).map(Cmd::Override),
        ["github-proof", repo] if is_repo(repo) => Ok(Cmd::GithubProof((*repo).to_owned())),
        ["github-proof", ..] => Err(usage("github-proof needs a scratch repository".into())),
        ["hosted", rest @ ..] => Step::parse(rest).map(Cmd::Hosted).ok_or_else(|| {
            usage("hosted needs one of its steps, with what it takes and no more".into())
        }),
        [] => Err(usage("release needs a command".into())),
        _ => Err(usage("unknown command".into())),
    }
}

/// The one repository that a view is narrowed to, or `None` for all.
fn one_or_all(command: &str, names: &[&str]) -> Result<Option<String>, String> {
    match names {
        // A repository name can begin so, and an option that is not known is none.
        _ if names.iter().any(|name| name.starts_with('-')) => Err("unknown option".into()),
        [] => Ok(None),
        [repo] if is_repo(repo) => Ok(Some((*repo).to_owned())),
        [_] => Err("REPO is not a repository name".into()),
        _ => Err(format!("{command} takes at most one repository")),
    }
}

/// The names among the words, and `--wait` or else its default.
fn words<'a>(words: &[&'a str], wait: Duration) -> Result<(Vec<&'a str>, Duration), String> {
    let mut wait = wait;
    let mut names = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if *word == "--wait" {
            wait = duration(words.next().copied().unwrap_or_default())?;
        } else if word.starts_with('-') {
            return Err("unknown option".into());
        } else {
            names.push(*word);
        }
    }
    Ok((names, wait))
}

/// What `--wait` takes.
pub(crate) fn duration(word: &str) -> Result<Duration, String> {
    parse_duration(word)
        .and_then(|d| Duration::from_std(d).ok())
        .filter(|d| (Duration::seconds(1)..=Duration::days(1)).contains(d))
        .ok_or_else(|| "--wait needs a duration from 1s to 1d".into())
}

fn act_words(action: &'static str, rest: &[&str]) -> Result<Cmd, String> {
    let (mut rest, mut reason) = (rest.to_vec(), None);
    if let Some(at) = rest.iter().position(|word| *word == "--reason") {
        if action == "again" {
            return Err("again takes no --reason".into());
        }
        let given = rest.get(at + 1).filter(|r| !r.trim().is_empty());
        reason = Some((*given.ok_or("--reason needs a text")?).to_owned());
        rest.drain(at..at + 2);
    }
    let (names, wait) = words(&rest, Duration::minutes(15))?;
    let (repo, version) = match (action, &names[..]) {
        ("abandon", [repo, version]) => (*repo, Some((*version).to_owned())),
        ("abandon", _) => return Err("abandon needs a repository and its version".into()),
        (_, [repo]) => (*repo, None),
        _ => return Err(format!("{action} needs one repository")),
    };
    if !is_repo(repo) {
        return Err("REPO is not a repository name".into());
    }
    Ok(Cmd::Act(Act {
        action,
        repo: repo.to_owned(),
        version,
        reason,
        wait,
    }))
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

/// Ask the service to take the open run past its stop, or to end it. It names the run that is
/// there now and its version, so that a request which comes late acts on no other.
pub async fn act(hub: &dyn Hub, act: &Act) -> Result<Done> {
    let repo = &act.repo;
    let Some(doc) = run::of(hub, repo).await? else {
        bail!("{repo} has no run");
    };
    let own = run::version_of(&doc.value);
    let mut body = json!({ "action": act.action, "repo": repo, "run": run::handle(&doc) });
    for (key, word) in [
        ("version", act.version.as_deref().or(own)),
        ("reason", act.reason.as_deref()),
    ] {
        if let Some(word) = word {
            body[key] = json!(word);
        }
    }
    let means = match &act.version {
        Some(version) => format!("the run is over, and {version} is never used again"),
        None if act.action == "again" => "the run goes on".into(),
        None => "the run is withdrawn".into(),
    };
    ask(hub, body, act.wait, &means).await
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
/// the runs are shown also where it does not answer. `repo`: only this one.
pub async fn status(
    hub: &dyn Hub,
    list: &List,
    repo: Option<&str>,
    wait: Duration,
) -> Result<Done> {
    let synced = status::synced(hub, wait).await;
    status::narrowed(hub, list, &synced, repo).await
}
