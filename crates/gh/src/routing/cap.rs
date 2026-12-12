//! Repository capacity (ROLE-26). Count the work still needing a person, including
//! assignments the bridge has not yet admitted. All consumers use the same row.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hgl_ai_bus::{Bus, StreamNote, TickClock, UtcClock};
use hgl_ai_proto::capacity::{Assignment, KEY, Pull, Row, Snapshot};
use hgl_ai_proto::{
    HostRecord, Kind, Note, Role, Seat, TaskClass, TreeRecord, check_head, repo_key,
};

use crate::forge::{Forge, Round};
use crate::gate::land_check::{self as check, Facts, Shared, Status};
use crate::{Result, Settings, store};

/// A missing build is an ordinary wait. A failed read is not evidence that no build
/// failed. Let land check decide which families, delta bases and findings qualify.
pub(crate) fn counted(f: &Facts, shared: &Shared) -> (bool, String) {
    let lines = check::judge(f, shared);
    let head = f.head().unwrap_or_default();
    let reason = if lines[0].status != Status::Holds || check_head(head).is_err() {
        "pull request not current"
    } else if lines[3].status == Status::Fails {
        "findings"
    } else if f
        .evidence
        .unread
        .iter()
        .any(|h| h.as_deref().is_none_or(|h| h.eq_ignore_ascii_case(head)))
    {
        "receipt not read"
    } else if lines[1].status != Status::Holds {
        "no eligible clean review"
    } else if lines[3].status != Status::Holds {
        "findings not read"
    } else if lines[4].status == Status::Fails {
        "gate failed"
    } else if lines[5].status == Status::Fails {
        "conflict"
    } else if lines[5].status != Status::Holds
        || !f.main.as_ref().is_ok_and(|m| check_head(m).is_ok())
        || f.verdicts.is_err()
        || f.rest.predecessor.is_err()
        || matches!(
            &f.rest.tier,
            Some(Err(_) | Ok(crate::tier::LandingTier::Moved))
        )
        || (f.rest.checks.is_err()
            && (!shared.hosted.advisory || matches!(f.verdicts, Ok(check::Verdicts::Skipped))))
        || f.changes.is_err()
    {
        "record not read"
    } else {
        let mut waits = Vec::new();
        if lines[4].status == Status::Missing {
            waits.push("gate");
        }
        if lines[2].status != Status::Holds {
            waits.push("sign-off");
        }
        if waits.is_empty() {
            waits.push("landing");
        }
        return (
            false,
            format!("clean at {head}, waits for: {}", waits.join(", ")),
        );
    };
    (true, format!("{reason} at {head}"))
}

fn implementor(s: &Settings, hosts: &[HostRecord], seat: &Seat) -> bool {
    let mut records = hosts
        .iter()
        .flat_map(|h| &h.seats)
        .filter(|r| r.seat == *seat)
        .peekable();
    if records.peek().is_none() {
        return s.implementor_pool.seats.contains(seat);
    }
    records.any(|r| r.role == Role::Implementor)
}

fn exempt(s: &Settings, hosts: &[HostRecord], seat: &Seat, class: Option<TaskClass>) -> bool {
    s.preferences.iter().any(|p| {
        (p.outside_cap
            || p.note
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case("outside the cap")))
            && (p.class.is_none() || p.class == class)
            && (p.seats.contains(seat)
                || hosts
                    .iter()
                    .flat_map(|h| &h.seats)
                    .any(|r| r.seat == *seat && p.models.contains(&r.model)))
    })
}

fn fold(pending: &mut Vec<Assignment>, seq: u64, note: &Note) {
    let Some(mut task) = note.task() else { return };
    task.repo = repo_key(&task.repo);
    match note.kind {
        Kind::Assign | Kind::Sendback => {
            pending.retain(|a| a.task != task);
            pending.push(Assignment {
                task,
                seat: note.recipient.clone(),
                seq,
                class: note.class,
            });
        }
        Kind::Closed | Kind::Landed => pending.retain(|a| {
            a.task != task || !(note.recipient.is_broadcast() || a.seat == note.recipient)
        }),
        // Ready and Done do not end a task. Only a tree or an explicit end supersedes it.
        _ => {}
    }
}

#[derive(Default)]
pub(crate) struct Work {
    pub trees: Vec<TreeRecord>,
    pub pending: Vec<Assignment>,
}

impl Work {
    /// Prefer the current tree after a transfer. Ignore leftovers with a newer end.
    async fn read(
        bus: &Bus,
        s: &Settings,
        hosts: &[HostRecord],
        pending: &mut Vec<Assignment>,
    ) -> Result<Self> {
        let trees = bus.trees_strict().await?;
        let mut live = Vec::new();
        for t in trees.iter().filter(|t| {
            !t.review
                && (implementor(s, hosts, &t.seat)
                    || !hosts
                        .iter()
                        .flat_map(|h| &h.seats)
                        .any(|r| r.seat == t.seat))
        }) {
            let seq = t.handoff_seq.max(t.seq);
            if bus
                .ended_get(&t.seat, &t.task)
                .await?
                .is_none_or(|end| seq.is_some_and(|n| n > end.seq))
            {
                live.push(t.clone());
            }
        }
        // An ended tree cannot supersede a new assignment, even if it remains registered.
        let trees = live;
        let live: Vec<_> = trees
            .iter()
            .filter(|t| crate::state::current_trees(&trees, &t.task.repo, t.task.issue).contains(t))
            .cloned()
            .collect();
        pending.retain(|a| {
            !live.iter().any(|t| {
                t.task == a.task
                    && (t.seat == a.seat
                        || t.handoff_seq.max(t.seq).is_some_and(|seq| seq >= a.seq))
            })
        });
        let mut queued = Vec::new();
        for a in pending.iter().filter(|a| implementor(s, hosts, &a.seat)) {
            if bus
                .ended_get(&a.seat, &a.task)
                .await?
                .is_none_or(|end| end.seq < a.seq)
            {
                queued.push(a.clone());
            }
        }
        // Retire ended assignments from the cursor as well as this observation.
        pending
            .retain(|a| !implementor(s, hosts, &a.seat) || queued.iter().any(|q| q.seq == a.seq));
        for seat in hosts
            .iter()
            .flat_map(|h| &h.seats)
            .filter(|r| r.role == Role::Implementor)
        {
            if let Some(turn) = seat.turn.as_ref().filter(|t| !t.review)
                && let Some(task) = &turn.task
                && !live.iter().any(|t| &t.task == task)
                && !queued.iter().any(|a| &a.task == task)
                && bus
                    .ended_get(&seat.seat, task)
                    .await?
                    .is_none_or(|end| turn.through.is_none_or(|seq| seq > end.seq))
            {
                queued.push(Assignment {
                    task: task.clone(),
                    seat: seat.seat.clone(),
                    seq: turn.through.unwrap_or(0),
                    class: None,
                });
            }
        }
        Ok(Self {
            trees: live,
            pending: queued,
        })
    }

    fn recount(&self, s: &Settings, hosts: &[HostRecord], repo: &str, row: &mut Row) {
        let mut tasks = BTreeSet::new();
        let mut exemptions = BTreeMap::new();
        let bindings = self
            .trees
            .iter()
            .map(|t| (&t.task, &t.seat, t.class, t.branch.as_deref()))
            .chain(
                self.pending
                    .iter()
                    .map(|a| (&a.task, &a.seat, a.class, None)),
            );
        for (task, seat, class, branch) in
            bindings.filter(|(task, ..)| task.repo.eq_ignore_ascii_case(repo))
        {
            let outside = exempt(s, hosts, seat, class);
            let mut found = false;
            for p in &row.pulls {
                if p.number == task.issue || (branch.is_some() && p.branch.as_deref() == branch) {
                    *exemptions.entry(p.number).or_insert(true) &= outside;
                    found = true;
                }
            }
            if !found && !outside {
                tasks.insert(task.issue);
            }
        }
        for p in &mut row.pulls {
            p.exempt = exemptions.get(&p.number) == Some(&true);
        }
        row.tasks = tasks.into_iter().collect();
        row.count = row.total();
    }
}

/// In-memory cursor for the coordinator. Rebuilt from retained notes after a restart.
/// Keep only the notes land check reads and assignments still in transit.
#[derive(Default)]
pub(crate) struct History {
    through: u64,
    pending: Vec<Assignment>,
    notes: Vec<StreamNote>,
    git: BTreeMap<String, check::RoundGit>,
}

impl History {
    pub(crate) async fn publish<F: Forge>(
        &mut self,
        forge_for: &impl Fn(&str) -> Result<F>,
        bus: &Bus,
        s: &Settings,
        round: &Round,
        cadence: Duration,
    ) -> Result<(Snapshot, Work)> {
        let observed = UtcClock.now_secs();
        let hosts = bus.hosts().await?;
        while let (page, Some(last)) = bus.read_note_history_page(self.through + 1, 1000).await? {
            for n in page {
                fold(&mut self.pending, n.seq, &n.note);
                if (n.note.recipient == s.controller || n.note.recipient == s.coord_seat)
                    && !hgl_ai_proto::build::is_build_address(&n.note.sender)
                    && matches!(n.note.kind, Kind::Receipt | Kind::Note)
                {
                    self.notes.push(n);
                }
            }
            self.through = last;
        }
        // Bound the cache by the same retention as the notes stream.
        self.notes.retain(|n| {
            hgl_ai_proto::parse_stamp(&n.note.created_at).is_some_and(|at| {
                observed.saturating_sub(at.timestamp())
                    <= hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64
            })
        });
        let work = Work::read(bus, s, &hosts, &mut self.pending).await?;
        let mut snapshot = Snapshot {
            observed,
            cadence_secs: cadence.as_secs(),
            through: self.through,
            pending: self
                .pending
                .iter()
                .filter(|a| implementor(s, &hosts, &a.seat))
                .cloned()
                .collect(),
            repos: BTreeMap::new(),
        };
        let seats = check::Seats::from_hosts(&hosts);
        let evidence = check::evidence(self.notes.iter().cloned(), &s.owner, &s.controller, &seats);
        for reading in &round.repos {
            let repo = &reading.repo;
            let Some(pulls) = reading.pulls.as_ref().filter(|ps| {
                reading.complete
                    && !reading.more
                    && ps.len() == reading.listed
                    && reading.total.is_none_or(|n| n == ps.len() as u64)
            }) else {
                continue;
            };
            let cap = s.open_pr_caps.get(repo).copied();

            let forge = forge_for(repo)?;
            let (shared, facts) = Box::pin(check::round_facts(
                &forge,
                s,
                bus,
                reading,
                &evidence,
                self.git.entry(repo.clone()).or_default(),
            ))
            .await?;
            let mut row = Row {
                cap,
                main: reading.main.clone(),
                ..Default::default()
            };
            for p in pulls {
                let (counts, reason) = if p.draft {
                    (true, "draft".into())
                } else if let Some(f) = facts.iter().find(|f| f.pr == p.number) {
                    counted(f, &shared)
                } else if let Some(ev) = evidence.get(&(repo_key(repo), p.number)) {
                    if ev.reviews.iter().any(|r| !r.clean && r.head == p.head) {
                        (true, format!("findings at {}", p.head))
                    } else {
                        (true, "no eligible clean review".into())
                    }
                } else {
                    (true, "no review yet".into())
                };
                let comments = p
                    .conversation
                    .gap
                    .as_ref()
                    .map_or(&p.conversation.read, |g| &g.after);
                let trusted = crate::bot::by_note_authors(comments, &s.note_authors);
                row.pulls.push(Pull {
                    ready: !p.draft
                        && !p.cross_repository
                        && check_head(&p.head).is_ok()
                        && crate::bot::ready_mark(&trusted, &p.head).at.is_some(),
                    number: p.number,
                    head: p.head.clone(),
                    branch: (!p.cross_repository).then(|| p.branch.clone()),
                    clean: !counts,
                    exempt: false,
                    reason,
                });
            }
            work.recount(s, &hosts, repo, &mut row);
            snapshot.repos.insert(repo.clone(), row);
        }
        store::put_latest(
            bus,
            KEY,
            &serde_json::to_string(&snapshot).expect("caps encode"),
        )
        .await?;
        Ok((snapshot, work))
    }
}

/// The picker and assignment path recheck any release against the current head.
/// A push or a new review can consume a slot between coordinator rounds.
pub(crate) async fn refresh<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    repo: &str,
) -> Result<(Snapshot, Work)> {
    let mut snapshot = bus
        .state_get(KEY)
        .await?
        .and_then(|v| Snapshot::read(&v.value, UtcClock.now_secs()))
        .unwrap_or_default();

    let mut tail = Vec::new();
    let mut ended = BTreeSet::new();
    while let (page, Some(last)) = bus
        .read_note_history_page(snapshot.through + 1, 1000)
        .await?
    {
        for n in page {
            if n.note.kind.ends_task()
                && let Some(task) = n.note.task()
            {
                ended.insert((repo_key(&task.repo), task.issue));
            }
            fold(&mut snapshot.pending, n.seq, &n.note);
            if n.note.kind == Kind::Receipt && hgl_ai_proto::build::is_build_address(&n.note.sender)
            {
                if let Ok(b) = serde_json::from_str::<hgl_ai_proto::build::Summary>(&n.note.body)
                    && b.status == hgl_ai_proto::build::BuildStatus::Fail
                    && let Some(row) = snapshot.repos.get_mut(&b.repo)
                    && b.base_sha == row.main
                    && let Some(pr) = row.pulls.iter_mut().find(|p| {
                        p.clean && Some(p.number) == b.issue && Some(&p.head) == b.head.as_ref()
                    })
                {
                    pr.clean = false;
                    pr.reason = format!("gate failed at {}", pr.head);
                }
            } else if n.note.recipient == s.controller || n.note.recipient == s.coord_seat {
                tail.push(n);
            }
        }
        snapshot.through = last;
    }
    let work = Work::read(bus, s, hosts, &mut snapshot.pending).await?;
    let changes = check::evidence(
        tail,
        &s.owner,
        &s.controller,
        &check::Seats::from_hosts(hosts),
    );
    for (name, row) in &mut snapshot.repos {
        if name != repo && !work.trees.iter().any(|t| t.task.repo == *name) {
            continue;
        }
        if row.pulls.iter().any(|p| p.clean) {
            let current = async {
                let forge = forge_for(name)?;
                let main = forge.main_head(name).await?;
                let pulls = forge.open_pulls(name).await?;
                Ok::<_, crate::Error>((main, pulls))
            }
            .await;
            for p in &mut row.pulls {
                let changed = changes.get(&(name.clone(), p.number)).is_some_and(|e| {
                    e.reviews.iter().any(|r| r.head == p.head && !r.clean)
                        || e.objections.iter().any(|r| r.head == p.head)
                        || !e.unread.is_empty()
                });
                if p.clean
                    && (changed
                        || !current.as_ref().is_ok_and(|(main, pulls)| {
                            Some(main) == row.main.as_ref()
                                && pulls.iter().any(|q| {
                                    q.number == p.number
                                        && !q.draft
                                        && q.head == p.head
                                        && p.branch.as_deref() == Some(&q.branch)
                                        && q.head_repo
                                            .as_deref()
                                            .is_some_and(|r| r.eq_ignore_ascii_case(&s.full(name)))
                                })
                        }))
                {
                    p.clean = false;
                    p.reason = if changed {
                        format!("findings at {}", p.head)
                    } else {
                        "head or main not confirmed".into()
                    };
                }
            }
        }
        // An absent tree alone cannot withdraw a counted task between rounds.
        let prior = std::mem::take(&mut row.tasks);
        work.recount(s, hosts, name, row);
        row.tasks.extend(
            prior
                .into_iter()
                .filter(|i| !ended.contains(&(name.clone(), *i))),
        );
        row.tasks.sort_unstable();
        row.tasks.dedup();
        row.count = row.total();
    }
    Ok((snapshot, work))
}

fn decision(snapshot: &Snapshot, repo: &str, limit: u32) -> std::result::Result<String, String> {
    let Some(row) = snapshot.repos.get(repo).filter(|r| r.cap == Some(limit)) else {
        return Err(format!("cap not read: {repo}"));
    };
    if row.available() {
        return Ok(format!("cap: {} of {limit}", row.count));
    }
    let reasons = row
        .pulls
        .iter()
        .filter(|p| !p.clean && !p.exempt)
        .map(|p| {
            format!(
                "#{} {}",
                p.number,
                hgl_ai_proto::redact::single_line(&p.reason, 160)
            )
        })
        .chain(
            row.tasks
                .iter()
                .map(|i| format!("task #{i} no open pull request")),
        )
        .collect::<Vec<_>>();
    Err(format!(
        "cap reached: {repo} {} of {limit} ({})",
        row.count,
        reasons.join(", ")
    ))
}

pub(crate) fn check_limit(
    s: &Settings,
    snapshot: &Snapshot,
    repo: &str,
) -> std::result::Result<Option<String>, String> {
    s.open_pr_caps
        .get(repo)
        .map(|limit| decision(snapshot, repo, *limit))
        .transpose()
}

fn repo_refusal(
    s: &Settings,
    hosts: &[HostRecord],
    snapshot: &Snapshot,
    repo: &str,
    note: &Note,
    over_cap: Option<&str>,
) -> Option<String> {
    if note.kind != Kind::Assign
        || over_cap.is_some()
        || exempt(s, hosts, &note.recipient, note.class)
    {
        return None;
    }
    check_limit(s, snapshot, repo).err()
}

pub async fn assignment<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    note: &Note,
    over_cap: Option<&str>,
    second_task: Option<&str>,
) -> Result<Option<String>> {
    let Some(task) = note.task() else {
        return Ok(None);
    };
    if note.kind != Kind::Assign || !implementor(s, hosts, &note.recipient) {
        return Ok(None);
    }
    let repo = repo_key(&task.repo);

    let (snapshot, work) = refresh(forge_for, bus, s, hosts, &repo).await?;
    if let Some(a) = work
        .pending
        .iter()
        .find(|a| a.task.issue == task.issue && a.task.repo == repo)
    {
        return Ok((a.seat != note.recipient)
            .then(|| format!("task {repo}#{} is already held by {}", task.issue, a.seat)));
    }
    if let Some(why) = repo_refusal(s, hosts, &snapshot, &repo, note, over_cap) {
        return Ok(Some(why));
    }
    if second_task.is_none()
        && let Some(why) =
            crate::routing::worker::assign_limit(forge_for, s, &note.recipient, &snapshot, &work)
                .await?
    {
        return Ok(Some(why));
    }
    if let Some(reason) = second_task {
        record(bus, note, "second-task", reason).await?;
    }
    if let Some(reason) = over_cap {
        record(bus, note, "over-cap", reason).await?;
    }
    Ok(None)
}

async fn record(bus: &Bus, note: &Note, flag: &str, reason: &str) -> Result<()> {
    let reason = hgl_ai_proto::redact::single_line(reason.trim(), 300);
    if reason.is_empty() {
        return Err(crate::invalid(format!("--{flag} needs a reason")));
    }
    bus.decision_append(&format!(
        "{} {} assign {}#{} to {} --{flag} {reason}",
        note.created_at,
        note.sender,
        note.repo.as_deref().unwrap_or_default(),
        note.issue,
        note.recipient
    ))
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_stale_and_inconsistent_rows_never_free_capacity() {
        let mut snapshot = Snapshot {
            observed: 100,
            cadence_secs: 30,
            ..Default::default()
        };
        assert!(decision(&snapshot, "demo", 2).is_err());
        snapshot.repos.insert(
            "demo".into(),
            Row {
                cap: Some(2),
                ..Default::default()
            },
        );
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(Snapshot::read(&encoded, 161).is_none());
        assert!(Snapshot::read(&encoded, 99).is_none());
        assert_eq!(
            decision(&Snapshot::read(&encoded, 160).unwrap(), "demo", 2).unwrap(),
            "cap: 0 of 2"
        );
        assert!(decision(&snapshot, "demo", 3).is_err());
        snapshot.repos.get_mut("demo").unwrap().tasks.push(1);
        assert!(Snapshot::read(&serde_json::to_string(&snapshot).unwrap(), 105).is_none());
    }

    #[test]
    fn seven_pending_plus_a_draft_block_the_ninth_but_allow_followups_and_exceptions() {
        let mut s = crate::testutil::settings();
        s.open_pr_caps.insert("demo".into(), 8);
        let mut snapshot = Snapshot::default();
        let mut work = Work::default();
        let mut row = Row {
            cap: Some(8),
            pulls: vec![Pull {
                number: 101,
                head: "a".repeat(40),
                branch: Some("work".into()),
                reason: "draft".into(),
                ready: false,
                clean: false,
                exempt: false,
            }],
            ..Default::default()
        };
        let mut note = Note::new(
            s.controller.clone(),
            Seat::new("w8").unwrap(),
            Kind::Assign,
            "work",
        );
        note.repo = Some("demo".into());
        for i in 1..=7 {
            note.issue = i;
            note.recipient = Seat::new(format!("w{i}")).unwrap();
            fold(&mut work.pending, i, &note);
        }
        work.recount(&s, &[], "demo", &mut row);
        assert_eq!(row.count, 8);
        snapshot.repos.insert("demo".into(), row);
        note.issue = 8;
        note.recipient = Seat::new("w8").unwrap();
        let refusal = |settings: &Settings, n: &Note, reason| {
            repo_refusal(settings, &[], &snapshot, "demo", n, reason)
        };
        assert_eq!(
            refusal(&s, &note, None),
            check_limit(&s, &snapshot, "demo").err()
        );
        assert!(
            refusal(&s, &note, None)
                .unwrap()
                .contains("cap reached: demo 8 of 8")
        );
        assert!(refusal(&s, &note, Some("expedite")).is_none());
        note.kind = Kind::Sendback;
        assert!(refusal(&s, &note, None).is_none());
        note.kind = Kind::Assign;
        s.preferences.push(hgl_ai_config::Preference {
            seats: vec![note.recipient.clone()],
            outside_cap: true,
            ..Default::default()
        });
        assert!(refusal(&s, &note, None).is_none());
        fold(&mut work.pending, 8, &note);
        let row = snapshot.repos.get_mut("demo").unwrap();
        work.recount(&s, &[], "demo", row);
        assert_eq!(row.count, 8);
        note.issue = 7;
        note.recipient = Seat::new("w7").unwrap();
        note.kind = Kind::Closed;
        fold(&mut work.pending, 9, &note);
        work.recount(&s, &[], "demo", row);
        assert_eq!(row.count, 7);
        assert!(row.available());
    }

    #[test]
    fn a_task_counts_once_from_assignment_until_its_open_pull() {
        let s = crate::testutil::settings();
        let mut work = Work::default();
        let mut n = Note::new(
            s.controller.clone(),
            Seat::new("worker").unwrap(),
            Kind::Assign,
            "work",
        );
        n.repo = Some("demo".into());
        n.issue = 1;
        fold(&mut work.pending, 1, &n);
        fold(&mut work.pending, 2, &n);
        let mut row = Row::default();
        work.recount(&s, &[], "demo", &mut row);
        assert_eq!(row.tasks, [1]);
        row.pulls.push(Pull {
            number: 2,
            head: "a".repeat(40),
            branch: Some("work".into()),
            reason: "draft".into(),
            ready: false,
            clean: false,
            exempt: false,
        });
        work.trees.push(serde_json::from_value(serde_json::json!({
          "host":"test","seat":"worker","task":{"repo":"demo","issue":1},"path":"unused","created_at":"now","branch":"work"
        })).unwrap());
        work.pending.clear();
        work.recount(&s, &[], "demo", &mut row);
        assert_eq!(row.count, 1);
        assert!(row.tasks.is_empty());
        row.pulls[0].clean = true;
        work.recount(&s, &[], "demo", &mut row);
        assert_eq!(row.count, 0);
    }
}
