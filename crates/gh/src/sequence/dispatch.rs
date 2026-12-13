//! Read-side eligibility for a sequence. A dispatch must take a fresh reading.

#[cfg(test)]
mod tests;
mod usage;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{HOSTS_TTL, StateEntry};
use hgl_ai_owner::{Thread, matching_question_label};
use hgl_ai_proto::{HostRecord, Mode, Seat, SeatRecord, TreeRecord, parse_stamp, utc_stamp};
use hgl_ai_proto::{dispatch_hold, redact::single_line};
use serde::Serialize;

use crate::forge::{Forge, IssueRef};
use crate::{Settings, state};

use super::{Binding, Item, LandingProof, Start, TaskSequence};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Block {
    pub code: &'static str,
    pub reference: String,
    pub since: String,
    pub detail: String,
    pub clears: &'static str,
}

impl Block {
    pub(super) fn new(
        code: &'static str,
        reference: impl Into<String>,
        since: impl Into<String>,
        detail: impl Into<String>,
        clears: &'static str,
    ) -> Self {
        Self {
            code,
            reference: reference.into(),
            since: since.into(),
            detail: detail.into(),
            clears,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Assignment {
    pub seat: Seat,
    pub tree_host: String,
    pub handoff_seq: Option<u64>,
    pub created_at: String,
}

impl From<&TreeRecord> for Assignment {
    fn from(tree: &TreeRecord) -> Self {
        Self {
            seat: tree.seat.clone(),
            tree_host: tree.host.clone(),
            handoff_seq: tree.handoff_seq.max(tree.seq),
            created_at: tree.created_at.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Dispatch {
    pub item: String,
    pub host: Option<String>,
    pub assignment: Option<Assignment>,
    pub waiver: Option<String>,
    /// How an eligible item starts on the assigned seat.
    pub start: Option<Start>,
    #[serde(flatten)]
    pub verdict: Verdict,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Verdict {
    Eligible,
    Blocked { reasons: Vec<Block> },
    Complete,
}

impl Dispatch {
    pub(super) fn new(item: &Item, verdict: Verdict) -> Self {
        Self {
            item: item.id.clone(),
            host: None,
            assignment: None,
            waiver: None,
            start: None,
            verdict,
        }
    }
}

impl Assignment {
    fn reference(&self) -> String {
        self.handoff_seq.map_or_else(
            || format!("HGL_TREES {}/{}", self.tree_host, self.seat),
            |seq| format!("HGL_TREES handoff #{seq}"),
        )
    }
}

struct Checks {
    now: DateTime<Utc>,
    reasons: Vec<Block>,
}

impl Checks {
    fn unavailable(&mut self, reference: impl Into<String>) {
        self.reasons.push(Block::new(
            "record_unavailable",
            reference,
            utc_stamp(self.now),
            "required evidence is missing or unreadable",
            "restore the authoritative record and recheck",
        ));
    }

    fn report(
        &mut self,
        code: &'static str,
        reference: impl Into<String>,
        since: &str,
        detail: impl Into<String>,
        clears: &'static str,
    ) {
        let since = parse_stamp(since).unwrap_or(self.now);
        self.reasons.push(Block::new(
            code,
            reference,
            utc_stamp(since),
            detail,
            clears,
        ));
    }

    fn mode(&mut self, mode: Option<&StateEntry>) {
        let Some(mode) = mode else { return };
        match mode.value.trim().parse::<Mode>() {
            Ok(Mode::Normal) => {}
            Ok(Mode::Drain) => self.report(
                "drain",
                "HGL_STATE/mode",
                &state_time(mode, self.now),
                "fleet is draining",
                "return the fleet to normal mode",
            ),
            Err(_) => self.unavailable("HGL_STATE/mode"),
        }
    }

    fn holds(&mut self, value: Option<&str>, host: &str, seat: &Seat, controller: &Seat) {
        let Ok(holds) = dispatch_hold::Holds::parse(value) else {
            self.unavailable("HGL_STATE/dispatch.hold");
            return;
        };
        if holds.holding(host, seat, controller).is_none() {
            return;
        }
        for hold in holds
            .holds
            .iter()
            .filter(|h| h.covers(host, seat, controller))
        {
            self.report(
                "dispatch_hold",
                format!("dispatch.hold #{}", hold.id),
                &hold.at,
                single_line(&hold.reason, dispatch_hold::MAX_REASON),
                "clear the dispatch hold",
            );
        }
    }

    fn serving<'a>(
        &mut self,
        hosts: &'a [HostRecord],
        seat: &Seat,
    ) -> Option<(&'a HostRecord, &'a SeatRecord)> {
        let mut matching = hosts.iter().flat_map(|host| {
            host.seats
                .iter()
                .filter(move |entry| &entry.seat == seat)
                .map(move |entry| (host, entry))
        });
        let Some((host, entry)) = matching.next().filter(|_| matching.next().is_none()) else {
            self.report(
                "seat_unavailable",
                "HGL_HOSTS",
                "",
                "expected one serving bridge for the assigned seat",
                "restore a single live bridge advertisement for the assigned seat",
            );
            return None;
        };
        if !parse_stamp(&host.updated_at)
            .is_some_and(|at| (self.now - at).to_std().is_ok_and(|age| age < HOSTS_TTL))
        {
            self.unavailable("HGL_HOSTS heartbeat");
            return None;
        }
        if !host.power.awake() {
            self.report(
                "host_asleep",
                "HGL_HOSTS",
                &host.updated_at,
                "serving host is asleep",
                "wait for its bridge to resume serving the seat",
            );
        }
        if let Some(bridge) = &host.bridge
            && (bridge.upgrading || bridge.draining_since.is_some())
        {
            self.report(
                "bridge_draining",
                "HGL_HOSTS",
                bridge.draining_since.as_deref().unwrap_or(&host.updated_at),
                "serving bridge is draining",
                "wait for a serving bridge to take the seat",
            );
        }
        if let Some(turn) = &entry.turn {
            let reference = turn.through.map_or_else(
                || "HGL_HOSTS turn".into(),
                |seq| format!("turn through note #{seq}"),
            );
            self.report(
                "active_turn",
                reference,
                &turn.started_at,
                "assigned seat has an active turn",
                "wait for the turn to finish and recheck the item",
            );
        }
        Some((host, entry))
    }

    fn assignment(&mut self, assignment: Option<&Assignment>, planned: &Seat) {
        let Some(assignment) = assignment else {
            self.report(
                "assignment_missing",
                "HGL_TREES",
                "",
                "task has no unique current assignment",
                "restore a single current task assignment",
            );
            return;
        };
        if &assignment.seat != planned {
            self.report(
                "reassigned",
                assignment.reference(),
                "",
                format!("task is now assigned to {}", assignment.seat),
                "register the new seat at the current sequence revision",
            );
        }
    }

    fn label(&mut self, issue: &IssueRef, found: &[String], labels: &[String]) {
        if let Some(label) = matching_question_label(found, labels) {
            self.report(
                "owner_question_label",
                issue_ref(issue),
                "",
                format!(
                    "owner-question label {} is present",
                    single_line(label, 100)
                ),
                "remove the configured owner-question label after resolving the question",
            );
        }
    }
}

fn issue_ref(issue: &IssueRef) -> String {
    format!("{}#{}", issue.full_repo, issue.number)
}

fn state_time(entry: &StateEntry, now: DateTime<Utc>) -> String {
    utc_stamp(DateTime::from_timestamp(entry.created, 0).unwrap_or(now))
}

impl<F: Forge> TaskSequence<'_, F> {
    /// The dispatch hold covering `seat` on a host that advertises it, in any phase
    /// (hgl-ai#1467); a reading that fails says so.
    pub(super) async fn covering_hold(&self, settings: &Settings, seat: &Seat) -> Option<String> {
        let (holds, hosts) = tokio::join!(self.bus.state_get(dispatch_hold::KEY), self.bus.hosts());
        let read = holds.ok().and_then(|entry| {
            dispatch_hold::Holds::parse(entry.as_ref().map(|e| e.value.as_str())).ok()
        });
        let (Some(holds), Ok(hosts)) = (read, hosts) else {
            return Some("dispatch holds could not be read".into());
        };
        hosts
            .iter()
            .filter(|host| host.seats.iter().any(|entry| &entry.seat == seat))
            .find_map(|host| holds.holding(&host.host, seat, &settings.controller))
            .map(|hold| single_line(&hold.describe(), 300))
    }

    /// Re-read the serving host and its dispatch gates after the forge reads.
    pub(super) async fn publication_blocks(
        &self,
        settings: &Settings,
        seat: &Seat,
        now: impl Fn() -> DateTime<Utc>,
    ) -> Vec<Block> {
        let hosts = self.bus.dispatch_hosts(now()).await;
        let (mode, holds) = tokio::join!(
            self.bus.state_get("mode"),
            self.bus.state_get(dispatch_hold::KEY),
        );
        // A heartbeat can advance during the pass, even during the host read.
        let mut checks = Checks {
            now: now(),
            reasons: vec![],
        };
        match mode {
            Ok(mode) => checks.mode(mode.as_ref()),
            Err(_) => checks.unavailable("HGL_STATE/mode"),
        }
        match (holds, hosts) {
            (Ok(holds), Ok(hosts)) => {
                if let Some((host, _)) = checks.serving(&hosts, seat) {
                    checks.holds(
                        holds.as_ref().map(|entry| entry.value.as_str()),
                        &host.host,
                        seat,
                        &settings.controller,
                    );
                }
            }
            (Err(_), _) => checks.unavailable("HGL_STATE/dispatch.hold"),
            (_, Err(_)) => checks.unavailable("HGL_HOSTS"),
        }
        checks.reasons
    }

    pub(super) async fn due_dispatch(
        &self,
        settings: &Settings,
        now: impl Fn() -> DateTime<Utc>,
        planned: &Seat,
        item: &Item,
        proof: &LandingProof,
        branch: Option<&str>,
    ) -> Dispatch {
        let (mode, holds, trees, hosts, threads, policy) = tokio::join!(
            self.bus.state_get("mode"),
            self.bus.state_get(dispatch_hold::KEY),
            self.bus.trees_strict(),
            self.bus.dispatch_hosts(now()),
            self.bus.threads_strict::<Thread>(),
            self.bus.state_get(hgl_ai_proto::usage_dispatch::KEY),
        );
        // A bridge can refresh during the predecessor or host read.
        let mut checks = Checks {
            now: now(),
            reasons: vec![],
        };
        match mode {
            Ok(mode) => checks.mode(mode.as_ref()),
            Err(_) => checks.unavailable("HGL_STATE/mode"),
        }
        let mut start = None;
        let assignment = match trees {
            Ok(trees) => {
                let tree = state::current_implementor(&trees, &self.task.repo, self.task.issue);
                let assignment = tree.map(Assignment::from);
                if tree.is_none() {
                    match self.cleaned_up(settings, planned, proof).await {
                        Ok(true) => start = Some(Start::Assign),
                        Ok(false) => checks.assignment(None, planned),
                        Err(_) => checks.unavailable("HGL_ENDED"),
                    }
                } else {
                    checks.assignment(assignment.as_ref(), planned);
                }
                if let Some(tree) = tree.filter(|tree| &tree.seat == planned) {
                    if branch.is_some() && tree.branch.as_deref() == branch {
                        checks.report(
                            "predecessor_cleanup",
                            assignment
                                .as_ref()
                                .map_or_else(String::new, Assignment::reference),
                            &proof.acknowledged_at,
                            "the landed item's tree is still registered",
                            "wait for the seat's bridge to process the landed note",
                        );
                    } else {
                        start = Some(Start::Note);
                    }
                }
                assignment
            }
            Err(_) => {
                checks.unavailable("HGL_TREES");
                None
            }
        };
        let target = assignment
            .as_ref()
            .map_or(planned, |assigned| &assigned.seat);
        let serving = match &hosts {
            Ok(hosts) => checks.serving(hosts, target),
            Err(_) => {
                checks.unavailable("HGL_HOSTS");
                None
            }
        };
        let host = serving.map(|(host, _)| host.host.clone());
        match holds {
            Ok(holds) => checks.holds(
                holds.as_ref().map(|entry| entry.value.as_str()),
                host.as_deref().unwrap_or_default(),
                target,
                &settings.controller,
            ),
            Err(_) => checks.unavailable("HGL_STATE/dispatch.hold"),
        }
        self.check_questions(&mut checks, settings, &proof.binding, item, threads.ok())
            .await;
        if let Some(assigned) = &assignment {
            match self.bus.ended_get(target, self.task).await {
                Ok(Some(ended)) if assigned.handoff_seq.is_none_or(|seq| ended.seq >= seq) => {
                    checks.report(
                        "assignment_ended",
                        format!("HGL_ENDED note #{}", ended.seq),
                        &ended.ended_at,
                        "the task assignment ended",
                        "a new authorized assignment is required to resume",
                    );
                }
                Ok(_) => {}
                Err(_) => checks.unavailable("HGL_ENDED"),
            }
        }
        let waiver = self
            .check_usage(&mut checks, target, serving, policy.ok().flatten())
            .await;
        if checks.reasons.is_empty() {
            let current = self.bus.trees_strict().await;
            match current {
                Ok(trees)
                    if state::current_implementor(&trees, &self.task.repo, self.task.issue)
                        .map(Assignment::from)
                        == assignment => {}
                Ok(_) => checks.report(
                    "assignment_changed",
                    "HGL_TREES",
                    "",
                    "assignment changed during evaluation",
                    "read the current assignment and recheck dispatch",
                ),
                Err(_) => checks.unavailable("HGL_TREES"),
            }
        }
        let verdict = if checks.reasons.is_empty() {
            Verdict::Eligible
        } else {
            Verdict::Blocked {
                reasons: checks.reasons,
            }
        };
        Dispatch {
            item: item.id.clone(),
            host,
            assignment,
            waiver,
            start: start.filter(|_| matches!(verdict, Verdict::Eligible)),
            verdict,
        }
    }

    /// The predecessor's own `landed` note ended the planned seat's tree (PROTO-14), so the
    /// assignment continues with a fresh `assign` rather than counting as missing.
    async fn cleaned_up(
        &self,
        settings: &Settings,
        planned: &Seat,
        proof: &LandingProof,
    ) -> hgl_ai_bus::Result<bool> {
        let Some(ended) = self.bus.ended_get(planned, self.task).await? else {
            return Ok(false);
        };
        let notes = self
            .bus
            .read_notes(
                &[planned.clone(), Seat::broadcast()],
                ended.seq,
                1,
                std::time::Duration::ZERO,
            )
            .await?;
        Ok(notes.first().is_some_and(|landed| {
            let note = &landed.note;
            landed.seq == ended.seq
                && note.kind == hgl_ai_proto::Kind::Landed
                && note.sender == settings.controller
                && note.task().as_ref() == Some(self.task)
                && note.pr == Some(proof.binding.pr)
                && note
                    .base
                    .as_deref()
                    .is_some_and(|merge| merge.eq_ignore_ascii_case(&proof.merge))
        }))
    }

    async fn check_questions(
        &self,
        checks: &mut Checks,
        settings: &Settings,
        binding: &Binding,
        item: &Item,
        threads: Option<Vec<Thread>>,
    ) {
        let mut scope = std::collections::BTreeSet::from([self.task.issue, binding.pr]);
        scope.extend(item.related_issues.iter().copied());
        let full = self.full_repo.to_ascii_lowercase();
        let labels = settings.gate_rules(&self.task.repo).owner_question_labels;
        if !labels.is_empty() {
            for number in scope.iter().copied() {
                let issue = IssueRef::new(&full, number);
                match self.forge.issue_labels(&issue).await {
                    Ok(Some(found)) => checks.label(&issue, &found, &labels),
                    _ => checks.unavailable(issue_ref(&issue)),
                }
            }
        }
        let Some(threads) = threads else {
            checks.unavailable("HGL_THREADS");
            return;
        };
        for thread in &threads {
            if let Some((repo, number)) = thread.open_question_issue(|repo| settings.full(repo))
                && repo == full
                && scope.contains(&number)
            {
                checks.report(
                    "owner_question",
                    single_line(&thread.id, 100),
                    &thread.created_at,
                    format!("open owner question for {repo}#{number}"),
                    "answer or withdraw this question",
                );
            }
        }
    }
}
