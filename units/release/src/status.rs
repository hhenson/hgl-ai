//! `hgl-ai release status`: the run of each repository, and every stop with its reason and
//! the command for it (design/v3/3-contracts.md, "What stalls a release or a sync").

use std::fmt::Write as _;

use anyhow::{Result, anyhow};
use hgl_ai_kit::{
    Hub,
    command::{Done, WithValue},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    list::{List, Names},
    redact::line,
    run::{self, Doc, ProofState, Run, State, StepState},
};

/// What keeps a run from going on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Stall {
    pub step: String,
    pub reason: String,
    /// Absent: a person has to put something right first, and `reason` says what.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl Stall {
    fn new(step: &str, reason: impl Into<String>, command: Option<String>) -> Self {
        Self {
            step: step.into(),
            reason: reason.into(),
            command,
        }
    }
}

/// Every stop of a run: the one that it recorded, then what it waits for. A run that is
/// over has none.
pub fn stalls(run: &Run, list: &List) -> Vec<Stall> {
    if run.state.over() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(stop) = &run.stop {
        out.push(Stall::new(&stop.step, &stop.reason, stop.command.clone()));
    }
    if let Some(issue) = run.issue
        && !run.done("version")
        && run.state == State::Preparing
    {
        out.push(Stall::new(
            "version",
            format!(
                "Issue {}#{issue} asks for the version, which has not landed. The command ends the run instead.",
                run.repo
            ),
            Some(format!("hgl-ai release withdraw {}", run.repo)),
        ));
    }
    if !run.done("needs") {
        out.extend(run.needs.iter().flatten().filter(|n| !n.met).map(|need| {
            let (repo, value) = (&need.repo, &need.value);
            let (what, verb, listed) = match need.names {
                Names::Release => (
                    format!("The release {value} of {repo} is not published."),
                    "prepare",
                    list.release(repo).is_some(),
                ),
                Names::Commit => (
                    format!("The commit {value} of {repo} is not on GitHub's main."),
                    "sync",
                    list.to_github(repo),
                ),
            };
            if listed {
                let command = format!("hgl-ai release {verb} {repo}");
                Stall::new("needs", what, Some(command))
            } else {
                let what = format!("{what} The release list does not send {repo} to GitHub.");
                Stall::new("needs", what, None)
            }
        }));
    }
    if run.state == State::Preparing && !run.done("proof") {
        out.extend(run.proofs.iter().filter_map(|proof| {
            let on = &proof.platform;
            let (reason, command) = match proof.state {
                // One that is open, or whose fresh attempt is, ends by itself.
                ProofState::Open | ProofState::Passed | ProofState::Replaced => return None,
                ProofState::Failed => (
                    format!("The proof on {on} failed. The command asks the owner without it."),
                    run.commit.as_ref().map(|c| {
                        format!(
                            "hgl-ai release override publish {} {c} --reason REASON",
                            run.repo
                        )
                    }),
                ),
                ProofState::NotRun => (
                    format!("The proof on {on} was not run."),
                    match (&proof.run, &proof.build) {
                        (Some(id), _) => Some(format!("hgl-ai test again {id}")),
                        (None, Some(id)) => Some(format!("hgl-ai build again {id}")),
                        (None, None) => None,
                    },
                ),
            };
            Some(Stall::new("proof", reason, command))
        }));
    }
    out
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The run in one line, then its open step and its question.
fn describe(run: &Run) -> String {
    let mut text = run.state.word().to_owned();
    if let Some(version) = &run.version {
        write!(text, " {version}").unwrap();
    }
    if let Some(commit) = &run.commit {
        write!(text, " at {}", short(commit)).unwrap();
    }
    match &run.ended_at {
        Some(at) => write!(text, ", ended {at}").unwrap(),
        None => write!(text, ", since {}", run.started_at).unwrap(),
    }
    if let Some(reason) = &run.reason {
        write!(text, ": {}", line(reason)).unwrap();
    }
    text.push('\n');
    if run.state.over() {
        return text;
    }
    if let Some(since) = &run.since {
        let (tag, n) = (line(&since.tag), run.changes.len());
        let landings = if n == 1 { "landing" } else { "landings" };
        writeln!(text, "  since {tag}: {n} {landings}").unwrap();
    }
    if let Some(step) = run.steps.iter().find(|s| s.state == StepState::Open) {
        write!(text, "  at step {}", line(&step.name)).unwrap();
        if let Some(tries) = step.tries {
            write!(text, ", tries: {tries}").unwrap();
        }
        if let Some(until) = &step.until {
            write!(text, ", until {until}").unwrap();
        }
        if let Some(url) = &step.url {
            write!(text, ", {}", line(url)).unwrap();
        }
        text.push('\n');
    }
    if let Some(question) = &run.question {
        match &question.withdrawn {
            Some(w) => {
                let reason = line(&w.reason);
                writeln!(text, "  question {} withdrawn: {reason}", question.id).unwrap();
            }
            None if run.state == State::Asked => {
                writeln!(text, "  waits for the owner's answer to {}", question.id).unwrap();
            }
            None => {}
        }
    }
    for missing in &run.missing {
        writeln!(text, "  goes without: {}", line(missing)).unwrap();
    }
    text
}

fn render(stalls: &[Stall]) -> String {
    let mut text = String::new();
    for stall in stalls {
        writeln!(text, "  stop at {}: {}", stall.step, line(&stall.reason)).unwrap();
        match &stall.command {
            Some(command) => writeln!(text, "    {}", line(command)).unwrap(),
            None => text.push_str("    no command: put right what the reason names first\n"),
        }
    }
    text
}

/// Every repository of the list, in its order, then any other that has a run. A run that
/// cannot be read is named with the others shown, and the command fails.
pub async fn status(hub: &dyn Hub, list: &List) -> Result<Done> {
    let mut repos: Vec<Result<String, String>> =
        list.releases.iter().map(|r| Ok(r.repo.clone())).collect();
    for other in run::repos(hub).await? {
        if !repos.contains(&other) {
            repos.push(other);
        }
    }
    let (mut rows, mut text, mut unread) = (Vec::new(), String::new(), Vec::new());
    for repo in repos {
        let repo = match repo {
            Ok(repo) => repo,
            Err(key) => {
                writeln!(text, "{}: not the key of a repository", line(&key)).unwrap();
                rows.push(json!({ "key": key, "error": "not the key of a repository" }));
                unread.push(key);
                continue;
            }
        };
        let listed = list.release(&repo).is_some();
        let mut row = json!({ "repo": repo, "listed": listed, "run": Value::Null, "stops": [] });
        write!(text, "{}: ", line(&repo)).unwrap();
        if !listed {
            text.push_str("(not in the release list) ");
        }
        match run::of(hub, &repo).await? {
            None => text.push_str("no run yet\n"),
            Some(Doc {
                value,
                run: Ok(run),
                ..
            }) => {
                let stops = stalls(&run, list);
                text.push_str(&describe(&run));
                text.push_str(&render(&stops));
                row["run"] = value;
                row["stops"] = json!(stops);
            }
            Some(Doc { run: Err(e), .. }) => {
                writeln!(text, "the run cannot be read: {e:#}").unwrap();
                row["error"] = json!(format!("{e:#}"));
                unread.push(repo);
            }
        }
        rows.push(row);
    }
    let value = json!({ "releases": rows });
    if unread.is_empty() {
        return Ok(Done::new(value, text));
    }
    let names: Vec<String> = unread.iter().map(|name| line(name)).collect();
    let error = anyhow!("a run cannot be read: {}", names.join(", "));
    Err(WithValue::new(error, value).text(text).into())
}
