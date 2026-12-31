//! Readies whose head the forge's two histories do not prove (hgl-ai#7278). A webhook
//! of the push can be lost, so none is waited for: a second read of the histories
//! settles what only their lag speaks against, and a Ready that stays unproved is
//! refused, which tells its worker and the operator. A restart begins both waits anew.
use super::Refusal;
use super::{Cause, Ingress, Result, Stop, Work, digest, failed, holed, retry};
use crate::adaptor::sync::{NO_PUSH, Position, Progress, Unplaced};
use hgl_ai_kit::{Hub, Time};
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[derive(Default)]
pub(in crate::adaptor) struct Unproved(Mutex<BTreeMap<String, Wait>>);

struct Wait {
    since: Time,
    /// What the last read showed, and since when each read has shown it.
    shown: Option<(String, Time)>,
    /// The first and the last of the reads that failed one after another.
    unread: Option<(Time, Time)>,
}

/// More seconds than this without an attempt that came as far as the histories: the
/// forge itself was away, and the count of failed reads begins anew.
const AWAY_S: u32 = 120;

/// So many seconds have passed.
fn past(from: Time, to: Time, seconds: u32) -> bool {
    to >= from + chrono::Duration::seconds(seconds.into())
}

impl Unproved {
    fn waits(&self) -> MutexGuard<'_, BTreeMap<String, Wait>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The Ready waits no more.
    pub(super) fn end(&self, id: &str) {
        self.waits().remove(id);
    }

    /// Whether a read from `began` to `ended` shows what one before the pause showed.
    fn again(&self, id: &str, shown: Option<String>, began: Time, ended: Time, s: u32) -> bool {
        let mut waits = self.waits();
        let wait = waits.entry(id.to_owned()).or_insert(Wait {
            since: ended,
            shown: None,
            unread: None,
        });
        wait.unread = None;
        let first = wait
            .shown
            .take()
            .filter(|(old, _)| Some(old) == shown.as_ref());
        let settled = first.as_ref().is_some_and(|(_, at)| past(*at, began, s));
        wait.shown = first.or(shown.map(|shown| (shown, ended)));
        settled
    }

    /// Whether the reads of the histories alone have failed for so long: all that the
    /// Ready read of the forge before them was answered.
    fn unread(&self, id: &str, now: Time, seconds: u32) -> bool {
        let mut waits = self.waits();
        let wait = waits.entry(id.to_owned()).or_insert(Wait {
            since: now,
            shown: None,
            unread: None,
        });
        let first = wait.unread.filter(|(_, last)| !past(*last, now, AWAY_S));
        let first = first.map_or(now, |(first, _)| first);
        wait.unread = Some((first, now));
        past(first, now, seconds)
    }

    fn over(&self, id: &str, now: Time, seconds: u32) -> bool {
        let waits = self.waits();
        waits.get(id).is_some_and(|w| past(w.since, now, seconds))
    }
}

/// The position of the Ready's head, from a read of the histories that began at `began`.
pub(super) fn place(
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
    let now = hub.clock().now();
    let figures = ingress.refusals.figures();
    // Why it waits, whether for too long, and what helps.
    let (why, over, help) = match found {
        Ok(position) => return Ok(position),
        // The forge gave no usable answer. That says nothing of the head.
        Err(Unplaced::Status(status)) if status != NO_PUSH => (
            failed(status, WHAT, branch),
            ingress.unproved.unread(id, now, figures.unproved_s),
            "once the forge answers that read, ask Ready again. Another commit does not help",
        ),
        Err(found) => {
            // Also what else was seen of the branch: anything new begins the pause again.
            let shown = match &found {
                Unplaced::Unsettled(at) => Some(digest(&(head, at.push, at.updates, progress))),
                _ => None,
            };
            let unproved = &ingress.unproved;
            let settled = unproved.again(id, shown, began, now, figures.settle_s);
            let over = unproved.over(id, now, figures.unproved_s);
            match found {
                Unplaced::Unsettled(position) if settled => return Ok(position),
                Unplaced::Hole(hole) => (
                    holed(&hole, branch),
                    over,
                    "once the forge shows that push, ask Ready again. Another commit does not help",
                ),
                Unplaced::Status(status) => (
                    failed(status, WHAT, branch),
                    over,
                    "once that is right, ask Ready again. Another commit does not help",
                ),
                Unplaced::Unproved | Unplaced::Unsettled(_) => (
                    retry(format_args!(
                        "the forge's timeline and activity feed do not prove yet how branch \
                         {branch} came to {head}"
                    )),
                    over,
                    "push a distinct commit, then ask Ready again",
                ),
            }
        }
    };
    if !over {
        return Err(why);
    }
    let line = format!(
        "{}. The Ready of {head} has waited for {} seconds: {help}",
        why.why(),
        figures.unproved_s
    );
    Err(Stop::Refused(
        Refusal::new(Cause::Comparison, line).for_both(),
    ))
}
