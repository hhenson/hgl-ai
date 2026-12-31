//! Readies whose head the forge does not prove (hgl-ai#7278). A webhook of the push can
//! be lost, so none is waited for: a second read of the histories settles what only
//! their lag speaks against, and a Ready that stays unproved is refused, which tells its
//! worker and the operator. What a read showed is in memory, so a restart begins that
//! pause anew. Since when the Ready waits is saved.
use super::refused::event_id;
use super::{Cause, Hub, Ingress, Refusal, Result, Stop, Work};
use super::{digest, failed, holed, hub_away, retry};
use crate::adaptor::sync::{NO_PUSH, Position, Progress, Unplaced};
use hgl_ai_kit::Time;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// By Ready, what the last read of the histories showed, and since when each has shown it.
#[derive(Default)]
pub(in crate::adaptor) struct Unproved(Mutex<BTreeMap<String, (String, Time)>>);

/// Since when the task's Ready waits, in `doc.forge.unproved.*`: one for each task.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Wait {
    ready: String,
    head: String,
    /// The first attempt that found the head unproved.
    since: Option<Time>,
    /// The first and the last of the reads of the histories that failed one after another.
    unread: Option<(Time, Time)>,
    /// It has waited too long, and is refused.
    over: bool,
}

/// More seconds than this without an attempt that came as far as the histories: the
/// forge itself was away, and the count of failed reads begins anew.
const AWAY_S: u32 = 120;

/// So many seconds have passed.
fn past(from: Time, to: Time, seconds: u32) -> bool {
    to >= from + chrono::Duration::seconds(seconds.into())
}

impl Unproved {
    fn shown(&self) -> MutexGuard<'_, BTreeMap<String, (String, Time)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The Ready waits no more.
    pub(super) fn end(&self, id: &str) {
        self.shown().remove(id);
    }

    /// Whether a read from `began` to `ended` shows what one before the pause showed.
    fn again(&self, id: &str, shown: Option<String>, began: Time, ended: Time, s: u32) -> bool {
        let mut all = self.shown();
        let first = all
            .remove(id)
            .filter(|(old, _)| Some(old) == shown.as_ref());
        let settled = first.as_ref().is_some_and(|(_, at)| past(*at, began, s));
        if let Some(row) = first.or(shown.map(|shown| (shown, ended))) {
            all.insert(id.to_owned(), row);
        }
        settled
    }
}

impl Wait {
    fn new(work: &Work) -> Self {
        Self {
            ready: work.id.clone(),
            head: work.head.clone(),
            since: None,
            unread: None,
            over: false,
        }
    }

    /// Whether the wait of the Ready before is this one's too: it was asked for before
    /// the other's refusal was told. Who asks after that has the answer, and begins anew.
    async fn holds(&self, hub: &dyn Hub, work: &Work) -> Result<bool> {
        if self.head != work.head || self.ready == work.id {
            return Ok(self.head == work.head);
        }
        let Some(place) = work.place.filter(|_| self.over) else {
            return Ok(false);
        };
        let told = hub.fetch(&event_id(&self.ready)).await;
        let told = told.map_err(|_| hub_away())?;
        Ok(told.is_some_and(|event| place < event.place.seq))
    }
}

/// What an attempt found.
#[derive(Clone, Copy, PartialEq)]
enum Found {
    /// The histories were not readable. All that the Ready read of the forge before them was.
    Unread,
    Unproved,
}

/// The Ready waits on for `why`. After `unproved_s` it is refused, with what helps.
async fn wait(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    found: Found,
    why: Stop,
    help: &str,
) -> Result<Stop> {
    let key = format!(
        "doc.forge.unproved.{}",
        digest(&(&work.repo, work.issue, "wait"))
    );
    let saved = hub.doc_get(&key).await.map_err(|_| hub_away())?;
    // One that is not readable says nothing of this Ready.
    let old = saved
        .as_ref()
        .and_then(|doc| serde_json::from_value::<Wait>(doc.value.clone()).ok());
    let mut wait = match &old {
        Some(old) if old.holds(hub, work).await? => old.clone(),
        _ => Wait::new(work),
    };
    let now = hub.clock().now();
    let limit = ingress.refusals.figures().unproved_s;
    let first = if found == Found::Unread {
        let first = wait.unread.filter(|(_, last)| !past(*last, now, AWAY_S));
        let first = first.map_or(now, |(first, _)| first);
        wait.unread = Some((first, now));
        first
    } else {
        wait.unread = None;
        *wait.since.get_or_insert(now)
    };
    wait.ready.clone_from(&work.id);
    wait.over = past(first, now, limit);
    if old.as_ref() != Some(&wait) {
        let value = json!(wait);
        let kept = match &saved {
            Some(doc) => hub.doc_update(&key, value, doc.revision).await,
            None => hub.doc_create(&key, value).await,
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
    Ok(Stop::Refused(
        Refusal::new(Cause::Comparison, line).for_both(),
    ))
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
    wait(ingress, hub, work, Found::Unproved, why, help).await
}

/// The position of the Ready's head, from a read of the histories that began at `began`.
pub(super) async fn place(
    ingress: &Ingress,
    hub: &dyn Hub,
    work: &Work,
    progress: &Progress,
    began: Time,
    found: std::result::Result<Position, Unplaced>,
) -> Result<Position> {
    const WHAT: &str = "the branch's history in the timeline and the activity feed";
    let Work {
        id, branch, head, ..
    } = work;
    // The forge gave no usable answer. That says nothing of the head.
    let kind = match &found {
        Err(Unplaced::Status(status)) if *status != NO_PUSH => Found::Unread,
        _ => Found::Unproved,
    };
    // Also what else was seen of the branch: anything new begins the pause again.
    let shown = match &found {
        Err(Unplaced::Unsettled(at)) => Some(digest(&(head, at.push, at.updates, progress))),
        _ => None,
    };
    if kind == Found::Unproved {
        let pause = ingress.refusals.figures().settle_s;
        let now = hub.clock().now();
        let settled = ingress.unproved.again(id, shown, began, now, pause);
        if settled && let Err(Unplaced::Unsettled(position)) = found {
            return Ok(position);
        }
    }
    // Why it waits, and what helps.
    let (why, help) = match found {
        Ok(position) => return Ok(position),
        Err(Unplaced::Status(status)) => (
            failed(status, WHAT, branch),
            if kind == Found::Unread {
                "once the forge answers that read, ask Ready again. Another commit does not help"
            } else {
                "once that is right, ask Ready again. Another commit does not help"
            },
        ),
        Err(Unplaced::Hole(hole)) => (
            holed(&hole, branch),
            "once the forge shows that push, ask Ready again. Another commit does not help",
        ),
        Err(Unplaced::Unproved | Unplaced::Unsettled(_)) => (
            retry(format_args!(
                "the forge's timeline and activity feed do not prove yet how branch \
                 {branch} came to {head}"
            )),
            "push a distinct commit, then ask Ready again",
        ),
    };
    Err(wait(ingress, hub, work, kind, why, help).await?)
}
