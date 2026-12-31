//! Readies whose head the forge's two histories do not prove (hgl-ai#7278). A webhook
//! of the push can be lost, so none is waited for: a second read of the histories
//! settles what only their lag speaks against, and a Ready that stays unproved is
//! refused, which tells its worker. A restart begins both waits anew.
use super::Refusal;
use super::{Cause, Ingress, Result, Stop, To, Work, digest, failed, holed, retry};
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
}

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
        });
        let first = wait
            .shown
            .take()
            .filter(|(old, _)| Some(old) == shown.as_ref());
        let settled = first.as_ref().is_some_and(|(_, at)| past(*at, began, s));
        wait.shown = first.or(shown.map(|shown| (shown, ended)));
        settled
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
    let problem = match found {
        Ok(position) => return Ok(position),
        // The forge gave no usable answer. That says nothing of the head.
        Err(Unplaced::Status(status)) if status != NO_PUSH => {
            return Err(failed(status, WHAT, branch));
        }
        Err(Unplaced::Unsettled(position)) => {
            // Also what else was seen of the branch: anything new begins the pause again.
            let shown = digest(&(head, position.push, position.updates, progress));
            if ingress
                .unproved
                .again(id, Some(shown), began, now, figures.settle_s)
            {
                return Ok(position);
            }
            None
        }
        Err(other) => {
            ingress
                .unproved
                .again(id, None, began, now, figures.settle_s);
            Some(other)
        }
    };
    // Another push does not put these two right.
    let (why, to) = match problem {
        Some(Unplaced::Hole(hole)) => (holed(&hole, branch), To::Operator),
        Some(Unplaced::Status(status)) => (failed(status, WHAT, branch), To::Operator),
        _ => (
            retry(format_args!(
                "the forge's timeline and activity feed do not prove yet how branch {branch} \
                 came to {head}"
            )),
            To::Worker,
        ),
    };
    if !ingress.unproved.over(id, now, figures.unproved_s) {
        return Err(why);
    }
    let help = match to {
        To::Worker => "push a distinct commit, then ask Ready again",
        To::Operator => "put that right, then have the worker ask Ready again",
    };
    let line = format!(
        "{}. It has waited for {} seconds: {help}",
        why.why(),
        figures.unproved_s
    );
    Err(Stop::Refused(Refusal::new(Cause::Comparison, line).to(to)))
}
