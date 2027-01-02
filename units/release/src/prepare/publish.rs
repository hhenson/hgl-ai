//! What a release does once it was let out (hgl-ai#4355; the design on hgl-ai#4341, sections 3,
//! 5 and 6): the tag on the cut, the dry run on it where the list asks for one, the release page
//! where the list has one, and the wait for the workflows that publish. It asks nobody.
//!
//! What follows, from the check of what came out on, is in [`super::outcome`].
//!
//! Each step first reads what GitHub has. What is right is recorded as done, whoever did it.
//! What is missing is made once and read back, what is wrong stops the run. The document is
//! written before each act and after it, so a run that was stopped anywhere goes on from there.
//!
//! A run whose tag was found, with neither the owner's yes nor `approval` `none`, changes nothing
//! on GitHub: it reads each step, and stops at one that is missing there.

use anyhow::{Context as _, Result, bail};
use hgl_ai_kit::{
    HubError, Time,
    clock::{parse_stamp, utc_stamp, whole_second_up},
};
use serde_json::json;

use super::{
    Held, Preparer,
    outcome::{FORGE_TAG, Out, TAP},
    prove::{Looked, earlier},
    question::{RECHECK, is_overridden, remove_step, valid_yes},
    rehearse::{Late, REHEARSAL},
    set_step,
};
use crate::{
    figures::{Approval, Figures},
    list::{Entry, Rehearsal},
    plan,
    redact::line,
    run::{Run, StepState},
    sources::{Publisher, Unanswered, Wrong, wrong},
    waits::{self, Awaited, Refusal, Waits},
};

pub(super) const TAG: &str = "tag";
const VERIFY_TAG: &str = "verify-tag";
const PAGE: &str = "github-release";
const WORKFLOW: &str = "workflow";

/// Why a run does nothing on GitHub, and who does it.
pub(super) const NOT_LET_OUT: &str = "The tag was there already, and this run has neither the owner's yes nor \
                           `approval` `none` that still holds, so it changes nothing on GitHub. The owner's own \
                           release command (hgl-ai#4340) does that step, and then the command goes on";

/// Whether the run may change GitHub: by the owner's yes to this version and commit, or by
/// `approval` `none` with nothing missing.
pub(super) fn is_let_out(run: &Run) -> bool {
    let by_setting = run.approval == Some(Approval::None);
    valid_yes(run) || (by_setting && run.missing.is_empty() && !is_overridden(run))
}

/// The tag of the run, and the cut that it belongs on.
fn target(r: &Entry, run: &Run) -> Result<(String, String)> {
    let version = run.version.as_deref();
    let version = version.ok_or_else(|| wrong("the run has no version"))?;
    let cut = run.commit.clone();
    let cut = cut.ok_or_else(|| wrong("the run has no cut"))?;
    Ok((r.how.tag_of(version), cut))
}

/// What is to be asked of GitHub for a workflow.
enum Want {
    Start,
    /// The failed jobs of this run.
    Again(u64),
}

/// Why nothing more is asked for a workflow: the limit of a refusal is past. It holds also where
/// GitHub would take it now, or does not show the run.
fn expired(f: &Awaited, now: Time) -> Option<String> {
    let refused = f.refused.as_ref()?;
    let (name, why) = (&f.workflow, &refused.why);
    (now >= parse_stamp(&refused.until)?).then(|| {
        format!("GitHub takes no start of the workflow {name}: {why} (tried until the limit)")
    })
}

/// Put how the workflows of one step stand in the place of what was known of them.
fn keep(waits: &mut Waits, step: &str, own: &[Awaited]) {
    waits.awaited.retain(|known| known.step != step);
    waits.awaited.extend_from_slice(own);
}

impl Preparer {
    /// Tag the cut on GitHub. The recheck passed just before, and read the forge, so the copy
    /// has the cut.
    pub(super) async fn make_tag(
        &self,
        r: &Entry,
        held: &mut Held,
        publisher: &dyn Publisher,
    ) -> Result<()> {
        let (tag, cut) = target(r, &held.run)?;
        if !is_let_out(&held.run) {
            return Err(wrong(
                "the run has neither the owner's yes nor `approval` `none`, so it makes no tag",
            ));
        }
        self.begin(held, TAG).await?;
        publisher.put_tag(&r.repo, &tag, &cut).await?;
        self.done(held, TAG, false).await?;
        tracing::info!(repo = %r.repo, %tag, %cut, "tagged on GitHub");
        Ok(())
    }

    /// Take a run that has its tag to its end.
    pub(super) async fn publish(
        &self,
        r: &Entry,
        held: &mut Held,
        figures: &Figures,
    ) -> Result<Option<Time>> {
        let Some(publisher) = self.publisher.as_deref() else {
            return Ok(None);
        };
        // The list can ask for a dry run on the tag after one on the branch passed or was set
        // aside, under the same step name, or name another workflow since. Only a pass of each on
        // the tag counts for it.
        if r.rehearsal == Rehearsal::Tag && held.run.done(REHEARSAL) {
            match waits::of(self.hub.as_ref(), &held.run).await {
                Ok(w) if w.waits.is_rehearsed_on_tag(r) => {}
                Ok(_) => {
                    remove_step(&mut held.value, REHEARSAL);
                    self.save(held).await?;
                }
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(e) => return self.failed(held, REHEARSAL, &e, figures).await,
            }
        }
        let steps = plan::after(r).into_iter().map(|step| step.name);
        let steps: Vec<_> = steps.filter(|step| step != RECHECK).collect();
        loop {
            let Some(step) = steps.iter().find(|step| !held.run.done(step)) else {
                return Ok(None);
            };
            if held.run.done(FORGE_TAG) {
                self.keep_turn(&r.repo);
            }
            let (tag, cut) = match self.before_step(r, held, publisher, step).await {
                Ok(target) => target,
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(e) => {
                    // A failure before a publication check is never eligible for settle.
                    let name = if step.starts_with("check-") {
                        VERIFY_TAG
                    } else {
                        step
                    };
                    return self.failed(held, name, &e, figures).await;
                }
            };
            if held.run.step(VERIFY_TAG).is_some() {
                remove_step(&mut held.value, VERIFY_TAG);
                self.save(held).await?;
            }
            let went = match step.as_str() {
                PAGE => self.page(r, held, publisher, &tag, &cut).await,
                REHEARSAL | WORKFLOW => {
                    self.workflows(r, held, figures, publisher, step, (&tag, &cut))
                        .await
                }
                _ => {
                    let out = Out {
                        r,
                        figures,
                        publisher,
                        step,
                        version: held.run.version.clone().unwrap_or_default(),
                        tag,
                        cut,
                    };
                    self.outcome(&out, held).await
                }
            };
            match went {
                Ok(Looked::On) => {}
                Ok(Looked::Waits(next)) => return Ok(next),
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(e) => return self.failed(held, step, &e, figures).await,
            }
        }
    }

    async fn before_step(
        &self,
        r: &Entry,
        held: &Held,
        publisher: &dyn Publisher,
        step: &str,
    ) -> Result<(String, String)> {
        self.restart(held, step).await?;
        // Nothing goes on for a tag that somebody moved or took away.
        let (tag, cut) = target(r, &held.run)?;
        let at = publisher.tag_at(&r.repo, &tag).await;
        match at.context("the tag on GitHub cannot be read")? {
            Some(at) if at == cut => {}
            Some(at) => {
                return Err(wrong(format!(
                    "the tag {tag} on GitHub is at {at}, not at the cut {cut}"
                )));
            }
            None => bail!("GitHub shows no tag {tag}"),
        }
        Ok((tag, cut))
    }

    /// A step that `again` opened has neither tries nor a limit: its workflows get both anew. This
    /// comes before all that can fail, since a try that failed hides that it was `again`.
    async fn restart(&self, held: &Held, step: &str) -> Result<()> {
        let again = held
            .run
            .step(step)
            .is_some_and(|s| s.state == StepState::Open && s.tries.is_none() && s.until.is_none());
        if !again {
            return Ok(());
        }
        let mut w = waits::of(self.hub.as_ref(), &held.run).await?;
        if step == TAP {
            w.waits.tap = None;
        }
        for f in w.waits.awaited.iter_mut().filter(|f| f.step == step) {
            // What was seen of its run stays the least that counts: a list can be stale.
            *f = Awaited {
                step: step.into(),
                workflow: f.workflow.clone(),
                since: utc_stamp(self.now()),
                run: f.run,
                attempt: f.attempt,
                again: f.run.is_some(),
                replaced: f.replaced,
                ..Awaited::default()
            };
        }
        w.save(self.hub.as_ref()).await?;
        Ok(())
    }

    /// The release page of the tag, with the note.
    async fn page(
        &self,
        r: &Entry,
        held: &mut Held,
        publisher: &dyn Publisher,
        tag: &str,
        cut: &str,
    ) -> Result<Looked> {
        // The tag is right, so a wrong page can be put right on GitHub.
        let mendable = |e: anyhow::Error| -> anyhow::Error {
            match e.is::<Wrong>() {
                true => {
                    let what = format!("{e:#}. Once it is put right there, the command goes on");
                    Late(what).into()
                }
                false => e,
            }
        };
        let repo = r.repo.as_str();
        let is_there = publisher.has_page(repo, tag, cut).await;
        if is_there.map_err(mendable)? {
            let found = held.run.step(PAGE).is_none();
            self.done(held, PAGE, found).await?;
            return Ok(Looked::On);
        }
        if !is_let_out(&held.run) {
            let what = format!("GitHub has no release page of {tag}. {NOT_LET_OUT}");
            return Err(Late(what).into());
        }
        self.begin(held, PAGE).await?;
        let note = held.run.note.clone().unwrap_or_default();
        let made = publisher.make_page(repo, tag, cut, tag, &note).await;
        made.map_err(mendable)?;
        self.done(held, PAGE, false).await?;
        tracing::info!(%repo, %tag, "the release page is on GitHub");
        Ok(Looked::On)
    }

    /// Wait for each workflow of a step on the tag. The dry run is started by the unit, once. The
    /// others are started by the tag, or by the release page where the list has one.
    async fn workflows(
        &self,
        r: &Entry,
        held: &mut Held,
        figures: &Figures,
        publisher: &dyn Publisher,
        step: &str,
        (tag, cut): (&str, &str),
    ) -> Result<Looked> {
        let (hub, repo, now) = (self.hub.as_ref(), r.repo.as_str(), self.now());
        let starts = step == REHEARSAL;
        let event = match (starts, r.github_release) {
            (true, _) => "workflow_dispatch",
            (false, true) => "release",
            (false, false) => "push",
        };
        let is_let_out = is_let_out(&held.run);
        let run_limit = figures.limit(r)?;
        let mut w = waits::of(hub, &held.run).await?;
        let known = |name: &str| {
            let mut known = w.waits.awaited.iter();
            known
                .find(|f| f.step == step && f.workflow == name)
                .cloned()
        };
        let new = |name: &str| Awaited {
            step: step.into(),
            workflow: name.into(),
            since: utc_stamp(now),
            ..Awaited::default()
        };
        let names = r.how.workflows().into_iter();
        let mut own: Vec<Awaited> = names
            .map(|name| known(name).unwrap_or_else(|| new(name)))
            .collect();
        // Its limit counts from the first look, also where that fails.
        keep(&mut w.waits, step, &own);
        w.save(hub).await?;

        // An open step always has its limit: without one it would look like `again`.
        let (mut next, mut until) = (None, None);
        let mut late: Option<String> = None;
        let mut wants = Vec::new();
        // Also one that passed: until the step is done its jobs can run again, or it can be gone.
        for (i, f) in own.iter_mut().enumerate() {
            let name = f.workflow.clone();
            let seen = publisher.run_of(repo, &name, event, tag, cut).await;
            let seen = seen.with_context(|| format!("the workflow {name} cannot be read"))?;
            // A stale page has an earlier run, or an earlier attempt of this one.
            let seen = seen.filter(|run| match f.replaced {
                true => Some(run.id) > f.run,
                false => (Some(run.id), run.attempt) >= (f.run, f.attempt),
            });
            // A list that lacks it is no word that it is gone.
            let is_gone = match f.run.filter(|_| starts && f.again && seen.is_none()) {
                Some(_) if f.replaced => true,
                Some(id) => {
                    let has = publisher.has_run(repo, id).await;
                    !has.with_context(|| format!("the run {id} of {name} cannot be read"))?
                }
                None => false,
            };
            // That can have taken long.
            let now = self.now();
            if std::mem::take(&mut f.passed) && seen.is_none() {
                // It is waited for until it is shown once more.
                f.since = utc_stamp(now);
            }
            if let Some(run) = &seen {
                if f.run != Some(run.id) {
                    (f.run, f.attempt) = (Some(run.id), run.attempt);
                    (f.asked, f.rerun_of, f.refused) = (None, None, None);
                    f.since = utc_stamp(now);
                } else if run.attempt > f.attempt {
                    (f.attempt, f.refused) = (run.attempt, None);
                    f.since = utc_stamp(now);
                }
                f.url = Some(run.url.clone());
                (f.again, f.replaced) = (false, false);
            }
            let since = parse_stamp(&f.since).unwrap_or(now);
            let asked = f.asked.as_deref().and_then(parse_stamp);
            // What was asked for has until then to be shown.
            let shown = asked.map(|asked| asked + figures.start_wait);
            let shown = shown.filter(|shown| *shown > now);
            let over = seen.and_then(|run| run.over);
            let is_missing = f.run.is_none() || is_gone;
            let limit = match is_missing && !starts {
                true => figures.start_wait,
                false => run_limit,
            };
            let limit = whole_second_up(since + limit);
            if !matches!(over, Some(Ok(())))
                && let Some(why) = expired(f, now)
            {
                late.get_or_insert(why);
                continue;
            }
            let refused = f.refused.as_ref().and_then(|r| parse_stamp(&r.until));
            let page = f.url.as_deref().unwrap_or("GitHub shows no run of it");
            let mut wait = |want: Option<Want>| {
                if now >= limit {
                    let after = match is_missing && !starts {
                        true => format!("{}s (`start_wait`)", figures.start_wait.num_seconds()),
                        false => figures.timeout(r).unwrap_or_default().to_owned(),
                    };
                    late.get_or_insert(format!(
                        "the workflow {name} for the tag {tag} is not over after {after}: {page}"
                    ));
                    return;
                }
                earlier(
                    &mut until,
                    refused.map_or(limit, |refused| refused.min(limit)),
                );
                match (want, shown) {
                    (Some(_), Some(shown)) => earlier(&mut next, shown),
                    (Some(want), None) => wants.push((i, want)),
                    (None, _) => {}
                }
            };
            match over {
                Some(Ok(())) => f.passed = true,
                None if is_missing && starts && !is_let_out => {
                    late.get_or_insert(format!(
                        "GitHub shows no dry run of {name} on the tag {tag}. {NOT_LET_OUT}"
                    ));
                }
                None => wait((is_missing && starts).then_some(Want::Start)),
                Some(Err(why)) if !is_let_out => {
                    late.get_or_insert(format!("{why}. {NOT_LET_OUT}"));
                }
                Some(Err(why)) => {
                    let id = f.run.unwrap_or_default();
                    let is_asked = f.rerun_of == Some(f.attempt);
                    if is_asked || f.reruns < figures.reruns {
                        match is_asked {
                            true => wait(Some(Want::Again(id))),
                            // Its limit counts from here.
                            false => {
                                let limit = whole_second_up(now + run_limit);
                                earlier(&mut until, refused.unwrap_or(limit));
                                wants.push((i, Want::Again(id)));
                            }
                        }
                    } else {
                        let version = held.run.version.as_deref().unwrap_or_default();
                        late.get_or_insert(format!(
                            "{why}. Its failed jobs were run again {} times (`reruns` of \
                             [release.prepare]). The command goes on with as many new tries; \
                             `hgl-ai release abandon {repo} {version}` gives the number up for good",
                            f.reruns
                        ));
                    }
                }
            }
        }
        keep(&mut w.waits, step, &own);
        w.save(hub).await?;
        if let Some(late) = late {
            return Err(Late(late).into());
        }

        let passed = own.iter().all(|f| f.passed);
        let shows = |f: &&Awaited| !f.passed || passed;
        let url = own.iter().find(shows).and_then(|f| f.url.clone());
        let found = passed && held.run.step(step).is_none();
        let limit = until.map(utc_stamp);
        self.show(held, step, passed, url, limit, found).await?;
        if passed {
            return Ok(Looked::On);
        }
        for (i, want) in wants {
            // The reads and the writes before it can have taken it past the limit.
            let now = self.now();
            if let Some(why) = expired(&own[i], now) {
                return Err(Late(why).into());
            }
            let before = own[i].clone();
            let f = &mut own[i];
            // Before it is asked: the answer can be lost, and it comes all the same.
            f.asked = Some(utc_stamp(now));
            f.replaced = f.replaced || (matches!(want, Want::Start) && f.run.is_some());
            if matches!(want, Want::Again(_)) && f.rerun_of != Some(f.attempt) {
                (f.reruns, f.rerun_of) = (f.reruns + 1, Some(f.attempt));
                f.since = utc_stamp(now);
            }
            keep(&mut w.waits, step, &own);
            w.save(hub).await?;
            let name = &before.workflow;
            // It holds up to the moment of sending, also past the write above.
            let last = before.refused.as_ref().and_then(|r| parse_stamp(&r.until));
            let (asked, what) = match want {
                Want::Start => {
                    let started = publisher.start_on_tag(repo, name, tag, last).await;
                    (started, "is not started on the tag")
                }
                Want::Again(run) => {
                    let again = publisher.rerun_failed(repo, run, last).await;
                    (again, "failed, and its failed jobs are not run again")
                }
            };
            if let Err(e) = &asked
                && !e.is::<Unanswered>()
            {
                let now = self.now();
                if let Some(why) = expired(&before, now) {
                    own[i] = before;
                    keep(&mut w.waits, step, &own);
                    w.save(hub).await?;
                    return Err(Late(why).into());
                }
                // The first refusal sets the limit, whatever is read well between two of them.
                let until = last.unwrap_or_else(|| whole_second_up(now + figures.retry_for));
                let why = line(&format!("{e:#}"));
                tracing::warn!(%repo, workflow = %name, %why, "tried again later");
                let refused = Some(Refusal {
                    why,
                    until: utc_stamp(until),
                });
                own[i] = Awaited {
                    refused,
                    ..before.clone()
                };
                keep(&mut w.waits, step, &own);
                w.save(hub).await?;
                earlier(&mut next, (now + figures.retry_every).min(until));
                continue;
            }
            if own[i].refused.take().is_some() {
                keep(&mut w.waits, step, &own);
                w.save(hub).await?;
            }
            asked.with_context(|| format!("the workflow {name} {what}"))?;
            tracing::info!(%repo, workflow = %name, %tag, "asked of GitHub");
        }
        earlier(&mut next, self.now() + figures.watch_every);
        if let Some(until) = until {
            earlier(&mut next, until);
        }
        Ok(Looked::Waits(next))
    }

    /// Write down that the step is under way, before it changes anything.
    pub(super) async fn begin(&self, held: &mut Held, step: &str) -> Result<()> {
        if held.run.step(step).is_none() {
            let open = json!({ "state": "open", "at": utc_stamp(self.now()) });
            set_step(&mut held.value, step, open);
            self.save(held).await?;
        }
        Ok(())
    }

    /// `found`: it was there, and the unit did nothing.
    pub(super) async fn done(&self, held: &mut Held, step: &str, found: bool) -> Result<()> {
        let mut done = json!({ "state": "done", "at": utc_stamp(self.now()) });
        if found {
            done["found"] = json!(true);
        }
        set_step(&mut held.value, step, done);
        self.save(held).await
    }
}
