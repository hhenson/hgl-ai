//! `hgl-ai release status`: the run and the sync of each repository, and every stop with its
//! reason and the command for it (design/v3/3-contracts.md, "What stalls a release or a sync").

use std::fmt::Write as _;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, HubError, Reply,
    clock::whole_second_up,
    command::{Done, WithValue},
    hub::is_id,
    way::{Check, Level, SKIP},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    cut,
    figures::Approval,
    intake,
    list::{List, Names},
    prepare::{IDLE, START, Waiver, waits_of},
    redact::line,
    run::{self, Doc, Need, ProofState, Run, State, StepState},
    sync::CHECK,
    waits::{self, Waits},
    way::typed,
};

/// What keeps a run from going on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Stall {
    pub step: String,
    pub reason: String,
    /// Absent: a person has to put something right first, and `reason` says what.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Where neither the unit nor an agent mends it.
    #[serde(skip)]
    pub alert: Option<Alert>,
}

/// What `evt.release.stopped` knows a stop by (hgl-ai#4564).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Alert {
    /// The run's own `stop`, with its id and time.
    Stopped {
        id: Option<String>,
        at: String,
    },
    /// The id of the build or the test run.
    NotRun(String),
    Need(Need),
    /// The commit of the landing.
    NoReceipt(String),
    /// A document of the run that cannot be read, which `of` names.
    Unread(&'static str),
    /// Another cause, and what it names. It may go by itself.
    Other {
        cause: String,
        of: String,
        /// The last look did not come to it.
        kept: bool,
    },
}

impl Stall {
    fn new(step: &str, reason: impl Into<String>, command: Option<String>) -> Self {
        Self {
            step: step.into(),
            reason: reason.into(),
            command,
            alert: None,
        }
    }

    fn alert(self, alert: Option<Alert>) -> Self {
        Self { alert, ..self }
    }
}

const ASKS: &str = "The command asks the owner to approve the release without it";

/// The stop of a run whose document cannot be read. `published`: the release already has a
/// delivered `evt.release.published` on the hub or its final forge tag at the cut.
pub fn unread_run(repo: &str, value: &Value, why: &anyhow::Error, published: bool) -> Stall {
    if published || run::is_tagged_on_forge(repo, value) {
        let reason = format!(
            "The run cannot be read: {why:#}. The release is already published, so it cannot be \
             abandoned: repair the document so the service can finish publication."
        );
        return Stall::new("run", reason, None);
    }
    if run::may_have_tag(value) && !run::is_foreign(repo, value) {
        let reason = format!(
            "The run cannot be read: {why:#}. If the release is not already published on the \
             forge, the command ends it, and the next `prepare` begins anew. A number that it says \
             was abandoned and that cannot be read is not kept."
        );
        return Stall::new("run", reason, Some(run::way_past(repo, value)));
    }
    let reason = format!(
        "The run cannot be read: {why:#}. The command ends it, and the next `prepare` begins \
         anew. A number that it says was abandoned and that cannot be read is not kept."
    );
    Stall::new("run", reason, Some(run::way_past(repo, value)))
}

/// Before what the check of a repository says beside [`unnamed`].
pub const ALSO: &str = ". Also, ";

/// That the settings do not name the repository.
pub fn unnamed(repo: &str) -> String {
    format!("`serves` of [release.prepare] does not name {repo}")
}

/// Every stop of a run: the one that it recorded, then what it waits for. A run that is
/// over has none. `waits`: an error is why they cannot be read.
pub fn stalls(run: &Run, waits: &Result<Waits>, list: &List) -> Vec<Stall> {
    if run.state.over() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(stop) = &run.stop {
        let (id, at) = (stop.id.clone(), stop.at.clone());
        let command = stop
            .command
            .clone()
            .filter(|cmd| !(run.done("forge-tag") && cmd.starts_with("hgl-ai release abandon ")));
        let stall = Stall::new(&stop.step, &stop.reason, command);
        out.push(stall.alert(Some(Alert::Stopped { id, at })));
        let settle = Waiver::Settle {
            step: &stop.step,
            run: Some(&run.id),
        };
        if list
            .release(&run.repo)
            .is_some_and(|r| settle.steps(r, run, waits.as_ref().ok()).is_ok())
        {
            let command = format!(
                "hgl-ai release override settle {} {} --run {} --reason REASON",
                run.repo, stop.step, run.id
            );
            out.push(Stall::new(
                &stop.step,
                "If this check cannot be made, set it aside for this run.",
                Some(command),
            ));
        }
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
            let own = &run.repo;
            let ends = format!("hgl-ai release withdraw {own}");
            let then = list.release(own).and_then(cut::moves);
            let then = then.unwrap_or_default();
            let stall = if listed {
                let what = format!(
                    "{what} If it never will be, land another one in its place{then}: `{ends}` \
                     then lets the next `prepare` cut there."
                );
                let command = format!("hgl-ai release {verb} {repo}");
                Stall::new("needs", what, Some(command))
            } else {
                let what = format!(
                    "{what} The release list does not send {repo} to GitHub. Land another one in \
                     its place{then}. The command then lets the next `prepare` cut there."
                );
                Stall::new("needs", what, Some(ends))
            };
            stall.alert(Some(Alert::Need(need.clone())))
        }));
    }
    if run.state != State::Preparing {
        if let Err(why) = waits {
            if run.done("forge-tag") {
                let what = format!(
                    "What the run waits for is not known: {why:#}. The release is already tagged \
                     on the forge, so it cannot be abandoned: repair the waits document so the \
                     service can finish publication."
                );
                let stall = Stall::new("waits", what, None);
                out.push(stall.alert(Some(Alert::Unread("waits"))));
                return out;
            }
            let ends = match run.step("tag").is_some() {
                true => {
                    let version = run.version.as_deref().unwrap_or("VERSION");
                    format!("hgl-ai release abandon {} {version}", run.repo)
                }
                false => format!("hgl-ai release withdraw {}", run.repo),
            };
            if run.stop.as_ref().and_then(|stop| stop.command.as_ref()) != Some(&ends) {
                let what = format!(
                    "What the run waits for is not known: {why:#}. The command ends the run, and \
                     the next `prepare` begins anew."
                );
                let stall = Stall::new("waits", what, Some(ends));
                out.push(stall.alert(Some(Alert::Unread("waits"))));
            }
            return out;
        }
        let retrying = run
            .steps
            .iter()
            .any(|s| matches!(s.state, StepState::Open | StepState::Stopped));
        if run.state == State::Publishing
            && run.step("tag").is_none()
            && !retrying
            && let Some(recheck) = run.step("recheck").filter(|s| s.state == StepState::Done)
            && out.is_empty()
        {
            let looked = recheck.at.as_deref().unwrap_or("a time that is not known");
            let waived = run.override_id.is_some()
                || !run.missing.is_empty()
                || run.steps.iter().any(|s| s.state == StepState::SetAside);
            let has_yes = run
                .answer
                .as_ref()
                .is_some_and(|a| a.choice == crate::run::Choice::Yes);
            let lead = if waived {
                format!("The recheck passed with waived items at {looked} (after the owner's yes)")
            } else {
                let how = match (has_yes, run.approval) {
                    (true, _) | (false, Some(Approval::Owner)) => " (after the owner's yes)",
                    (false, Some(Approval::None)) => " (with `approval` `none`)",
                    (false, None) => "",
                };
                format!("Every check held at {looked}{how}")
            };
            let what = format!(
                "{lead}, and the run is ready to publish: the service makes the tag next. If the \
                 run stays here, the service is down. The owner's own release command (hgl-ai#4340) \
                 does it then, and the service goes on from the tag; or end the run with the \
                 command."
            );
            let alert = Alert::Other {
                cause: "not_served".into(),
                of: "tag".into(),
                kept: false,
            };
            let ends = format!("hgl-ai release withdraw {}", run.repo);
            out.push(Stall::new("tag", what, Some(ends)).alert(Some(alert)));
        }
        return out;
    }
    let none = Waits::default();
    let waits = match waits {
        Ok(waits) => waits,
        // Nobody knows then what holds the run, also where every step is done.
        Err(why) => {
            let ends = format!("hgl-ai release withdraw {}", run.repo);
            // The run may have stopped at that already.
            if run.stop.as_ref().and_then(|stop| stop.command.as_ref()) != Some(&ends) {
                let what = format!(
                    "What the run waits for is not known: {why:#}. The command ends the run, and \
                     the next `prepare` begins anew."
                );
                let stall = Stall::new("waits", what, Some(ends));
                out.push(stall.alert(Some(Alert::Unread("waits"))));
            }
            &none
        }
    };
    let publish = run.commit.as_ref().map(|c| {
        let repo = &run.repo;
        format!("hgl-ai release override publish {repo} {c} --reason REASON")
    });
    let issue_of = |key: &str| {
        let cause = waits.causes.iter().find(|cause| cause.key == key)?;
        let (repo, issue) = (&run.repo, cause.issue?);
        Some(match cause.ended {
            None => format!(" Issue {repo}#{issue} asks for it."),
            Some(_) => format!(" Issue {repo}#{issue}, which asked for it, is closed."),
        })
    };
    if !run.done("proof") {
        out.extend(run.proofs.iter().filter_map(|proof| {
            let on = &proof.platform;
            let issue = issue_of(&format!("proof:{on}")).unwrap_or_default();
            let (reason, command) = match proof.state {
                // One that is open, or whose fresh attempt is, ends by itself.
                ProofState::Open | ProofState::Passed | ProofState::Replaced => return None,
                ProofState::Failed => (
                    format!("The proof on {on} failed.{issue} {ASKS}."),
                    publish.clone(),
                ),
                ProofState::NotRun if proof.status.is_some() => (
                    format!("The commit status for {on} is missing.{issue} {ASKS}."),
                    publish.clone(),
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
            let not_run = proof.state == ProofState::NotRun && proof.status.is_none();
            let id = proof.run.as_ref().or(proof.build.as_ref());
            let alert = id.filter(|_| not_run).cloned().map(Alert::NotRun);
            Some(Stall::new("proof", reason, command).alert(alert))
        }));
    }
    let waived = |step: &str| {
        run.step(step)
            .is_some_and(|s| s.state == StepState::SetAside)
    };
    for step in ["reviews", "blockers", "rehearsal"] {
        if waived(step) {
            continue;
        }
        let causes = waits.causes.iter().filter(|cause| cause.step == step);
        let (named, unnamed): (Vec<_>, Vec<_>) = causes.partition(|cause| cause.issue.is_some());
        for cause in named {
            let issue = match step {
                "blockers" => {
                    let n = cause.issue.unwrap_or_default();
                    format!(" It is {}#{n}.", run.repo)
                }
                // It may be closed, and it has no second one.
                _ => {
                    let n = cause.issue.unwrap_or_default();
                    format!(" Its issue is {}#{n}.", run.repo)
                }
            };
            let stands = cause.stands.as_ref().filter(|s| !s.is_empty());
            let stands = stands.map(|s| format!(" {s}.")).unwrap_or_default();
            let what = format!("{}.{issue}{stands} {ASKS}.", cause.what);
            let landing = cause.key.strip_prefix("review:").filter(|_| cause.never);
            let alert = landing.map(|commit| Alert::NoReceipt(commit.into()));
            out.push(Stall::new(step, what, publish.clone()).alert(alert));
        }
        if let Some(first) = unnamed.first() {
            let more = match unnamed.len() - 1 {
                0 => String::new(),
                n => format!(", and {n} more"),
            };
            let what = format!(
                "{}{more}: no issue yet, since `max_issues` of [release.prepare] are open or \
                 the forge has not taken it. {ASKS}.",
                first.what
            );
            out.push(Stall::new(step, what, publish.clone()));
        }
    }
    let notes = waits.notes.iter().filter(|n| !waived(&n.step));
    out.extend(notes.map(|note| {
        let alert = note.stop.clone();
        let kept = note.kept;
        let alert = alert.map(|(cause, of)| Alert::Other { cause, of, kept });
        Stall::new(&note.step, &note.reason, None).alert(alert)
    }));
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
    let open = run.proofs.iter().filter(|p| p.state == ProofState::Open);
    for proof in open.filter(|_| run.state == State::Preparing) {
        let by = match (&proof.run, &proof.build, &proof.status) {
            (Some(id), ..) => format!("the test run {id}"),
            (None, Some(id), _) => format!("the build {id}"),
            (None, None, Some(context)) => format!("the commit status {}", line(context)),
            (None, None, None) => "a build that is not asked for yet".into(),
        };
        writeln!(text, "  proof on {}: waits for {by}", proof.platform).unwrap();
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

/// How the sync of each repository stands, by the checks of the service's `health`; or why
/// that is not known.
pub type Synced = Result<Vec<Check>, String>;

/// Ask the service, `wait` at most.
pub async fn synced(hub: &dyn Hub, wait: Duration) -> Synced {
    let ask = async {
        let until = whole_second_up(hub.clock().now() + wait);
        let asked = Draft::new("req.release.health", json!({}));
        let Answer::Reply(m) = hub.request(asked, until).await? else {
            bail!("the service did not answer in {}s", wait.num_seconds());
        };
        let (_, reply) = Reply::of(&m.body).context("its answer is no reply")?;
        let checks = reply.value.unwrap_or_default()["checks"].take();
        serde_json::from_value(checks).context("its answer is no health")
    };
    ask.await
        .map_err(|e: anyhow::Error| line(&format!("{e:#}")))
}

/// The repository's `approval` setting in force, from the service's `prepare` check.
fn approval_of(repo: &str, synced: &Synced) -> Option<(String, Option<&'static str>)> {
    let checks = synced.as_ref().ok()?;
    let check = checks.iter().find(|c| c.name == "prepare")?;
    if check.detail.contains("No table has been read yet") {
        return Some((
            "not known: no [release.prepare] has been read yet".into(),
            None,
        ));
    }
    let rest = check.detail.split_once("approval: ")?.1;
    let part = rest.split_once(';').map_or(rest, |(part, _)| part);
    for item in part.split(", ") {
        if let Some((name, mode)) = item.split_once(' ')
            && name == repo
        {
            return match mode {
                "none" => Some(("none".into(), Some("none"))),
                "owner" => Some(("owner".into(), Some("owner"))),
                _ => None,
            };
        }
    }
    None
}

/// The line of one repository, its row, and the stop where it has one.
fn sync_of(repo: &str, synced: &Synced) -> (String, Value, Option<Stall>) {
    let checks = match synced {
        Ok(checks) => checks,
        Err(_) => return ("not known, see below".into(), Value::Null, None),
    };
    let named = |c: &&Check| c.name.strip_prefix(CHECK) == Some(repo);
    let Some(check) = checks.iter().find(named) else {
        let none = "not synced: `serves` of [release.sync] does not name it";
        return (none.into(), Value::Null, None);
    };
    let row = json!({ "level": check.level, "detail": check.detail });
    match check.level {
        Level::Ok => (line(&check.detail), row, None),
        _ => {
            let stall = Stall::new("sync", &check.detail, check.fix.clone());
            ("stopped".into(), row, Some(stall))
        }
    }
}

/// What the service says of the runs of one repository that their documents do not: that none
/// could be started, that the settings do not name it, or that the intake from GitHub stopped. Of one that is `open` the first is
/// from before it: another run is not tried beside it.
fn started(repo: &str, open: bool, synced: &Synced) -> Vec<Stall> {
    let checks = synced.iter().flatten().filter(|c| c.level != Level::Ok);
    let of = |check: &Check| {
        let named = |prefix: &str| check.name.strip_prefix(prefix) == Some(repo);
        let step = [(START, "start"), (IDLE, "run"), (intake::CHECK, "intake")];
        let (prefix, step) = step.into_iter().find(|(prefix, _)| named(prefix))?;
        if open && prefix == START {
            return None;
        }
        Some(Stall::new(step, &check.detail, check.fix.clone()))
    };
    checks.filter_map(of).collect()
}

/// What the service says of a repository with a run that the settings do not name, after that:
/// why no look comes to its end, where that is so too. `None`: it does not say that they do not.
fn idle<'a>(repo: &str, synced: &'a Synced) -> Option<Option<&'a str>> {
    let mut checks = synced.iter().flatten();
    checks.find_map(|c| {
        if c.level == Level::Ok || c.name.strip_prefix(IDLE) != Some(repo) {
            return None;
        }
        // The same check can say the other alone.
        let (_, rest) = c.detail.split_once(&unnamed(repo))?;
        Some(rest.split_once(ALSO).map(|(_, also)| also))
    })
}

/// Whether the service's health check for `repo` already reports that the run is published and
/// cannot be abandoned.
fn idle_published(repo: &str, synced: &Synced) -> bool {
    synced.iter().flatten().any(|c| {
        c.level != Level::Ok
            && c.name.strip_prefix(IDLE) == Some(repo)
            && c.fix.is_none()
            && c.detail.contains("cannot be abandoned")
    })
}

/// Whether `value` (an unreadable run document of `repo`) has a delivered `evt.release.published`
/// event on the hub by its saved event id in `doc.release.waits.REPO`.
async fn has_delivered_event(hub: &dyn Hub, repo: &str, value: &Value) -> Result<bool> {
    if run::is_foreign(repo, value) {
        return Ok(false);
    }
    let Some(id) = run::id_of(value) else {
        return Ok(false);
    };
    let Some(event) = waits::published_event(hub, repo, id).await? else {
        return Ok(false);
    };
    match hub.fetch(&event).await {
        Ok(Some(m)) => Ok(m.env.kind == "evt.release.published"
            && m.env
                .about
                .as_ref()
                .and_then(|a| a.repo.as_deref())
                .is_none_or(|of| of == repo)),
        Ok(None) | Err(HubError::Denied { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// A message that the service cannot get past, which holds every later one.
#[derive(Debug, Serialize)]
struct Stuck {
    /// Absent: `reason` is all that the service said.
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    reason: String,
    command: String,
}

/// By the kit's check `messages`, whose `detail` alone has the id: "cannot get past ID: WHY".
fn stuck(synced: &Synced) -> Option<Stuck> {
    let mut checks = synced.iter().flatten();
    let check = checks.find(|c| c.name == "messages" && c.level != Level::Ok)?;
    let said = check.detail.strip_prefix("cannot get past ");
    let said = said.and_then(|said| said.split_once(": "));
    let (message, reason) = match said.filter(|(id, _)| is_id(id)) {
        Some((id, why)) => (Some(id.to_owned()), why),
        None => (None, check.detail.as_str()),
    };
    let id = message.as_deref().map_or("MESSAGE".into(), typed);
    Some(Stuck {
        command: format!("hgl-ai release override {SKIP} {id} --reason REASON"),
        reason: line(reason),
        message,
    })
}

/// Every repository of the list, in its order, first those that are released, then any
/// other that has a run. A run that cannot be read is named with the others shown, and the
/// command fails.
pub async fn status(hub: &dyn Hub, list: &List, synced: &Synced) -> Result<Done> {
    narrowed(hub, list, synced, None).await
}

/// [`status`] of `only` this repository, where one is given. It fails where that is neither in
/// the list nor has a run. A message that the service cannot get past is named also then: it
/// holds this repository too.
pub async fn narrowed(
    hub: &dyn Hub,
    list: &List,
    synced: &Synced,
    only: Option<&str>,
) -> Result<Done> {
    let released = list.releases.iter().map(|r| &r.repo);
    let all = released.chain(list.sync.iter().map(|s| &s.repo));
    let mut repos: Vec<Result<String, String>> = all.map(|r| Ok(r.clone())).collect();
    for other in run::repos(hub).await? {
        if !repos.contains(&other) {
            repos.push(other);
        }
    }
    if let Some(only) = only {
        repos.retain(|repo| repo.as_deref() == Ok(only));
        ensure!(
            !repos.is_empty(),
            "{only} is not in the release list, and it has no run"
        );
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
        let released = list.release(&repo).is_some();
        let listed = released || list.synced(&repo).is_some();
        let mut row = json!({ "repo": repo, "listed": listed, "run": Value::Null, "stops": [] });
        let (mut open, mut unread_idle) = (false, false);
        write!(text, "{}: ", line(&repo)).unwrap();
        if !listed {
            text.push_str("(not in the release list) ");
        }
        match run::of(hub, &repo).await? {
            None if listed && !released => text.push_str("only synced\n"),
            None => text.push_str("no run yet\n"),
            Some(Doc {
                value,
                run: Ok(run),
                ..
            }) => {
                // The run is shown without them where they cannot be read.
                let waits = match waits_of(hub, &run).await {
                    Err(e) if e.is::<HubError>() => return Err(e),
                    Err(e) => {
                        writeln!(text, "what it waits for cannot be read: {e:#}").unwrap();
                        unread.push(repo.clone());
                        Err(e)
                    }
                    waits => waits,
                };
                open = !run.state.over();
                let stops = stalls(&run, &waits, list);
                text.push_str(&describe(&run));
                text.push_str(&render(&stops));
                row["run"] = value;
                row["stops"] = json!(stops);
            }
            Some(Doc {
                value, run: Err(e), ..
            }) => {
                writeln!(text, "the run cannot be read: {e:#}").unwrap();
                let published =
                    has_delivered_event(hub, &repo, &value).await? || idle_published(&repo, synced);
                let mut stall = unread_run(&repo, &value, &e, published);
                // One stop, by the document as it is now.
                if let Some(also) = idle(&repo, synced) {
                    unread_idle = true;
                    write!(stall.reason, " {} either.", unnamed(&repo)).unwrap();
                    if let Some(also) = also {
                        write!(stall.reason, " Also, {}.", line(also)).unwrap();
                    }
                }
                let stops = [stall];
                text.push_str(&render(&stops));
                row["stops"] = json!(stops);
                row["error"] = json!(format!("{e:#}"));
                unread.push(repo.clone());
            }
        }
        let mut stops = started(&repo, open, synced);
        if unread_idle {
            stops.retain(|stop| stop.step != "run");
        }
        text.push_str(&render(&stops));
        let shown = row["stops"].as_array_mut().expect("an array");
        shown.extend(stops.iter().map(|stop| json!(stop)));
        if released && let Some((said, mode)) = approval_of(&repo, synced) {
            writeln!(text, "  approval: {}", line(&said)).unwrap();
            row["approval"] = mode.map_or(Value::Null, |m| json!(m));
        }
        if listed {
            let (said, sync, stall) = sync_of(&repo, synced);
            writeln!(text, "  sync: {said}").unwrap();
            row["sync"] = sync;
            if let Some(stall) = stall {
                text.push_str(&render(std::slice::from_ref(&stall)));
                let stops = row["stops"].as_array_mut().expect("an array");
                stops.push(json!(stall));
            }
        }
        rows.push(row);
    }
    let mut value = json!({ "releases": rows });
    if let Some(stuck) = stuck(synced) {
        let id = stuck.message.as_deref().unwrap_or("a message");
        let (reason, command) = (&stuck.reason, &stuck.command);
        writeln!(
            text,
            "The service cannot get past {id}, which holds every later message: {reason}"
        )
        .unwrap();
        writeln!(text, "    {command}").unwrap();
        value["stuck"] = json!(stuck);
    }
    if let Err(why) = synced {
        writeln!(text, "How the sync stands is not known: {why}").unwrap();
        value["sync_unknown"] = json!(why);
    }
    if unread.is_empty() {
        return Ok(Done::new(value, text));
    }
    let names: Vec<String> = unread.iter().map(|name| line(name)).collect();
    let error = anyhow!("a run cannot be read: {}", names.join(", "));
    Err(WithValue::new(error, value).text(text).into())
}
