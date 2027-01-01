//! A commit that the role refused (#4243): evt.roles.blocked with
//! `commit_refused`. The first goes back to the same worker as a send-back,
//! with each rule, file and line. If the next try is refused too, the task is
//! parked for a change of the files (report.rs).
//!
//! The event comes before its turn's end. The send-back is kept in the row as
//! a repeated request is (quota.rs), and goes out once no turn runs.
use super::failed::ended_on_purpose;
use super::quota::took_notes_after;
use super::report;
use super::sendback::{Item, fit};
use super::*;
use crate::{events::Resent, redact::quoted};

/// The implementor's refused commits since its last clean turn.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::dispatch) struct RefusedCommit {
    /// The EVT place of the last event that was judged.
    pub(in crate::dispatch) at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::dispatch) at_in: Option<Origin>,
    turn: String,
    tries: usize,
}

/// What follows a refused commit.
pub(super) enum Next {
    /// The send-back is kept, or a later turn has the refusal.
    Handled,
    Park,
    /// A person or the controller ended the turn: the controller is told.
    Tell,
}

/// Each refused place, by rule, file and line. Never the text found.
pub(super) fn places(refused: &Value) -> String {
    let at = refused["at"].as_array().into_iter().flatten().map(|hit| {
        let text = |k: &str| hit[k].as_str().unwrap_or_default();
        let line = hit["line"].as_u64().map(|n| format!(":{n}"));
        format!(
            "{} at {}{}",
            text("rule"),
            text("path"),
            line.unwrap_or_default()
        )
    });
    let mut all = at.collect::<Vec<_>>().join(", ");
    if let Some(n) = refused["omitted"].as_u64() {
        all += &format!(", and {n} more");
    }
    all
}

/// The notes that this turn took in. The running one has their IDs alone.
fn taken(doc: &Value, turn: &str) -> Vec<String> {
    let ended = doc["turns"].as_array().into_iter().flatten();
    let all = ended.map(|t| &t["body"]).chain([&doc["turn"]]);
    let notes = all
        .filter(|t| t["id"] == turn)
        .filter_map(|t| t["notes"].as_array())
        .flatten();
    let id = |n: &Value| n.as_str().or(n["id"].as_str()).map(str::to_owned);
    notes.filter_map(id).collect()
}

impl Row {
    /// Whether the commit of this turn was refused.
    pub(super) fn commit_refused(&self, turn: &Value) -> bool {
        let last = self.refused_commit.as_ref();
        last.is_some_and(|r| r.tries > 0 && *turn == r.turn.as_str())
    }

    /// Whether the task is parked for it.
    pub(super) fn parked_commit(&self, turn: &Value) -> bool {
        let again = self.refused_commit.as_ref().is_some_and(|r| r.tries > 1);
        again && self.commit_refused(turn)
    }

    /// Take back a send-back that is not out.
    pub(super) fn drop_commit(&mut self) {
        if self.spent.as_ref().is_some_and(|s| s.request.refused) {
            self.spent = None;
        }
    }

    /// The implementor's turn at this place was clean.
    pub(super) fn commit_passed(&mut self, at: At) {
        if let Some(last) = self
            .refused_commit
            .as_mut()
            .filter(|r| at.newer(&At::of(r.at, r.at_in)))
        {
            *last = RefusedCommit {
                at: at.seq,
                at_in: at.origin,
                ..Default::default()
            };
        }
    }
}

impl Handling<'_> {
    /// Judge the refusal of an implementor's commit. The caller saves the row.
    pub(super) async fn refused_commit(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
        doc: &Value,
        place: At,
    ) -> Result<Next> {
        let at = place.seq;
        let refused = &m.body["commit_refused"];
        let turn = refused["turn"].as_str().context("missing turn")?;
        let last = row.refused_commit.get_or_insert_default();
        if !place.newer(&At::of(last.at, last.at_in)) {
            return Ok(Next::Handled);
        }
        // A cut repeat before it still owes its decision.
        self.finish_repeat(hub, row).await?;
        let last = row.refused_commit.get_or_insert_default();
        last.at = at;
        last.at_in = place.origin;
        last.turn = turn.into();
        last.tries += 1;
        let tries = last.tries;
        let ended = doc["turns"].as_array().into_iter().flatten();
        let ended = ended.map(|t| &t["body"]).find(|t| t["id"] == turn);
        if ended.is_some_and(|b| b["outcome"] == "displaced" || ended_on_purpose(b)) {
            return Ok(Next::Tell);
        }
        if tries > 1 {
            // No earlier request runs the same files again.
            row.spent = None;
            return Ok(Next::Park);
        }
        // A spent allowance has a way of its own (quota.rs). The prompt of
        // each later turn has the refusal.
        if ended.is_some_and(|b| b["outcome"] == "quota") || took_notes_after(doc, &json!(turn)) {
            return Ok(Next::Handled);
        }
        let Task { repo, issue } = &row.task;
        let item = Item {
            seq: at,
            head: format!("\nThe role's words at EVT {at}:\n"),
            parts: vec![format!(
                "\n{}",
                quoted(m.body["text"].as_str().unwrap_or_default(), usize::MAX)
            )],
        };
        let title = format!(
            "[coord] Sendback {repo}#{issue}: the commit of turn {turn} was refused, so nothing \
             of it was pushed.\n\nRefused: {}.\n",
            single_line(&places(refused), self.tuning.get().sendback_evidence_bytes)
        );
        let text = fit(title, &[item], self.tuning.get().sendback_note_bytes);
        let visit = row.review.visit();
        let request = Resent {
            at,
            at_in: place.origin,
            kind: "note.sendback".into(),
            body: json!({"text":text}),
            pr: visit.as_ref().map(|v| v.pr),
            head: visit.map(|v| v.head),
            supersedes: None,
            again: None,
            busy: false,
            refused: true,
        };
        // A row that was made anew does not know that it is out.
        let notes = taken(doc, turn);
        if !request.decided(hub, &row.task, &notes).await?
            && !report::told(hub, &row.task, place).await?
        {
            row.spent = Some(Box::new(Spent {
                request,
                notes,
                tried: 0,
                tried_in: None,
                short: None,
                pause: None,
            }));
        }
        Ok(Next::Handled)
    }
}
