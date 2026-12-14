//! `HGL_STATE/tasks`: the worktrees and the last note about each task that has one, kept by
//! the coordinator so the console's page shows them from viewer-readable keys alone, without
//! the trees' paths (docs/owner.md §3). One line per task, sorted:
//! `REPO<TAB>ISSUE<TAB>KIND<TAB>SENDER<TAB>RECIPIENT<TAB>AT`; then one per tree:
//! `# tree<TAB>HOST<TAB>SEAT<TAB>REPO<TAB>ISSUE<TAB>implement|review<TAB>CREATED<TAB>KIND<TAB>SENDER<TAB>RECIPIENT<TAB>AT`,
//! the last four the newest note about the task that the tree's seat sent or got (or that
//! went to `all`), `-` with none. Written only when it changes.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind, Note, STREAM_NOTES, Seat, TreeRecord};
use tokio::sync::Notify;

use crate::{state, store};

/// Between readings of the notes stream.
pub const TASKS_EVERY: Duration = Duration::from_secs(10);
/// Notes read at start: the bus keeps 14 days.
const NOTES_WINDOW_DAYS: i64 = 14;
const NOTES_MAX: usize = 20_000;

/// The last note about one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastNote {
    /// The note's stream sequence.
    pub seq: u64,
    pub kind: Kind,
    pub sender: String,
    pub recipient: String,
    pub at: String,
}

/// The notes stream, folded to the last note per task and per task and seat, read
/// incrementally.
#[derive(Default)]
pub struct NotesIndex {
    last_seq: u64,
    last_time: Option<DateTime<Utc>>,
    by_task: BTreeMap<(String, u64), LastNote>,
    /// By task and seat (sender or recipient; `all` for a broadcast).
    by_seat: BTreeMap<(String, u64, String), LastNote>,
}

impl NotesIndex {
    pub fn add(&mut self, seq: u64, n: &Note) {
        if seq <= self.last_seq {
            return;
        }
        self.last_seq = seq;
        if let Some(t) = n.task() {
            let l = LastNote {
                seq,
                kind: n.kind,
                sender: n.sender.to_string(),
                recipient: n.recipient.to_string(),
                at: n.created_at.clone(),
            };
            for seat in [&l.sender, &l.recipient] {
                self.by_seat
                    .insert((t.repo.clone(), t.issue, seat.clone()), l.clone());
            }
            self.by_task.insert((t.repo, t.issue), l);
        }
    }

    pub async fn refresh(&mut self, bus: &Bus) -> hgl_ai_bus::Result<()> {
        let since = self
            .last_time
            .unwrap_or_else(|| Utc::now() - chrono::Duration::days(NOTES_WINDOW_DAYS));
        let msgs = bus
            .history(STREAM_NOTES, "hgl.notes.>", since, NOTES_MAX)
            .await?;
        for m in msgs {
            self.last_time = Some(m.time);
            if let Ok(n) = serde_json::from_slice::<Note>(&m.payload) {
                self.add(m.seq, &n);
            }
        }
        Ok(())
    }

    pub fn get(&self, repo: &str, issue: u64) -> Option<&LastNote> {
        self.by_task.get(&(repo.to_string(), issue))
    }

    /// The newest note about the task that `seat` sent or got, or that went to `all`.
    pub fn get_seat(&self, repo: &str, issue: u64, seat: &str) -> Option<&LastNote> {
        let at = |s: &str| self.by_seat.get(&(repo.to_string(), issue, s.to_string()));
        let all = Seat::broadcast();
        match (at(seat), at(all.as_str())) {
            (Some(a), Some(b)) => Some(if a.seq >= b.seq { a } else { b }),
            (a, b) => a.or(b),
        }
    }
}

/// The tasks of `trees`, once each.
fn tasks_of(trees: &[TreeRecord]) -> BTreeSet<(&str, u64)> {
    trees
        .iter()
        .map(|t| (t.task.repo.as_str(), t.task.issue))
        .collect()
}

/// The value of `tasks`: the tasks of `trees` that have a note, each tree with its seat's
/// last note.
pub fn render(idx: &NotesIndex, trees: &[TreeRecord]) -> String {
    let tasks = tasks_of(trees);
    let mut s = String::new();
    for &(repo, issue) in &tasks {
        if let Some(l) = idx.get(repo, issue) {
            s.push_str(&format!(
                "{repo}\t{issue}\t{}\t{}\t{}\t{}\n",
                l.kind.as_str(),
                l.sender,
                l.recipient,
                l.at
            ));
        }
    }
    let mut sorted: Vec<&TreeRecord> = trees.iter().collect();
    sorted.sort_by_key(|t| t.key());
    for t in sorted {
        let (repo, issue) = (t.task.repo.as_str(), t.task.issue);
        let last = match idx.get_seat(repo, issue, t.seat.as_str()) {
            Some(l) => format!(
                "{}\t{}\t{}\t{}",
                l.kind.as_str(),
                l.sender,
                l.recipient,
                l.at
            ),
            None => "-\t-\t-\t-".into(),
        };
        s.push_str(&format!(
            "# tree\t{}\t{}\t{repo}\t{issue}\t{}\t{}\t{last}\n",
            t.host,
            t.seat,
            if t.review { "review" } else { "implement" },
            t.created_at
        ));
    }
    s
}

/// Keep `tasks` current, every [`TASKS_EVERY`], until the process ends.
pub async fn run(bus: &Bus, notes_read: &Notify) {
    let mut idx = NotesIndex::default();
    let mut written: Option<String> = None;
    loop {
        let unit = hgl_ai_bus::upgrade::work().unit().await;
        if let Err(e) = keep(bus, &mut idx, &mut written, notes_read).await {
            tracing::warn!("{}: {e}", state::KEY_TASKS);
        }
        drop(unit);
        tokio::time::sleep(TASKS_EVERY).await;
    }
}

/// What a round does with `tasks`, given what it wrote last and what the key holds.
#[derive(Debug, PartialEq, Eq)]
enum Write {
    /// The same as last time: nothing.
    Keep,
    /// Put the new text.
    Put,
    /// No task: delete what the key holds (an empty value is a delete on the bus).
    Clear(String),
    /// No task, and the key holds nothing: nothing, but remember it.
    Absent,
}

fn decide(text: &str, written: Option<&str>, held: Option<&str>) -> Write {
    match (text.is_empty(), written, held) {
        (_, Some(w), _) if w == text => Write::Keep,
        (false, ..) => Write::Put,
        (true, _, Some(h)) if !h.is_empty() => Write::Clear(h.to_string()),
        (true, ..) => Write::Absent,
    }
}

pub(crate) async fn keep(
    bus: &Bus,
    idx: &mut NotesIndex,
    written: &mut Option<String>,
    notes_read: &Notify,
) -> crate::Result<()> {
    idx.refresh(bus).await?;
    // The sole Ready watcher may still be waiting for its read to fail.
    // Keep one recovery permit even if several refreshes finish first.
    notes_read.notify_one();
    let text = render(idx, &bus.trees().await?);
    if written.as_deref() == Some(text.as_str()) {
        return Ok(());
    }
    // Read only when there is nothing to put: whether an earlier text is left to clear.
    let held = if text.is_empty() {
        bus.state_get(state::KEY_TASKS).await?.map(|e| e.value)
    } else {
        None
    };
    match decide(&text, written.as_deref(), held.as_deref()) {
        Write::Keep | Write::Absent => {}
        Write::Put => {
            store::put_latest(bus, state::KEY_TASKS, &text).await?;
        }
        Write::Clear(h) => {
            store::clear_if(bus, state::KEY_TASKS, &h).await?;
        }
    }
    *written = Some(text);
    Ok(())
}

/// The coordinator's controller-inbox check and owner status reports.
pub mod inbox_watch {
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use hgl_ai_bus::{Bus, BusError, InboxCheck, InboxCheckResult, inbox_check_key};
    use hgl_ai_owner::{EVENT_VERSION, Status, event::status_subject};
    use hgl_ai_proto::{Seat, utc_stamp};
    use serde::{Deserialize, Serialize};

    const INBOX_CHECK_EVERY: Duration = Duration::from_secs(60);
    const INBOX_ALERT_EVERY: chrono::Duration = chrono::Duration::hours(1);

    #[derive(Debug, Default, Deserialize, Serialize)]
    struct InboxWatch {
        check: Option<InboxCheck>,
        last_alert: Option<DateTime<Utc>>,
        active: bool,
        pending: Option<InboxReport>,
    }

    #[derive(Debug, Deserialize, Serialize)]
    struct InboxReport {
        /// Last sequence on the status subject before this attempt.
        after: Option<u64>,
        sender: Seat,
    }

    #[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
    struct InboxStatus {
        #[serde(flatten)]
        status: Status,
        inbox_watch: DateTime<Utc>,
    }

    impl InboxWatch {
        async fn save(&self, bus: &Bus, key: &str, revision: u64) -> crate::Result<u64> {
            let value = serde_json::to_string(self).expect("inbox check encodes");
            Ok(bus.state_update(key, &value, revision).await?)
        }

        async fn finish_report(
            &mut self,
            bus: &Bus,
            key: &str,
            controller: &Seat,
            mut revision: u64,
        ) -> crate::Result<u64> {
            let (Some(check), Some(pending)) = (self.check, &self.pending) else {
                return Ok(revision);
            };
            let body = match check.result {
                InboxCheckResult::Overdue(note) if note.known => format!(
                    "Controller inbox overdue ({controller}). Oldest unread note #{} was queued at {}.",
                    note.seq,
                    utc_stamp(note.published_at)
                ),
                // Only the age is known: name no note that may have been handled.
                InboxCheckResult::Overdue(note) => format!(
                    "Controller inbox overdue ({controller}). A note has been unread since at least {}.",
                    utc_stamp(note.published_at)
                ),
                InboxCheckResult::Clear => {
                    format!("Controller inbox clear ({controller}). No overdue notes.")
                }
                InboxCheckResult::Unavailable => {
                    return Err(crate::invalid("invalid pending inbox report"));
                }
            };
            let subject = status_subject();
            let report = InboxStatus {
                status: Status {
                    v: EVENT_VERSION,
                    sender: pending.sender.clone(),
                    at: utc_stamp(check.checked_at),
                    body,
                    review_checkpoint: None,
                },
                inbox_watch: check.checked_at,
            };
            // Record the inbox result even if the owner stream is unavailable.
            if pending.after.is_none() {
                let after = bus.owner_event_last(&subject).await?.map_or(0, |m| m.seq);
                self.pending.as_mut().expect("pending report").after = Some(after);
                revision = self.save(bus, key, revision).await?;
            }
            for _ in 0..8 {
                let after = self
                    .pending
                    .as_ref()
                    .and_then(|report| report.after)
                    .expect("stored status anchor");
                if let Some(event) = bus.owner_event_next(&subject, after).await? {
                    if let Ok(mut sent) = serde_json::from_slice::<InboxStatus>(&event.payload)
                        && {
                            // The checkpoint is inherited from the predecessor and is not
                            // part of this watchdog alert's identity.
                            sent.status.review_checkpoint = None;
                            sent == report
                        }
                    {
                        self.active = matches!(check.result, InboxCheckResult::Overdue(_));
                        if self.active {
                            self.last_alert = Some(event.time);
                        }
                        self.pending = None;
                        return self.save(bus, key, revision).await;
                    }
                    // Only the first event after `after` could have won that compare-and-append.
                    // Advance the durable anchor only after ruling out our own report there.
                    self.pending.as_mut().expect("pending report").after = Some(event.seq);
                    revision = self.save(bus, key, revision).await?;
                } else {
                    let mut outgoing = report.clone();
                    if after != 0 {
                        let previous = bus.owner_event_at(after).await?;
                        outgoing.status.review_checkpoint = Status::checkpoint(&previous.payload);
                    }
                    let payload = serde_json::to_vec(&outgoing).expect("inbox report encodes");
                    match bus.publish_event_after(&subject, &payload, after).await {
                        Ok(_) | Err(BusError::Conflict { .. }) => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            Err(crate::invalid("the owner status subject kept changing"))
        }
    }

    /// Sample the controller's inbox and send any due report through the owner status feed.
    /// Concurrent rounds race on the KV revision and the status subject's last sequence.
    pub async fn check(
        bus: &Bus,
        controller: &Seat,
        sender: &Seat,
        threshold: Duration,
    ) -> crate::Result<()> {
        check_at(bus, controller, sender, threshold, &Utc::now).await
    }

    /// [`check`] with `clock` for the time of the sample, so tests script the thresholds.
    pub async fn check_at(
        bus: &Bus,
        controller: &Seat,
        sender: &Seat,
        threshold: Duration,
        clock: &(dyn Fn() -> DateTime<Utc> + Send + Sync),
    ) -> crate::Result<()> {
        match check_inbox(bus, controller, sender, threshold, clock).await {
            Err(crate::Error::Bus(BusError::Conflict { .. })) => Ok(()),
            other => other,
        }
    }

    async fn check_inbox(
        bus: &Bus,
        controller: &Seat,
        sender: &Seat,
        threshold: Duration,
        clock: &(dyn Fn() -> DateTime<Utc> + Send + Sync),
    ) -> crate::Result<()> {
        let key = inbox_check_key(controller);
        let (mut watch, revision) = match bus.state_get(&key).await? {
            Some(entry) => (
                serde_json::from_str::<InboxWatch>(&entry.value)
                    .map_err(|_| crate::invalid("invalid controller inbox check state"))?,
                entry.revision,
            ),
            None => (InboxWatch::default(), 0),
        };
        let revision = watch.finish_report(bus, &key, controller, revision).await?;
        // Deliveries the controller's bridge holds for its tick are not owed yet
        // (hgl-ai#731); a stopped controller still leaves its next tick unread.
        let read =
            tokio::time::timeout(Duration::from_secs(20), bus.oldest_waiting_note(controller))
                .await;
        let checked_at = clock();
        let result = match read {
            Ok(Ok(Some(note)))
                if (checked_at - note.published_at)
                    .to_std()
                    .is_ok_and(|age| age >= threshold) =>
            {
                InboxCheckResult::Overdue(note)
            }
            Ok(Ok(_)) => InboxCheckResult::Clear,
            _ => InboxCheckResult::Unavailable,
        };
        watch.check = Some(InboxCheck { checked_at, result });
        let send = match result {
            InboxCheckResult::Overdue(_) => watch
                .last_alert
                .is_none_or(|at| checked_at - at >= INBOX_ALERT_EVERY),
            InboxCheckResult::Clear => watch.active,
            InboxCheckResult::Unavailable => false,
        };
        if send {
            watch.pending = Some(InboxReport {
                after: None,
                sender: sender.clone(),
            });
        }
        let revision = watch.save(bus, &key, revision).await?;
        watch.finish_report(bus, &key, controller, revision).await?;
        if result == InboxCheckResult::Unavailable {
            return Err(crate::invalid("could not read the controller inbox"));
        }
        Ok(())
    }

    pub async fn run(bus: &Bus, controller: &Seat, sender: &Seat, threshold: Duration) {
        loop {
            let unit = hgl_ai_bus::upgrade::work().unit().await;
            if check(bus, controller, sender, threshold).await.is_err() {
                tracing::warn!("controller inbox watchdog could not finish its check");
            }
            drop(unit);
            tokio::time::sleep(INBOX_CHECK_EVERY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::Seat;

    /// No task: the key is never created empty (on the bus, an empty write of a key that
    /// is not there fails its compare-and-set every round).
    #[test]
    fn no_task_writes_nothing_or_clears() {
        assert_eq!(decide("", None, None), Write::Absent);
        assert_eq!(
            decide("", Some("a\n"), Some("a\n")),
            Write::Clear("a\n".into())
        );
        assert_eq!(decide("", None, Some("a\n")), Write::Clear("a\n".into()));
        assert_eq!(decide("", Some(""), None), Write::Keep);
        assert_eq!(decide("b\n", None, None), Write::Put);
        assert_eq!(decide("b\n", Some("a\n"), None), Write::Put);
        assert_eq!(decide("b\n", Some("b\n"), None), Write::Keep);
    }

    #[test]
    fn last_note_per_task_with_a_tree() {
        let mut idx = NotesIndex::default();
        let mut n = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("w1").unwrap(),
            Kind::Assign,
            "x",
        );
        n.repo = Some("alpha".into());
        n.issue = 7;
        idx.add(1, &n);
        assert_eq!(idx.get("alpha", 7).unwrap().kind, Kind::Assign);
        n.kind = Kind::Sendback;
        n.head = Some("1".repeat(40));
        idx.add(3, &n);
        n.kind = Kind::Ready;
        idx.add(2, &n);
        assert_eq!(
            idx.get("alpha", 7).unwrap().kind,
            Kind::Sendback,
            "older notes ignored"
        );
        n.issue = 8;
        idx.add(4, &n);
        let tree = |issue: u64, seat: &str| -> TreeRecord {
            serde_json::from_value(serde_json::json!({
                "host": "lab1", "seat": seat, "task": {"repo": "alpha", "issue": issue},
                "path": "/w", "created_at": "20261128T000000Z",
            }))
            .unwrap()
        };
        // Issue 7 twice (an implementor and a reviewer), 9 without a note; 8 has no tree.
        let trees = [tree(7, "w1"), tree(7, "r1"), tree(9, "w2")];
        let at = &n.created_at;
        let text = render(&idx, &trees);
        assert_eq!(
            text,
            format!(
                "alpha\t7\tsendback\tcontroller\tw1\t{at}\n\
                 # tree\tlab1\tr1\talpha\t7\timplement\t20261128T000000Z\t-\t-\t-\t-\n\
                 # tree\tlab1\tw1\talpha\t7\timplement\t20261128T000000Z\tsendback\tcontroller\tw1\t{at}\n\
                 # tree\tlab1\tw2\talpha\t9\timplement\t20261128T000000Z\t-\t-\t-\t-\n"
            )
        );
        assert!(!text.contains("/w"), "no path: {text}");
    }

    /// After a handoff each seat's tree shows its own last note; a note to `all` (`landed`)
    /// reaches every seat's.
    #[test]
    fn each_seat_its_own_last_note() {
        let mut idx = NotesIndex::default();
        let note = |from: &str, to: &str, kind: Kind| {
            let mut n = Note::new(Seat::new(from).unwrap(), Seat::new(to).unwrap(), kind, "x");
            n.repo = Some("alpha".into());
            n.issue = 7;
            n
        };
        idx.add(1, &note("controller", "w1", Kind::Assign));
        idx.add(2, &note("w1", "controller", Kind::Blocked));
        idx.add(3, &note("controller", "w2", Kind::Assign));
        assert_eq!(idx.get_seat("alpha", 7, "w1").unwrap().kind, Kind::Blocked);
        assert_eq!(idx.get_seat("alpha", 7, "w2").unwrap().kind, Kind::Assign);
        assert_eq!(idx.get("alpha", 7).unwrap().seq, 3);
        assert!(idx.get_seat("alpha", 7, "r1").is_none());
        idx.add(4, &note("controller", "all", Kind::Landed));
        for seat in ["w1", "w2", "r1"] {
            assert_eq!(
                idx.get_seat("alpha", 7, seat).unwrap().kind,
                Kind::Landed,
                "{seat}"
            );
        }
        idx.add(5, &note("controller", "w2", Kind::Note));
        assert_eq!(idx.get_seat("alpha", 7, "w2").unwrap().kind, Kind::Note);
        assert_eq!(idx.get_seat("alpha", 7, "w1").unwrap().kind, Kind::Landed);
    }
}
