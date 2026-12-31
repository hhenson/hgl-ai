//! Readies whose head the forge does not prove (hgl-ai#7278). A webhook of the push can
//! be lost, so a Ready does not wait for ever: after a time it is refused, which tells
//! its worker and the operator. Time alone proves nothing of the head. Since when a Ready
//! waits is saved, so neither a restart nor another reason begins it anew.
use super::refused::event_id;
use super::{Cause, Hub, Ingress, Refusal, Result, Stop, Work};
use super::{digest, failed, holed, hub_away, retry};
use crate::adaptor::sync::{NO_PUSH, Position, Unplaced};
use hgl_ai_kit::{Doc, Time};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Since when the task's Ready waits, in `doc.forge.unproved.*`: one for each task.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Wait {
    ready: String,
    head: String,
    /// The first attempt that found the head unproved. It is moved on by the time in
    /// which no attempt came as far as that.
    since: Time,
    /// Since when none has, for whatever reason.
    away: Option<Time>,
    /// It has waited too long, and is refused.
    over: bool,
    /// The refusal of an earlier Ready of this head was told before this one was sent.
    told: bool,
}

fn key(work: &Work) -> String {
    let task = digest(&(&work.repo, work.issue));
    format!("doc.forge.unproved.{task}")
}

/// The record, and what it says if this version can read it.
async fn saved(hub: &dyn Hub, work: &Work) -> Result<(Option<Doc>, Option<Wait>)> {
    let doc = hub.doc_get(&key(work)).await.map_err(|_| hub_away())?;
    let wait = doc
        .as_ref()
        .and_then(|doc| serde_json::from_value(doc.value.clone()).ok());
    Ok((doc, wait))
}

impl Wait {
    /// This Ready's own. One that was sent before the refusal of the one before was told
    /// has waited as long. Who asks after that has the answer, and begins anew.
    async fn of(hub: &dyn Hub, work: &Work, old: Option<&Self>, now: Time) -> Result<Self> {
        let old = old.filter(|old| old.head == work.head);
        let mut told = false;
        if let Some(old) = old {
            let mut same = old.ready == work.id;
            if !same && old.over {
                let event = hub.fetch(&event_id(&old.ready)).await;
                let event = event.map_err(|_| hub_away())?;
                let place = event.zip(work.place).map(|(e, own)| own < e.place.seq);
                same = place == Some(true);
                told = place == Some(false);
            }
            if same {
                return Ok(Self {
                    ready: work.id.clone(),
                    ..old.clone()
                });
            }
        }
        Ok(Self {
            ready: work.id.clone(),
            head: work.head.clone(),
            since: now,
            away: None,
            over: false,
            told,
        })
    }
}

/// The Ready waits on for `why`. After `unproved_s` it is refused, with what helps.
async fn wait(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    why: Stop,
    help: &str,
) -> Result<Stop> {
    let (doc, old) = saved(hub, work).await?;
    let now = hub.clock().now();
    let limit = ingress.refusals.figures().unproved_s;
    let mut wait = Wait::of(hub, work, old.as_ref(), now).await?;
    if let Some(away) = wait.away.take() {
        wait.since += now - away;
    }
    wait.over = now >= wait.since + chrono::Duration::seconds(limit.into());
    if old.as_ref() != Some(&wait) {
        let kept = match &doc {
            Some(doc) => hub.doc_update(&key(work), json!(wait), doc.revision).await,
            None => hub.doc_create(&key(work), json!(wait)).await,
        };
        kept.map_err(|_| hub_away())?;
    }
    if !wait.over {
        return Ok(why);
    }
    let line = format!(
        "{}. The Ready of {} has waited for {limit} seconds: {help}",
        why.why(),
        work.head
    );
    let refusal = Refusal::new(Cause::Comparison, line);
    // The coordinator gives a worker the same cause at the same head once. It gives the
    // next one to the controller, who needs no event beside that.
    Ok(Stop::Refused(if wait.told {
        refusal.to(super::refused::To::Worker)
    } else {
        refusal.for_both()
    }))
}

/// An attempt of the Ready ended before it came as far as the proof: the forge or the hub
/// was away, or main moved. That time says nothing of the head.
pub(super) async fn away(hub: &dyn Hub, work: &Work) {
    let Ok((Some(doc), Some(mut wait))) = saved(hub, work).await else {
        return;
    };
    if wait.ready == work.id && wait.head == work.head && wait.away.is_none() {
        wait.away = Some(hub.clock().now());
        // The next attempt that fails does it, if this is lost.
        let _ = hub.doc_update(&key(work), json!(wait), doc.revision).await;
    }
}

/// The branch is at the Ready's head, and the forge's pull request is still at `shown`.
pub(super) async fn behind(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    pr: u64,
    shown: &str,
) -> Result<Stop> {
    let why = retry(format_args!(
        "branch {} is at {}, and the forge still shows pull request #{pr} at {shown}",
        work.branch, work.head
    ));
    let help = "the forge has to bring its pull request up to the branch: look at its queue of \
                pull request updates. Once it shows that head, ask Ready again";
    wait(ingress, hub, work, why, help).await
}

/// The position of the Ready's head, from a read of the histories.
pub(super) async fn place(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    found: std::result::Result<Position, Unplaced>,
) -> Result<Position> {
    const WHAT: &str = "the branch's history in the timeline and the activity feed";
    let Work { branch, head, .. } = work;
    // Why it waits, and what helps.
    let (why, help) = match found {
        Ok(position) => return Ok(position),
        Err(Unplaced::Status(status)) => (
            failed(status, WHAT, branch),
            if status == NO_PUSH {
                "once that is right, ask Ready again. Another commit does not help"
            } else {
                "once the forge answers that read, ask Ready again. Another commit does not help"
            },
        ),
        Err(Unplaced::Hole(hole)) => (
            holed(&hole, branch),
            "once the forge shows that push, ask Ready again. Another commit does not help",
        ),
        Err(Unplaced::Unproved) => (
            retry(format_args!(
                "the forge's timeline and activity feed do not prove yet how branch \
                 {branch} came to {head}"
            )),
            "push a distinct commit, then ask Ready again",
        ),
    };
    Err(wait(ingress, hub, work, why, help).await?)
}
