//! A Ready build that the builder refused for the change itself (#4507). Its
//! implementor is told, as of a failed Ready. The builder gives the same cause
//! where its own check of a change is broken, so after `BACK` in a row the
//! controller is told (rerun.rs).
//!
//! The refusal has a place of its own in the row, beside a request that is to
//! be repeated (quota.rs), so neither takes the other's. It goes out once no
//! turn runs and no other note is about to start one: each note then has its
//! own turn, and a turn that fails has one request to repeat.
use super::rerun::{Rerun, not_run_in};
use super::sendback::{Item, fit};
use super::*;
use crate::{dispatch::step::noted, redact::quoted};
use hgl_ai_kit::{Place, Time, hub::NOTES};

/// How many refused Readies in a row go back to the implementor.
const BACK: usize = 2;

/// The implementor's refused Readies since the last one that passed.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::dispatch) struct RefusedBuilds {
    /// The EVT place of the last refusal.
    at: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    times: usize,
}

impl RefusedBuilds {
    pub(super) fn at(&self) -> At {
        At::of(self.at, self.origin)
    }

    /// Find the EVT of the last refusal if an earlier version saved it without.
    /// Another refusal can have its place now, so the row has to tell which build
    /// it was of. Those of `reruns` and `unbuilt` have to be dated first.
    pub(in crate::dispatch) async fn date(
        &mut self,
        hub: &dyn Hub,
        (reruns, unbuilt): (&[Rerun], Option<&Unbuilt>),
        saved: Option<Time>,
    ) -> Result<()> {
        if self.at == 0 || self.origin.is_some() {
            return Ok(());
        }
        let left = Origin::left(hub, self.at, saved).await?;
        let mut last = reruns.iter().rev();
        let built = last.find(|r| r.built_at(self.at)).map(Rerun::at);
        let kept = unbuilt.map(Unbuilt::at).filter(|at| at.seq == self.at);
        let known = built.or(kept).and_then(|at| at.origin);
        self.origin = left.or(known).or(Some(Origin::GONE));
        Ok(())
    }
}

/// Kept until its note and its decision are out.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::dispatch) struct Unbuilt {
    /// The refusal's EVT place.
    trigger: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_in: Option<Origin>,
    /// What tells its IDs from those of a refusal at the same place of another
    /// EVT. One that an earlier version saved keeps the IDs that it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    build: String,
    text: String,
}

/// The refused build.
pub(super) struct Refused<'a> {
    pub worker: &'a Worker,
    pub build: &'a str,
    /// The refusal's EVT place.
    pub at: At,
    pub head: Option<&'a str>,
    /// Masked and cut.
    pub reason: &'a str,
}

/// What becomes of it.
pub(super) enum Back {
    /// Its implementor is told.
    Kept,
    /// No implementor is bound.
    Unbound,
    /// So many in a row: the worker does not mend it.
    Again(usize),
}

impl Unbuilt {
    fn at(&self) -> At {
        At::of(self.trigger, self.trigger_in)
    }

    /// Find the EVT of its refusal if an earlier version saved it without.
    pub(in crate::dispatch) async fn date(&mut self, hub: &dyn Hub) -> Result<()> {
        if self.trigger_in.is_none() {
            let found = not_run_in(hub, false, &self.build, self.trigger).await?;
            self.trigger_in = Some(found);
        }
        Ok(())
    }

    fn key_of(trigger: u64, mark: Option<&str>, task: &Task) -> String {
        let scope = crate::review::scope(task);
        match mark {
            Some(mark) => format!("unbuilt-{trigger}-{mark}-{scope}"),
            None => format!("unbuilt-{trigger}-{scope}"),
        }
    }

    fn key(&self, task: &Task) -> String {
        Self::key_of(self.trigger, self.mark.as_deref(), task)
    }

    fn id(&self, task: &Task) -> String {
        format!("route-{}", self.key(task))
    }

    fn about(task: &Task) -> About {
        About {
            repo: Some(task.repo.clone()),
            issue: Some(task.issue),
            ..About::default()
        }
    }

    /// The bridge ends the wait for the build for an `assign` alone, and holds
    /// every other note behind it.
    fn note(&self, task: &Task) -> Draft {
        Draft::new("note.assign", json!({"text":self.text}))
            .id(format!("assign-{}", self.key(task)))
            .about(About {
                step: Some(self.id(task)),
                ..Self::about(task)
            })
    }

    fn decision(&self, task: &Task, note: &Message) -> Draft {
        let reason = format!(
            "the builder refused its Ready build {}: back to the worker it has",
            self.build
        );
        let body = json!({"trigger":self.trigger,"rule":"build-refused","action":"assign",
            "state":"applied","to":null,"candidates":[],"worker":task.worker("impl").seat(),
            "note":noted(note),"reason":reason});
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(self.id(task))
            .about(Self::about(task))
    }

    /// Whether the worker has asked for a newer Ready, which has its own answer.
    fn outdated(&self, row: &Row, doc: &Value) -> bool {
        let mut asks = doc["asks"].as_array().into_iter().flatten();
        let asked = asks.any(|a| {
            a["kind"] == "build"
                && a["purpose"] == "ready"
                && a["ref"].as_str().is_some_and(|id| id > self.build.as_str())
        });
        let passed = row.review.newest_ready();
        asked || passed.is_some_and(|(at, _)| at.newer(&self.at()))
    }
}

/// Whether a turn that is over took in this note.
fn was_taken(doc: &Value, id: &str) -> bool {
    let turns = doc["turns"].as_array().into_iter().flatten();
    let mut notes = turns
        .filter_map(|t| t["body"]["notes"].as_array())
        .flatten();
    notes.any(|n| n["id"] == id)
}

/// Whether the bridge holds other notes behind a build or a test run.
fn holds_notes(doc: &Value) -> bool {
    let mut asks = doc["asks"].as_array().into_iter().flatten();
    asks.any(|a| a["kind"] == "build" || a["kind"] == "test")
}

impl Handling<'_> {
    /// Keep the builder's refusal of this Ready for its implementor, if one is
    /// bound that can still put it right. The caller saves the row.
    pub(super) async fn ready_back(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        r: &Refused<'_>,
    ) -> Result<Back> {
        if *r.worker != row.task.worker("impl") {
            return Ok(Back::Unbound);
        }
        let Some(doc) = closing::worker_doc(hub, r.worker).await? else {
            return Ok(Back::Unbound);
        };
        if doc.get("ended").is_some() {
            return Ok(Back::Unbound);
        }
        let mut seats = Snapshot::default();
        seats.seat(doc)?;
        seats.set_aside(&row.task, &row.work.prior, row.reopened());
        let history = seats.workers.get(r.worker);
        if history.is_none_or(|h| h.cleared || h.current.is_none()) {
            return Ok(Back::Unbound);
        }
        let trigger = r.at.seq;
        let passed = row.review.newest_ready().map(|(at, _)| at);
        let last = row.refused_builds.get_or_insert_default();
        if passed.is_some_and(|at| at.newer(&last.at())) {
            last.times = 0;
        }
        (last.at, last.origin) = (trigger, r.at.origin);
        last.times += 1;
        let times = last.times;
        // A cut one before it still owes its decision.
        self.finish_unbuilt(hub, row).await?;
        if times > BACK {
            return Ok(Back::Again(times));
        }
        let Task { repo, issue } = &row.task;
        let at = r.head.map(|h| format!(" at {h}"));
        let title = format!(
            "[coord] Assign {repo}#{issue}: the builder refused your Ready{}, so its build {} \
             did not run. It stays refused: put the change right and send a new Ready.\n",
            at.unwrap_or_default(),
            r.build
        );
        let item = Item {
            seq: trigger,
            head: format!("\nThe builder's words at EVT {trigger}:\n"),
            parts: vec![format!("\n{}", quoted(r.reason, usize::MAX))],
        };
        let unbuilt = Unbuilt {
            trigger,
            trigger_in: r.at.origin,
            mark: r.at.mark(),
            build: r.build.into(),
            text: fit(title, &[item], self.tuning.get().sendback_note_bytes),
        };
        // A row that was made anew does not know that it is out.
        let before = format!("route-{}", Unbuilt::key_of(trigger, None, &row.task));
        for id in [unbuilt.id(&row.task), before] {
            if hub.fetch(&id).await?.is_some() {
                return Ok(Back::Kept);
            }
        }
        if report::told(hub, &row.task, r.at).await? {
            return Ok(Back::Kept);
        }
        row.unbuilt = Some(Box::new(unbuilt));
        Ok(Back::Kept)
    }

    /// Tell the implementor, once nothing else is under way.
    pub(super) async fn tell_unbuilt(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        if j.row.work.ended || j.row.closing.replay.is_some() {
            return Ok(());
        }
        if self.finish_unbuilt(hub, &mut j.row).await? {
            *rev = j.save(hub, Some(*rev)).await?;
            return Ok(());
        }
        let Some(unbuilt) = j.row.unbuilt.clone() else {
            return Ok(());
        };
        // A repeated request goes first. The end of its turn is an event. While
        // a question to the owner is open the refusal is kept. The bridge may hold
        // the answer's note behind the build: the end of the question alone sends
        // the refusal, which ends that wait.
        if j.row.pending.is_some()
            || j.row.spent.is_some()
            || self.landing.followed(&j.row.task.repo)
            || j.row.held
        {
            return Ok(());
        }
        let worker = j.row.task.worker("impl");
        let Some(doc) = closing::worker_doc(hub, &worker).await? else {
            return Ok(());
        };
        if doc["cleared"] == true || doc.get("ended").is_some() || doc["turn"]["id"].is_string() {
            return Ok(());
        }
        if unbuilt.outdated(&j.row, &doc) {
            j.row.unbuilt = None;
            *rev = j.save(hub, Some(*rev)).await?;
            return Ok(());
        }
        if let Some(id) = j.row.open_note(hub, &doc).await?
            && !was_taken(&doc, &id)
        {
            // It starts the next turn, unless the bridge holds it behind the
            // refused build: then this note alone ends the wait.
            let note = hub.fetch(&id).await?;
            let assigns = note.is_some_and(|n| n.env.kind == "note.assign");
            if assigns || !holds_notes(&doc) {
                return Ok(());
            }
        }
        if self.held_now(hub, j, rev, trigger).await? {
            return Ok(());
        }
        let note = unbuilt.note(&j.row.task);
        self.notes.send(hub, &worker.seat(), note).await?;
        self.finish_unbuilt(hub, &mut j.row).await?;
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(())
    }

    /// The decision of a refusal whose note is out. Whether there was one. The
    /// caller saves the row.
    pub(super) async fn finish_unbuilt(&self, hub: &dyn Hub, row: &mut Row) -> Result<bool> {
        let Some(unbuilt) = &row.unbuilt else {
            return Ok(false);
        };
        let to = row.task.worker("impl").seat();
        let note = unbuilt.note(&row.task);
        let Some(seq) = self.kept.on_record_to(hub, &note, Some(&to)).await? else {
            return Ok(false);
        };
        let sent = hub
            .read_at(&Place::new(NOTES, seq))
            .await?
            .context("the note of the refused build is unavailable")?;
        let decision = unbuilt.decision(&row.task, &sent);
        if self.kept.on_record(hub, &decision).await?.is_none() {
            self.kept.publish(hub, decision).await?;
        }
        row.last_note = note.id;
        row.unbuilt = None;
        Ok(true)
    }
}
