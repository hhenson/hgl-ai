//! A worker's failed turn is run again (#3645). The bridge has ended its note
//! with it and nothing else retries it, so the same request goes out once more
//! to the binding that the worker has, up to `failed_turn_tries` times in a
//! row. After the last try the controller is told (report.rs).
//!
//! A turn that ended `prep-failed` (#4419) did not run either. It goes out
//! once more, and the controller is told of the second one in a row.
//!
//! An implementor's request is kept in the row and sent as one that ran out of
//! allowance is (quota.rs). A reviewer's is planned again by the route.
//!
//! A turn that a person or the controller ended is settled (#4254), as one that
//! a bind displaced is: it is told at once and never run again.
use super::report;
use super::*;

/// The failed turns of one worker since its last clean one.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::dispatch) struct Failures {
    /// The EVT place of the last end that was judged.
    at: u64,
    /// How often its request went out again.
    pub(super) tries: usize,
    /// How many of the last ones in a row ended `prep-failed`.
    #[serde(default)]
    pub(super) unprepared: usize,
}

/// How many turns in a row that end `prep-failed` are reported.
const UNPREPARED: usize = 2;

/// Whether this turn was not prepared, so that nothing of it ran. The bridge
/// states it as `ended`, with no `idle`.
pub(super) fn prep_failed(b: &Value) -> bool {
    b["outcome"] == "prep-failed"
}

/// Whether a person or the controller ended this turn on purpose. The bridge
/// gives it the outcome of any failed turn, so only its ending says so.
pub(super) fn ended_on_purpose(b: &Value) -> bool {
    b["ending"]["kind"] == "controller-ended"
}

impl Row {
    /// A clean turn sets its worker's count back. A round end alone names no
    /// note: it can follow each failure, and proves nothing of the request.
    pub(super) fn ended_clean(&mut self, m: &Message) -> Result<()> {
        let b = &m.body;
        if b["phase"] != "ended"
            || b["outcome"] != "clean"
            || b["seat"]["kind"] != "worker"
            || b["notes"].as_array().is_none_or(Vec::is_empty)
        {
            return Ok(());
        }
        let worker: Worker = serde_json::from_value(b["seat"].clone())?;
        if worker.task == self.task {
            if worker.role == "impl" {
                self.commit_passed(m.place.seq);
            }
            let last = self.failures.entry(worker.role).or_default();
            if last.at < m.place.seq {
                *last = Failures {
                    at: m.place.seq,
                    ..Failures::default()
                };
            }
        }
        Ok(())
    }
}

impl Handling<'_> {
    /// Keep the request of this failed turn, to send it again. False if the
    /// controller has to know of the turn instead. The caller saves the row.
    pub(super) async fn turn_again(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
        worker: &Worker,
    ) -> Result<bool> {
        let at = m.place.seq;
        let last = row.failures.entry(worker.role.clone()).or_default();
        if last.at >= at {
            // Judged before, or the worker has ended a later turn.
            return Ok(true);
        }
        last.at = at;
        let tries = last.tries + 1;
        last.unprepared = if prep_failed(&m.body) {
            last.unprepared + 1
        } else {
            0
        };
        let unprepared = last.unprepared;
        let author = worker.role == "impl";
        let settled = m.body["outcome"] == "displaced" || ended_on_purpose(&m.body);
        if author && row.commit_refused(&m.body["id"]) {
            if !settled {
                // The refusal goes back, or the task is parked for it.
                return Ok(true);
            }
            row.drop_commit();
        }
        if author {
            // A cut one before it still owes its decision.
            self.finish_repeat(hub, row).await?;
        }
        let limit = self.tuning.get().failed_turn_tries;
        if settled || tries > limit || unprepared >= UNPREPARED {
            return Ok(false);
        }
        // A row that was made anew does not know that the controller was told.
        if hub.fetch(&report::id(&row.task, at)).await?.is_some() {
            return Ok(false);
        }
        let again = if author {
            self.keep_request(hub, row, m, Some(tries)).await?
        } else if crate::worker::review(&worker.role) {
            self.keep_review(hub, row, m, worker).await?
        } else {
            false
        };
        if again && let Some(last) = row.failures.get_mut(&worker.role) {
            last.tries = tries;
        }
        Ok(again)
    }
}
