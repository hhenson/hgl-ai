//! What a release does on GitHub before anything is published (hgl-ai#4353; the design on
//! hgl-ai#4341, section 3): GitHub's `main` is brought up to the cut, and the release's
//! workflows run on the branch `release/VERSION` there, at the cut. From a branch they publish
//! nothing, which is theirs to hold and is not checked here.
//!
//! A workflow that fails is a cause like a proof that fails: it gets one issue, and the run
//! goes on once the same run passes, or once the issue is closed. With a landing after the cut
//! that is a new cut, and without one the workflow is started again at the same commit.

use anyhow::{Context as _, Result};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp, whole_second_up};
use serde_json::json;

use super::{
    Held, Preparer,
    prove::{Closer, Looked, Missing, earlier, note},
    set_step,
};
use crate::{
    figures::Figures,
    list::{Entry, Rehearsal as Kind},
    redact::line,
    run::StepState,
    sources::{Seen, Unanswered, wrong},
    sync::Since,
    waits::{self, Flow, Rehearsal, Stage},
};

pub(super) const SYNC: &str = "sync";
pub(super) const REHEARSAL: &str = "rehearsal";

/// The steps of a release on GitHub before the question, in their order.
pub fn steps(r: &Entry) -> &'static [&'static str] {
    match r.rehearsal {
        Kind::Branch => &[SYNC, REHEARSAL],
        // One that needs the tag comes after it.
        Kind::Tag | Kind::None => &[SYNC],
    }
}

/// A workflow is over its limit, or GitHub has what a person can put right: `again` goes on.
#[derive(Debug)]
pub(super) struct Late(pub(super) String);

impl std::fmt::Display for Late {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Late {}

/// The key of a workflow's cause. The key of an issue takes plain characters alone.
fn key_of(workflow: &str) -> String {
    let plain = |c: char| if c.is_ascii_alphanumeric() { c } else { ' ' };
    let words: String = workflow.chars().map(plain).collect();
    let words: Vec<_> = words.split_whitespace().collect();
    let words = words.join("-").to_lowercase();
    format!("{REHEARSAL}:{}", words.get(..60).unwrap_or(&words))
}

impl Preparer {
    /// Bring GitHub's `main` up to the cut, by the sync. One that went past it is as good.
    pub(super) async fn on_github(
        &self,
        r: &Entry,
        held: &mut Held,
        figures: &Figures,
    ) -> Result<Looked> {
        let (hub, repo) = (self.hub.as_ref(), r.repo.as_str());
        let cut = held.run.commit.clone();
        let cut = cut.ok_or_else(|| wrong("the run has no cut"))?;
        let mut w = waits::of(hub, &held.run).await?;
        let is_there = self.github.on_main(repo, &cut).await;
        let is_there = is_there.context("GitHub's main cannot be read")?;
        let was = self.asked_sync(repo, &cut);
        if is_there {
            w.waits.notes.retain(|n| n.step != SYNC);
            w.save(hub).await?;
            let mut done = json!({ "state": "done", "at": utc_stamp(self.now()) });
            if held.run.step(SYNC).is_none() {
                done["found"] = json!(true);
            }
            set_step(&mut held.value, SYNC, done);
            self.save(held).await?;
            return Ok(Looked::On);
        }
        let stands = match (&self.syncer, was) {
            (Some(syncer), Some(asked)) => syncer.since(repo, asked),
            _ => Since::Unasked,
        };
        let asked = match (stands, &self.syncer) {
            // Another sync would do nothing: GitHub may show it at a later try.
            (Since::Passed, _) => {
                anyhow::bail!("the sync passed, and GitHub's main does not hold the cut {cut}");
            }
            (Since::Open | Since::Stopped, _) => Ok(()),
            (Since::Unasked, None) => Err("this service has no sync".to_owned()),
            (Since::Unasked, Some(syncer)) => syncer
                .ask(repo)
                .map(|asked| self.set_sync(repo, Some((cut.clone(), asked)))),
        };
        w.waits.notes.retain(|n| n.step != SYNC);
        if let Err(why) = asked {
            self.set_sync(repo, None);
            let reason = format!("GitHub's main does not hold the cut, and {why}.");
            let stop = Some(("setting", "release.sync.serves"));
            w.waits.notes.push(note(SYNC, reason, stop));
        }
        w.save(hub).await?;
        self.open(held, SYNC).await?;
        // The end of the sync wakes the runs. Without the setting this looks for it.
        let unset = !w.waits.notes.is_empty();
        Ok(Looked::Waits(
            unset.then(|| self.now() + figures.retry_every),
        ))
    }

    /// Run the release's workflows on the branch, and wait for them.
    pub(super) async fn rehearse(
        &self,
        r: &Entry,
        held: &mut Held,
        figures: &Figures,
    ) -> Result<Looked> {
        let (hub, repo) = (self.hub.as_ref(), r.repo.as_str());
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let cut = held.run.commit.clone();
        let cut = cut.ok_or_else(|| wrong("the run has no cut"))?;
        let version = held.run.version.as_deref();
        let version = version.context("the run has no version")?;
        let branch = format!("release/{version}");
        let mut w = waits::of(hub, &held.run).await?;
        if let Some(after) = w.waits.after.as_ref().filter(|after| **after != cut) {
            self.fetched(repo).await?;
            let line = forge.line(repo, &cut).await?;
            if !line.iter().any(|l| l.commit == *after) {
                // It was stopped between the two writes of a new cut.
                self.cut_anew(r, held).await?;
                return Ok(Looked::On);
            }
        }
        let mut of = w.waits.rehearsal.take().filter(|of| of.cut == cut);
        let of = of.get_or_insert_with(|| Rehearsal {
            cut: cut.clone(),
            ..Rehearsal::default()
        });
        let known = std::mem::take(&mut of.flows);
        of.flows = r
            .how
            .workflows()
            .iter()
            .map(|name| {
                let known = known.iter().find(|flow| flow.workflow == **name);
                known.cloned().unwrap_or_else(|| Flow {
                    workflow: (*name).to_owned(),
                    ..Flow::default()
                })
            })
            .collect();

        let mut next = None;
        if let Some(after) = self
            .closed(repo, &cut, &mut w, of, figures, &mut next)
            .await?
        {
            w.waits.after = Some(after);
            w.save(hub).await?;
            self.cut_anew(r, held).await?;
            return Ok(Looked::On);
        }

        // What GitHub has.
        let mut missing = Vec::new();
        for flow in of.flows.iter_mut().filter(|f| f.state != Stage::Passed) {
            let workflow = flow.workflow.clone();
            let newest = github.rehearsal(repo, &workflow, &branch, &cut).await;
            let newest = newest.context("the rehearsal cannot be read")?;
            // One that failed before this run came here is no word on it.
            let after = *flow.after.get_or_insert(match &newest {
                Some(run) if matches!(run.over, Some(Err(_))) => run.id,
                _ => 0,
            });
            let newest = newest.filter(|run| run.id > after);
            let known = flow.run.unwrap_or_default();
            let Some(run) = newest.filter(|run| run.id >= known) else {
                // A stale page changes neither the failure nor its pending filing.
                if flow.state == Stage::Failed {
                    let key = key_of(&workflow);
                    let cause = w.waits.causes.iter().find(|c| c.key == key);
                    let cause = cause.context("a failed workflow has no cause")?;
                    missing.push(failed(&workflow, &branch, cause.what.clone()));
                }
                continue;
            };
            (flow.run, flow.url) = (Some(run.id), Some(line(&run.url)));
            flow.state = match run.over {
                None => Stage::Open,
                Some(Ok(())) => Stage::Passed,
                Some(Err(why)) => {
                    let what = format!("the rehearsal on GitHub failed: {}", line(&why));
                    missing.push(failed(&workflow, &branch, what));
                    Stage::Failed
                }
            };
        }
        let now = self.now();
        let is_open = |flow: &Flow| flow.state == Stage::Open;
        let any = of.flows.iter().any(is_open);
        // A step that `again` opened has neither, and its limit counts from there.
        let again = held
            .run
            .step(REHEARSAL)
            .filter(|s| s.state == StepState::Open && s.tries.is_none() && s.until.is_none());
        let again = again.and_then(|s| parse_stamp(s.at.as_deref()?));
        let since = of.since.as_deref().and_then(parse_stamp);
        let since = since.map_or(now, |since| again.map_or(since, |again| since.max(again)));
        of.since = any.then(|| utc_stamp(since));
        let limit = whole_second_up(since + figures.limit(r)?);

        // Each cause that is gone or new.
        for flow in &of.flows {
            let key = key_of(&flow.workflow);
            let at = w.waits.causes.iter().position(|c| c.key == key);
            match (flow.state, at) {
                (Stage::Passed, Some(at)) => {
                    let cause = w.waits.causes.remove(at);
                    if let (Some(issue), None) = (cause.issue, &cause.ended)
                        && !w.waits.words.contains(&issue)
                    {
                        w.waits.words.push(issue);
                    }
                }
                (Stage::Failed, at) => {
                    let m = missing.iter().find(|m| m.key == key);
                    let m = m.context("a failed workflow has no cause")?;
                    match at {
                        Some(at) => w.waits.causes[at].what.clone_from(&m.what),
                        None => w.waits.causes.push(self.cause(m)),
                    }
                }
                _ => {}
            }
        }
        let late = of.flows.iter().find(|f| is_open(f) && now >= limit);
        let late = late.map(|flow| {
            let page = flow.url.as_deref().unwrap_or("GitHub shows no run of it");
            let (name, limit) = (&flow.workflow, figures.timeout(r).unwrap_or_default());
            Late(format!(
                "the workflow {name} on {branch} is not over after {limit}: {page}"
            ))
        });
        w.waits.rehearsal = Some(of.clone());
        w.save(hub).await?;
        let mut step = REHEARSAL;
        self.file_issues(&held.run, &mut w, &missing, figures, &mut step)
            .await?;
        if let Some(late) = late {
            return Err(late.into());
        }

        // Start what is not there.
        for at in 0..of.flows.len() {
            let flow = &of.flows[at];
            if !is_open(flow) || flow.run.is_some() {
                continue;
            }
            let shown = flow.asked.as_deref().and_then(parse_stamp);
            let shown = shown.map(|asked| asked + figures.start_wait);
            if let Some(shown) = shown.filter(|shown| *shown > now) {
                earlier(&mut next, shown);
                continue;
            }
            // The push is from the copy, which can be a new one.
            self.fetched(repo).await?;
            let made = github.branch(repo, &branch, &cut).await;
            made.with_context(|| format!("the branch {branch} is not at the cut on GitHub"))?;
            // Before it is started: its answer can be lost, and the run is there all the same.
            of.flows[at].asked = Some(utc_stamp(now));
            w.waits.rehearsal = Some(of.clone());
            w.save(hub).await?;
            let workflow = of.flows[at].workflow.clone();
            if let Err(e) = github.rehearse(repo, &workflow, &branch).await {
                if !e.is::<Unanswered>() {
                    of.flows[at].asked = None;
                    w.waits.rehearsal = Some(of.clone());
                    w.save(hub).await?;
                }
                return Err(e.context(format!("the workflow {workflow} is not started")));
            }
            tracing::info!(%repo, %workflow, %branch, "rehearsed on GitHub");
        }

        let passed = of.flows.iter().all(|f| f.state == Stage::Passed);
        let shows = |flow: &&Flow| flow.state != Stage::Passed || passed;
        let url = of.flows.iter().find(shows).and_then(|f| f.url.clone());
        if any {
            earlier(&mut next, now + figures.watch_every);
            earlier(&mut next, limit);
        }
        let until = any.then(|| utc_stamp(limit));
        self.show(held, REHEARSAL, passed, url, until, false)
            .await?;
        Ok(match passed {
            true => Looked::On,
            false => Looked::Waits(next),
        })
    }

    /// Read the forge anew, which brings the copy up to it.
    async fn fetched(&self, repo: &str) -> Result<Seen> {
        let seen = self.forge.look(repo).await;
        seen.context("the forge cannot be read")
    }

    /// Look into each issue of a failed workflow that has ended. The landing after the cut that
    /// may be its mend, or else the workflow is to be started again.
    async fn closed(
        &self,
        repo: &str,
        cut: &str,
        w: &mut waits::Held,
        of: &mut Rehearsal,
        figures: &Figures,
        next: &mut Option<hgl_ai_kit::Time>,
    ) -> Result<Option<String>> {
        let is_ended = |c: &waits::Cause| c.step == REHEARSAL && c.ended.is_some();
        if !w.waits.causes.iter().any(is_ended) {
            return Ok(None);
        }
        let forge = self.forge.as_ref();
        let seen = self.fetched(repo).await?;
        let main = forge.line(repo, &seen.main).await?;
        let at = main.iter().position(|l| l.commit == *cut);
        let at = at.ok_or_else(|| wrong("the cut is not on the forge's main"))?;
        let rows = self.rows(repo).await?;
        let mut closer = None;
        for cause in std::mem::take(&mut w.waits.causes) {
            let ended = cause.ended.clone().filter(|_| is_ended(&cause));
            let (Some(ended), Some(issue)) = (ended, cause.issue) else {
                w.waits.causes.push(cause);
                continue;
            };
            let after = &main[at + 1..];
            let found = self.closer(&rows, after, issue, &ended, &cause, figures);
            match found.await? {
                Closer::At(n) => closer = closer.max(Some(at + 1 + n)),
                Closer::Until(until) => {
                    earlier(next, until);
                    w.waits.causes.push(cause);
                }
                Closer::Nothing => {
                    let failed = |f: &&mut Flow| {
                        f.state == Stage::Failed && key_of(&f.workflow) == cause.key
                    };
                    if let Some(flow) = of.flows.iter_mut().find(failed) {
                        *flow = Flow {
                            after: flow.run.or(flow.after),
                            workflow: std::mem::take(&mut flow.workflow),
                            ..Flow::default()
                        };
                        of.since = None;
                    }
                }
            }
        }
        Ok(closer.map(|at| main[at].commit.clone()))
    }

    /// Write how a step's workflows stand into the run, if that has changed. `found`: they had
    /// passed before the run came to them.
    pub(super) async fn show(
        &self,
        held: &mut Held,
        name: &str,
        passed: bool,
        url: Option<String>,
        until: Option<String>,
        found: bool,
    ) -> Result<()> {
        let (state, word) = match passed {
            true => (StepState::Done, "done"),
            false => (StepState::Open, "open"),
        };
        let old = held.run.step(name);
        if old.is_some_and(|s| {
            s.state == state && s.tries.is_none() && s.url == url && s.until == until
        }) {
            return Ok(());
        }
        let mut step = json!({ "state": word, "at": utc_stamp(self.now()) });
        for (key, value) in [("url", url), ("until", until)] {
            if let Some(value) = value {
                step[key] = json!(value);
            }
        }
        if found {
            step["found"] = json!(true);
        }
        set_step(&mut held.value, name, step);
        self.save(held).await
    }
}

fn failed(workflow: &str, branch: &str, what: String) -> Missing {
    Missing {
        key: key_of(workflow),
        step: REHEARSAL,
        what,
        issue: None,
        title: "the rehearsal on GitHub failed".into(),
        body: format!(
            "The workflow `{workflow}` ran on GitHub's branch `{branch}`, from which it publishes \
             nothing. Where a change mends it, land that with this issue as its task. Where none \
             is needed, close this issue: the workflow is then started again at the same commit. \
             Its failed jobs can also be run again on that page, and count once it passes."
        ),
        never: false,
        landing: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_has_plain_characters_alone() {
        let of = |name: &str| key_of(name);
        assert_eq!(of("Release bundles"), "rehearsal:release-bundles");
        assert_eq!(
            of("Build, test, and publish Python distributions"),
            "rehearsal:build-test-and-publish-python-distributions"
        );
        assert_eq!(of(&"é x".repeat(90)).len(), "rehearsal:".len() + 60);
    }
}
