//! The two overrides of an open release. Bind each request to the revision it saw before
//! writing the run. A redelivery can finish that write or recognize it by the step's id.

use anyhow::Result;
use hgl_ai_kit::{Hub, HubError, clock::utc_stamp, hub::Revision, way::Changed};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Held, Preparer, RECHECK, TAG, publish::is_let_out, set_step};
use crate::{
    list::{Entry, Rehearsal},
    plan,
    run::{self, Run, State, StepState},
    waits::{self, REHEARSAL, Waits},
};

#[derive(Clone, Copy)]
pub enum Waiver<'a> {
    Publish(&'a str),
    Settle { step: &'a str, run: Option<&'a str> },
}

impl Waiver<'_> {
    /// `waits`: what the run waits for. `None`: it cannot be read, so no dry run on the tag counts.
    pub(crate) fn steps(
        self,
        r: &Entry,
        run: &Run,
        waits: Option<&Waits>,
    ) -> Result<Vec<String>, String> {
        match self {
            Self::Publish(head) => {
                if run.state != State::Preparing
                    || run.commit.as_deref() != Some(head)
                    || run.version.is_none()
                    || run.step(TAG).is_some()
                    || run.answer.is_some()
                    || run.question.as_ref().is_some_and(|q| q.withdrawn.is_none())
                {
                    return Err("no release is being prepared at that commit".into());
                }
                if !run.done("version") || !run.done("needs") {
                    return Err("the version and dependencies must be ready first".into());
                }
                let mut steps = Vec::new();
                for step in &run.steps {
                    let eligible = matches!(step.name.as_str(), "proof" | "reviews" | "blockers")
                        || (step.name == REHEARSAL && r.rehearsal == Rehearsal::Branch);
                    if eligible && matches!(step.state, StepState::Open | StepState::Stopped) {
                        steps.push(step.name.clone());
                    }
                }
                if steps.is_empty() || run.stop.as_ref().is_some_and(|s| !steps.contains(&s.step)) {
                    return Err("no unfinished proof, review, blocker check or branch rehearsal holds this run".into());
                }
                Ok(steps)
            }
            Self::Settle {
                step,
                run: expected,
            } => {
                if expected.is_some_and(|id| id != run.id) {
                    return Err("the repository has another run now".into());
                }
                if run.state != State::Publishing
                    || !is_let_out(run)
                    || run.step(TAG).is_none_or(|s| s.state != StepState::Done)
                {
                    return Err("the release needs its tag and the required approval first".into());
                }
                // In an earlier run a moved tag could stop the current check with abandon.
                if run
                    .stop
                    .as_ref()
                    .and_then(|s| s.command.as_deref())
                    .is_some_and(|cmd| cmd.starts_with("hgl-ai release abandon "))
                {
                    return Err("the release must be abandoned".into());
                }
                let on_tag = waits.is_some_and(|w| w.is_rehearsed_on_tag(r));
                let next = plan::after(r).into_iter().find(|s| match s.name.as_str() {
                    RECHECK => false,
                    // Nothing of the branch fulfills a newly required tag rehearsal.
                    REHEARSAL => !run.done(REHEARSAL) || !on_tag,
                    _ => !run.done(&s.name),
                });
                if !step.starts_with("check-")
                    || next.is_none_or(|s| s.name != step)
                    || run.stop.as_ref().is_none_or(|s| s.step != step)
                    || run.step(step).is_none_or(|s| s.state != StepState::Stopped)
                {
                    return Err("the release has not stopped at that publication check".into());
                }
                Ok(vec![step.to_owned()])
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Pending {
    at: Revision,
    steps: Vec<String>,
    done: bool,
}

fn key(id: &str) -> String {
    format!("doc.release.waiver.{id}")
}

// A restart can come between writing the run and recording success. Preserve that evidence
// before a new cut or run replaces the steps.
pub(super) async fn remember(hub: &dyn Hub, run: &Run) -> Result<()> {
    for step in &run.steps {
        if step.state == StepState::SetAside
            && let Some(id) = &step.override_id
        {
            let key = key(id);
            if let Some(doc) = hub.doc_get(&key).await?
                && doc.value["done"] == false
            {
                let mut value = doc.value;
                value["done"] = json!(true);
                hub.doc_update(&key, value, doc.revision).await?;
            }
        }
    }
    Ok(())
}

impl Preparer {
    pub async fn waive(
        &self,
        id: &str,
        repo: &str,
        waiver: Waiver<'_>,
    ) -> Result<Result<Changed, String>> {
        let _turn = self.take(repo).await;
        let hub = self.hub.as_ref();
        let key = key(id);
        let prior = hub.doc_get(&key).await?;
        let done = |steps| {
            Ok(Ok(Changed {
                set_aside: steps,
                ..Changed::default()
            }))
        };
        let pending = if let Some(doc) = prior {
            let saved: Pending = serde_json::from_value(doc.value)?;
            if saved.done {
                return done(saved.steps);
            }
            Some((saved, doc.revision))
        } else {
            None
        };
        let Some(doc) = run::of(hub, repo).await? else {
            return Ok(Err("the repository has no release run".into()));
        };
        let Ok(run) = doc.run else {
            return Ok(Err("the release run cannot be read".into()));
        };
        let waits = match waits::of(hub, &run).await {
            Ok(held) => Some(held.waits),
            Err(e) if e.is::<HubError>() => return Err(e),
            Err(_) => None,
        };
        let steps = || {
            let r = self.released(repo)?;
            waiver.steps(r, &run, waits.as_ref())
        };
        let (mut saved, revision) = match pending {
            Some((saved, revision)) => {
                // The release list may have changed between deliveries.
                if saved.at == doc.revision && steps().as_ref() != Ok(&saved.steps) {
                    return Ok(Err("the release no longer permits this override".into()));
                }
                (saved, revision)
            }
            None => {
                let steps = match steps() {
                    Ok(steps) => steps,
                    Err(why) => return Ok(Err(why)),
                };
                let saved = Pending {
                    at: doc.revision,
                    steps,
                    done: false,
                };
                let revision = hub.doc_create(&key, json!(saved)).await?;
                (saved, revision)
            }
        };
        if saved.at == doc.revision {
            let mut held = Held {
                value: doc.value,
                run,
                revision: doc.revision,
            };
            let at = utc_stamp(self.now());
            for name in &saved.steps {
                let mut step = json!({"state":"set_aside", "at":at, "override":id});
                if let Some(url) = held.run.step(name).and_then(|s| s.url.as_ref()) {
                    step["url"] = json!(url);
                }
                set_step(&mut held.value, name, step);
            }
            if matches!(waiver, Waiver::Publish(_)) {
                held.value["override"] = json!(id);
                // Recheck replaces these with the current details before asking.
                held.value["missing"] = json!(saved.steps);
            }
            held.value.as_object_mut().unwrap().remove("stop");
            self.save(&mut held).await?;
        } else if !saved.steps.iter().all(|s| {
            run.step(s)
                .is_some_and(|s| s.override_id.as_deref() == Some(id))
        }) {
            return Ok(Err(
                "the release changed before the override took effect".into()
            ));
        }
        self.wake();
        saved.done = true;
        hub.doc_update(&key, json!(saved), revision).await?;
        done(saved.steps)
    }
}
