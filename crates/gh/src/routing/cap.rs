//! Repository capacity (ROLE-26). Count the work still needing a person, including
//! assignments the bridge has not yet admitted. All consumers use the same row.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hgl_ai_bus::{Bus, StreamNote, TickClock, UtcClock};
use hgl_ai_proto::capacity::{self, Assignment, KEY, Pull, Row, Snapshot};
use hgl_ai_proto::{
    HostRecord, Kind, Note, Role, Seat, TaskClass, TreeRecord, check_head, repo_key,
};

use crate::exec::{GhCli, GhLaunch, ReadOnly};
use crate::forge::{Forge, LandPull, OpenPull, Round};
use crate::gate::land_check::{self as check, Facts, Shared, Status};
use crate::{Result, Settings, store};

/// Resolve lazily so work in one repository neither needs nor inherits
/// another repository's executor. Each adapter also sees hub thread resolutions.
pub struct Dispatch<'a> {
    settings: &'a Settings,
    bus: &'a Bus,
    launch: GhLaunch,
    readers: BTreeMap<String, std::sync::OnceLock<Result<ReadOnly<GhCli>>>>,
}

impl<'a> Dispatch<'a> {
    pub fn new(settings: &'a Settings, bus: &'a Bus, launch: GhLaunch) -> Self {
        let readers = settings
            .repos
            .iter()
            .map(|r| (repo_key(r), std::sync::OnceLock::new()))
            .collect();
        Self {
            settings,
            bus,
            launch,
            readers,
        }
    }

    pub fn adapters<'b>(
        &'b self,
    ) -> impl Fn(&str) -> Result<crate::forge::Adapter<'b, ReadOnly<GhCli>>> + 'b {
        move |repo| {
            let cell = self
                .readers
                .get(&repo_key(repo))
                .ok_or_else(|| crate::invalid("unknown dispatch repository"))?;
            let gh = cell
                .get_or_init(|| GhCli::for_repo(self.settings, repo, self.launch).map(ReadOnly))
                .as_ref()
                .map_err(|_| crate::invalid("could not read dispatch repository credential"))?;
            Ok(crate::forge::for_repo(gh, self.settings, repo)?.with_hub(Some(self.bus)))
        }
    }
}

/// A missing build is an ordinary wait. A failed read is not evidence that no build
/// failed. Let land check decide which families, delta bases and findings qualify.
pub(crate) fn counted(f: &Facts, shared: &Shared) -> (bool, String) {
    // ROLE-26: capacity frees only on an eligible clean review at the current head.
    let current;
    let f = if f.carry.as_ref().is_ok_and(Option::is_none)
        && f.review_chain.as_ref().is_ok_and(Option::is_none)
        && f.same_patch.as_ref().is_ok_and(Option::is_none)
    {
        f
    } else {
        current = Facts {
            carry: Ok(None),
            review_chain: Ok(None),
            same_patch: Ok(None),
            ..f.clone()
        };
        &current
    };
    let (lines, clean) = check::reviewed_decision(f, shared);
    let head = f.head().unwrap_or_default();
    let reason = if let Some(why) = mutable_failure(f, &lines) {
        why
    } else if f
        .evidence
        .unread
        .iter()
        .any(|h| h.as_deref().is_none_or(|h| h.eq_ignore_ascii_case(head)))
    {
        "receipt not read"
    } else if clean.is_none() {
        "no eligible clean review"
    } else if lines[5].status == Status::Fails {
        "conflict"
    } else if lines[5].status != Status::Holds
        || !f.main.as_ref().is_ok_and(|m| check_head(m).is_ok())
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

fn mutable_failure(f: &Facts, lines: &[check::Line]) -> Option<&'static str> {
    let head = f.head().unwrap_or_default();
    Some(
        if lines[0].status != Status::Holds || check_head(head).is_err() {
            "pull request not current"
        } else if lines[3].status == Status::Fails {
            "findings"
        } else if lines[3].status != Status::Holds {
            "findings not read"
        } else if lines[4].status == Status::Fails {
            "gate failed"
        } else if f.verdicts.is_err()
            || f.comparison.is_err()
            || f.rest.predecessor.is_err()
            || matches!(
                &f.rest.tier,
                Some(Err(_) | Ok(crate::tier::LandingTier::Moved))
            )
            || f.rest.checks.is_err()
        {
            "record not read"
        } else {
            return None;
        },
    )
}

fn implementor(hosts: &[HostRecord], seat: &Seat) -> bool {
    let mut records = hosts
        .iter()
        .flat_map(|h| &h.seats)
        .filter(|r| r.seat == *seat)
        .peekable();
    if records.peek().is_none() {
        // A disappearing heartbeat does not withdraw an in-flight assignment.
        return true;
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
        Kind::Assign | Kind::Sendback if !note.recipient.is_broadcast() => {
            pending.retain(|a| a.task != task);
            pending.push(Assignment {
                task,
                seat: note.recipient.clone(),
                seq,
                class: note.class,
                in_flight: true,
            });
        }
        // Landed only ends a matching checkout. Wait for the bridge’s HGL_ENDED record.
        Kind::Closed => pending.retain(|a| {
            a.task != task || !(note.recipient.is_broadcast() || a.seat == note.recipient)
        }),
        // Ready and Done do not end a task.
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
    async fn read(bus: &Bus, hosts: &[HostRecord], pending: &mut Vec<Assignment>) -> Result<Self> {
        // Retained notes outlive their reservations, including assignments from
        // before HGL_ENDED. Read each inbox once, before the trees: the bridge
        // can admit work and acknowledge the note during this observation.
        if pending.iter().any(|a| a.in_flight) {
            let (_, first, _) = bus.notes_window().await?;
            let mut settled: BTreeMap<_, _> = pending
                .iter()
                .filter(|a| a.in_flight)
                .map(|a| (a.seat.clone(), 0))
                .collect();
            for (seat, floor) in &mut settled {
                // A seat without an inbox receives retained unicast on first use.
                *floor = bus.inbox_settled_through(seat).await?.unwrap_or(0);
            }
            pending.retain(|a| !a.in_flight || (a.seq >= first && a.seq > settled[&a.seat]));
        }
        let trees = bus.trees_strict().await?;
        let mut live = Vec::new();
        for t in trees
            .iter()
            .filter(|t| !t.review && implementor(hosts, &t.seat))
        {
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
        for a in pending.iter().filter(|a| implementor(hosts, &a.seat)) {
            if bus
                .ended_get(&a.seat, &a.task)
                .await?
                .is_none_or(|end| end.seq < a.seq)
            {
                queued.push(a.clone());
            }
        }
        // Retire ended assignments from the cursor as well as this observation.
        pending.retain(|a| {
            !implementor(hosts, &a.seat)
                || queued
                    .iter()
                    .any(|q| q.seq == a.seq && q.seat == a.seat && q.task == a.task)
        });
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
                    in_flight: false,
                });
            }
        }
        Ok(Self {
            trees: live,
            pending: queued,
        })
    }

    /// Include admitted work so dispatch can confirm release from a matching
    /// end even if the tree disappears between this observation and the next.
    fn reservations(&self) -> Vec<Assignment> {
        let mut all = self.pending.clone();
        all.extend(self.trees.iter().map(|t| Assignment {
            task: t.task.clone(),
            seat: t.seat.clone(),
            class: t.class,
            seq: t.handoff_seq.max(t.seq).unwrap_or(0),
            in_flight: false,
        }));
        all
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
                if s.is_review_inbox(&n.note.recipient)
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
        let work = Work::read(bus, &hosts, &mut self.pending).await?;
        let mut snapshot = Snapshot {
            observed,
            cadence_secs: cadence.as_secs(),
            through: self.through,
            pending: work.reservations(),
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
                let release = facts.iter().find(|f| !counts && f.pr == p.number).map(|f| {
                    hgl_ai_proto::capacity::Release {
                        authors: f.authors.clone().unwrap_or_default(),
                        simple: Some(f.simple),
                        skipped_verdicts: matches!(f.verdicts, Ok(check::Verdicts::Skipped)),
                    }
                });
                row.pulls.push(Pull {
                    draft: p.draft,
                    release,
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

struct NoteDelta {
    changes: BTreeMap<(String, u64), check::Evidence>,
    closed: Vec<(String, u64, Seat)>,
}

async fn scan_notes(
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    snapshot: &mut Snapshot,
) -> Result<NoteDelta> {
    let mut tail = Vec::new();
    let mut closed = Vec::new();
    while let (page, Some(last)) = bus
        .read_note_history_page(snapshot.through + 1, 1000)
        .await?
    {
        for n in page {
            if n.note.kind == Kind::Closed
                && let Some(task) = n.note.task()
            {
                closed.push((repo_key(&task.repo), task.issue, n.note.recipient.clone()));
            }
            fold(&mut snapshot.pending, n.seq, &n.note);
            if n.note.kind == Kind::Receipt && hgl_ai_proto::build::is_build_address(&n.note.sender)
            {
                if let Ok(b) = serde_json::from_str::<hgl_ai_proto::build::Summary>(&n.note.body)
                    && b.status == hgl_ai_proto::build::BuildStatus::Fail
                    && let Some((_, row)) = snapshot
                        .repos
                        .iter_mut()
                        .find(|(name, _)| name.eq_ignore_ascii_case(&b.repo))
                    && b.base_sha == row.main
                    && let Some(pr) = row.pulls.iter_mut().find(|p| {
                        p.clean && Some(p.number) == b.issue && Some(&p.head) == b.head.as_ref()
                    })
                {
                    pr.clean = false;
                    pr.reason = format!("gate failed at {}", pr.head);
                }
            } else if s.is_review_inbox(&n.note.recipient) {
                tail.push(n);
            }
        }
        snapshot.through = last;
    }
    let changes = check::evidence(
        tail,
        &s.owner,
        &s.controller,
        &check::Seats::from_hosts(hosts),
    );
    Ok(NoteDelta { changes, closed })
}

fn review_invalidated(
    changes: &BTreeMap<(String, u64), check::Evidence>,
    repo: &str,
    p: &Pull,
) -> bool {
    changes.get(&(repo_key(repo), p.number)).is_some_and(|e| {
        e.reviews.iter().any(|r| r.head == p.head && !r.clean)
            || e.objections.iter().any(|r| r.head == p.head)
            || e.signoffs.iter().any(|r| r.head == p.head)
            || e.unread
                .iter()
                .any(|h| h.as_deref().is_none_or(|h| h.eq_ignore_ascii_case(&p.head)))
    })
}

/// Collect mutable Land evidence. Confirm candidate releases only once the
/// other slow decision inputs (including legacy Ready evidence) are available.
pub(crate) async fn observe<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    repo: &str,
) -> Result<(Snapshot, Work, Releases)> {
    let (snapshot, work, releases, _) = observe_with_prior(forge_for, bus, s, hosts, repo).await?;
    Ok((snapshot, work, releases))
}

async fn observe_with_prior<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    repo: &str,
) -> Result<(
    Snapshot,
    Work,
    Releases,
    BTreeMap<String, Vec<(u64, Option<Seat>)>>,
)> {
    let mut snapshot = bus
        .state_get(KEY)
        .await?
        .and_then(|v| Snapshot::read(&v.value, UtcClock.now_secs()))
        .unwrap_or_default();

    let before = snapshot.pending.clone();
    let delta = scan_notes(bus, s, hosts, &mut snapshot).await?;
    let work = Work::read(bus, hosts, &mut snapshot.pending).await?;
    let mut unavailable = Vec::new();
    let mut releases = Releases::default();
    let mut prior_tasks = BTreeMap::new();
    for (name, row) in &mut snapshot.repos {
        if name != repo && !work.trees.iter().any(|t| t.task.repo == *name) {
            continue;
        }
        let local = s.open_pr_caps.get(name).copied();
        let capped = name == repo && (local.is_some() || row.cap.is_some());
        if capped || row.pulls.iter().any(|p| p.clean) {
            if let Ok(checked) = Box::pin(refresh_inventory(
                forge_for,
                bus,
                s,
                name,
                row,
                &delta.changes,
            ))
            .await
            {
                for pull in checked.into_values() {
                    releases.add_clean(name, pull);
                }
            } else if capped && row.cap != local {
                // Keep the mismatch even when inventory fails. Removing this
                // row could erase the only limit. Trust no clean PR releases.
                row.pulls.clear();
            } else {
                // A failed inventory read cannot prove even an apparently empty repository free.
                unavailable.push(name.clone());
                continue;
            }
        }
        // An absent tree alone cannot withdraw a counted task between rounds.
        // A prior reservation that was in the cursor is already handled by
        // the note fold, HGL_ENDED and the current tree-to-PR binding.
        let prior = std::mem::take(&mut row.tasks);
        work.recount(s, hosts, name, row);
        let key = repo_key(name);
        let kept: Vec<(u64, Option<Seat>)> =
            prior
                .into_iter()
                .filter(|&issue| {
                    let closed = delta.closed.iter().any(|(r, i, recipient)| {
                        *r == key && *i == issue && recipient.is_broadcast()
                    });
                    !closed
                        && !before
                            .iter()
                            .any(|a| a.task.repo == *name && a.task.issue == issue)
                        && !work.trees.iter().any(|t| {
                            t.task.repo.eq_ignore_ascii_case(name) && t.task.issue == issue
                        })
                        && !row.pulls.iter().any(|p| p.number == issue)
                })
                .map(|issue| (issue, None))
                .collect();
        row.tasks.extend(kept.iter().map(|(issue, _)| *issue));
        row.tasks.sort_unstable();
        row.tasks.dedup();
        row.count = row.total();
        prior_tasks.insert(name.clone(), kept);
    }
    for name in unavailable {
        snapshot.repos.remove(&name);
        prior_tasks.remove(&name);
    }
    Ok((snapshot, work, releases, prior_tasks))
}

async fn reconcile_notes(
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    snapshot: &mut Snapshot,
    work: &mut Work,
    prior_tasks: &mut BTreeMap<String, Vec<(u64, Option<Seat>)>>,
) -> Result<()> {
    let delta = scan_notes(bus, s, hosts, snapshot).await?;
    let prev_trees = std::mem::take(&mut work.trees);
    *work = Work::read(bus, hosts, &mut snapshot.pending).await?;
    for t in prev_trees {
        let live_now = work
            .trees
            .iter()
            .any(|cur| cur.task == t.task && cur.seat == t.seat);
        let pending_now = work
            .pending
            .iter()
            .any(|a| a.task == t.task && a.seat == t.seat);
        if live_now || pending_now || exempt(s, hosts, &t.seat, t.class) {
            continue;
        }
        let seq = t.handoff_seq.max(t.seq);
        let ended = bus
            .ended_get(&t.seat, &t.task)
            .await?
            .is_some_and(|end| seq.is_none_or(|n| end.seq >= n));
        if !ended
            && let Some((_, kept)) = prior_tasks
                .iter_mut()
                .find(|(name, _)| name.eq_ignore_ascii_case(&t.task.repo))
        {
            kept.push((t.task.issue, Some(t.seat)));
        }
    }
    for (name, row) in &mut snapshot.repos {
        let Some(kept) = prior_tasks.get_mut(name) else {
            continue;
        };
        for p in row.pulls.iter_mut().filter(|p| p.clean) {
            if review_invalidated(&delta.changes, name, p) {
                p.clean = false;
                p.reason = format!("review changed at {}", p.head);
            }
        }
        let key = repo_key(name);
        kept.retain(|(issue, seat)| {
            let closed = delta.closed.iter().any(|(r, i, recipient)| {
                *r == key
                    && *i == *issue
                    && (recipient.is_broadcast() || seat.as_ref() == Some(recipient))
            });
            !closed
                && !work
                    .trees
                    .iter()
                    .any(|t| t.task.repo.eq_ignore_ascii_case(name) && t.task.issue == *issue)
                && !row.pulls.iter().any(|p| p.number == *issue)
        });
        work.recount(s, hosts, name, row);
        row.tasks.extend(kept.iter().map(|(issue, _)| *issue));
        row.tasks.sort_unstable();
        row.tasks.dedup();
        row.count = row.total();
    }
    Ok(())
}

/// A local branch can bind a tree. A fork still has an independent PR identity.
fn reconcile(row: &mut Row, open: Vec<crate::forge::OpenPull>, full: &str) {
    let mut before: BTreeMap<_, _> = std::mem::take(&mut row.pulls)
        .into_iter()
        .map(|p| (p.number, p))
        .collect();
    for q in open {
        let branch = q
            .head_repo
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(full))
            .then_some(q.branch);
        let prior = before
            .remove(&q.number)
            .filter(|p| p.head == q.head && p.branch == branch && p.draft == q.draft);
        row.pulls.push(prior.unwrap_or_else(|| {
            Pull {
                number: q.number,
                head: q.head,
                branch,
                draft: q.draft,
                clean: false,
                ready: false,
                exempt: false,
                release: None,
                reason: if q.draft {
                    "draft"
                } else {
                    "new or moved pull request"
                }
                .into(),
            }
        }));
    }
}

async fn refresh_inventory<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    repo: &str,
    row: &mut Row,
    changes: &BTreeMap<(String, u64), check::Evidence>,
) -> Result<BTreeMap<u64, LandPull>> {
    let mut identities = BTreeMap::new();
    let forge = forge_for(repo)?;
    reconcile(row, forge.open_pulls(repo).await?, &s.full(repo));
    if !row.pulls.iter().any(|p| p.clean) {
        return Ok(identities);
    }
    let main = forge.main_head(repo).await?;
    for p in row.pulls.iter_mut().filter(|p| p.clean) {
        let why = if review_invalidated(changes, repo, p) {
            Some("review changed")
        } else if row.main.as_ref() != Some(&main) {
            Some("main moved")
        } else if let Some(release) = &p.release {
            let (shared, facts) =
                Box::pin(check::current_facts(&forge, s, bus, repo, &main, p)).await?;
            if facts.authors.as_ref().ok() != Some(&release.authors) {
                Some("authors changed or unread")
            } else if crate::gate::policy::gpt(&release.authors)
                && release.simple != Some(facts.simple)
            {
                Some("review requirement changed")
            } else {
                let failure = mutable_failure(&facts, &check::judge(&facts, &shared));
                if failure.is_none()
                    && let Ok(pull) = facts.pull
                {
                    identities.insert(p.number, pull);
                }
                failure
            }
        } else {
            Some("release not confirmed")
        };
        if let Some(why) = why {
            p.clean = false;
            p.reason = format!("{why} at {}", p.head);
        }
    }
    Ok(identities)
}

#[derive(Default)]
pub(crate) struct Releases(BTreeMap<String, BTreeMap<u64, Release>>);

/// A PR can release repository capacity and a legacy Ready seat. When both
/// depend on it, use the very same final read for both decisions.
#[derive(Default)]
struct Release {
    clean: Option<LandPull>,
    ready: Option<OpenPull>,
}

impl Release {
    async fn check(
        &self,
        forge: &impl Forge,
        repo: &str,
        number: u64,
    ) -> Result<(bool, Option<&str>)> {
        let (clean, state, draft, branch, head, source) = if let Some(expected) = &self.clean {
            let pr = forge.land_pull(repo, number).await?;
            (
                pr == *expected,
                pr.state,
                pr.draft,
                pr.branch,
                pr.head,
                pr.head_repo,
            )
        } else {
            let pr = forge.pull_identity(repo, number).await?.pr;
            (false, pr.state, pr.draft, pr.branch, pr.head, pr.head_repo)
        };
        let ready = self.ready.as_ref().filter(|p| {
            state == "open"
                && !draft
                && branch == p.branch
                && head == p.head
                && source
                    .as_deref()
                    .zip(p.head_repo.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        });
        Ok((clean, ready.map(|p| p.branch.as_str())))
    }
}

impl Releases {
    pub(super) fn add_clean(&mut self, repo: &str, pull: LandPull) {
        let number = pull.number;
        self.0
            .entry(repo_key(repo))
            .or_default()
            .entry(number)
            .or_default()
            .clean = Some(pull);
    }

    pub(super) fn add_ready(&mut self, repo: &str, pull: &OpenPull) {
        self.0
            .entry(repo_key(repo))
            .or_default()
            .entry(pull.number)
            .or_default()
            .ready = Some(pull.clone());
    }

    /// Finish all PR reads before checking any main, including when another
    /// repository has a slow PR. The forge has no atomic multi-ref snapshot.
    pub(crate) async fn confirm<F: Forge>(
        &self,
        forge_for: &impl Fn(&str) -> Result<F>,
        snapshot: &mut Snapshot,
    ) -> Result<BTreeSet<(&str, &str)>> {
        let mut ready = BTreeSet::new();
        let mut readers = Vec::new();
        for (repo, identities) in &self.0 {
            let Ok(forge) = forge_for(repo) else {
                snapshot.repos.remove(repo);
                continue;
            };
            readers.push((repo, identities, forge));
        }
        let mut pulls = Vec::new();
        let mut mains = Vec::new();
        for &(repo, identities, ref forge) in &readers {
            for (&number, expected) in identities {
                pulls.push(async move {
                    (
                        repo,
                        number,
                        expected,
                        expected.check(forge, repo, number).await,
                    )
                });
            }
            if identities.values().any(|proof| proof.clean.is_some()) {
                mains.push(async move { (repo, forge.main_head(repo).await) });
            }
        }
        for (repo, number, expected, result) in futures::future::join_all(pulls).await {
            let (clean, branch) = match result {
                Ok(confirmed) => confirmed,
                Err(e) if expected.ready.is_some() => {
                    return Err(crate::redacted_gh_error(
                        "could not confirm the open pull request for the worker picker",
                    )(e));
                }
                Err(_) => {
                    snapshot.repos.remove(repo);
                    continue;
                }
            };
            if let Some(branch) = branch {
                ready.insert((repo.as_str(), branch));
            }
            if expected.clean.is_some()
                && !clean
                && let Some(row) = snapshot.repos.get_mut(repo)
                && let Some(p) = row.pulls.iter_mut().find(|p| p.number == number)
            {
                p.clean = false;
                p.reason = format!("pull request changed at {}", p.head);
            }
        }
        for (repo, main) in futures::future::join_all(mains).await {
            let Ok(main) = main else {
                snapshot.repos.remove(repo);
                continue;
            };
            let Some(row) = snapshot.repos.get_mut(repo) else {
                continue;
            };
            if row.main.as_ref() != Some(&main) {
                for p in row.pulls.iter_mut().filter(|p| p.clean) {
                    p.clean = false;
                    p.reason = format!("main moved at {}", p.head);
                }
            }
            row.count = row.total();
        }
        Ok(ready)
    }
}

pub(crate) fn check_limit(
    s: &Settings,
    snapshot: &Snapshot,
    repo: &str,
) -> std::result::Result<Option<String>, String> {
    let local = s.open_pr_caps.get(repo).copied();
    let Some(row) = snapshot.repos.get(repo) else {
        return match local {
            Some(_) => Err(capacity::missing_row(repo)),
            None => Ok(None),
        };
    };
    if let Some(why) = capacity::cap_mismatch(repo, local, row.cap) {
        return Err(why);
    }
    let Some(limit) = local else { return Ok(None) };
    if row.available() {
        return Ok(Some(format!("cap: {} of {limit}", row.count)));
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

pub enum Admission<R = String> {
    Sent(hgl_ai_bus::SendReceipt),
    Refused(R),
}

/// All assignment publishers take the same hub lease in the process that
/// performs the publish. The future runs after the final lease check.
impl Dispatch<'_> {
    pub async fn send(
        &self,
        note: &Note,
        over_cap: Option<&str>,
        second_task: Option<&str>,
        publish: impl Future<Output = hgl_ai_bus::Result<hgl_ai_bus::SendReceipt>>,
    ) -> Result<Admission> {
        self.guarded(
            note,
            over_cap,
            second_task,
            std::convert::identity,
            (std::future::ready(Ok(None)), std::future::ready(Ok(None))),
            async { Ok(Admission::Sent(publish.await?)) },
        )
        .await
    }

    /// Finish slow eligibility reads, confirm the PRs and main, then check
    /// the hub gates immediately before confirming the leases and publishing.
    pub(crate) async fn guarded<R>(
        &self,
        note: &Note,
        over_cap: Option<&str>,
        second_task: Option<&str>,
        refused: impl FnOnce(String) -> R,
        (recheck, hub_gates): (
            impl Future<Output = Result<Option<R>>>,
            impl Future<Output = Result<Option<R>>>,
        ),
        publish: impl Future<Output = Result<Admission<R>>>,
    ) -> Result<Admission<R>> {
        if note.kind != Kind::Assign {
            return Err(crate::invalid("dispatch requires an assignment"));
        }
        let reasons = override_reasons(over_cap, second_task)?;
        let lock = crate::lock::LandLock::acquire_named(
            self.bus,
            "lock.dispatch.assign",
            note.sender.as_str(),
            Duration::from_secs(30),
        )
        .await?;
        let result = async {
            let hosts = self.bus.hosts().await?;
            let forge_for = self.adapters();
            let preflight = Box::pin(assignment(
                &forge_for,
                self.bus,
                self.settings,
                &hosts,
                note,
                over_cap,
                second_task,
            ))
            .await?;
            if let Preflight::Refused(why) = preflight {
                return Ok(Admission::Refused(refused(why)));
            }
            if let Some(reason) = recheck.await? {
                return Ok(Admission::Refused(reason));
            }
            if let Preflight::Pending(mut check) = preflight {
                let ready = check
                    .releases
                    .confirm(&forge_for, &mut check.state.snapshot)
                    .await?;
                if let Err(why) = check
                    .state
                    .recheck_and_admit(
                        self.bus,
                        self.settings,
                        &hosts,
                        note,
                        over_cap,
                        second_task,
                        &ready,
                    )
                    .await?
                {
                    return Ok(Admission::Refused(refused(why)));
                }
                if let Some(reason) = hub_gates.await? {
                    return Ok(Admission::Refused(reason));
                }
                if let Err(why) = check
                    .state
                    .recheck_and_admit(
                        self.bus,
                        self.settings,
                        &hosts,
                        note,
                        over_cap,
                        second_task,
                        &ready,
                    )
                    .await?
                {
                    return Ok(Admission::Refused(refused(why)));
                }
            } else if let Some(reason) = hub_gates.await? {
                return Ok(Admission::Refused(reason));
            }
            if !reasons.is_empty() {
                self.bus
                    .decision_append(&format!(
                        "{} {} attempted assign {}#{} to {} {}",
                        note.created_at,
                        note.sender,
                        note.repo.as_deref().unwrap_or_default(),
                        note.issue,
                        note.recipient,
                        reasons
                    ))
                    .await?;
            }
            lock.confirm("assign").await?;
            publish.await
        }
        .await;
        lock.release().await;
        result
    }
}

fn override_reasons(over_cap: Option<&str>, second_task: Option<&str>) -> Result<String> {
    let mut parts = Vec::new();
    for (flag, value) in [("over-cap", over_cap), ("second-task", second_task)] {
        if let Some(reason) = value {
            let reason = hgl_ai_proto::redact::single_line(reason.trim(), 300);
            if reason.is_empty() {
                return Err(crate::invalid(format!("--{flag} needs a reason")));
            }
            parts.push(format!("--{flag} {reason}"));
        }
    }
    Ok(parts.join(" "))
}

enum Preflight {
    Refused(String),
    Exempt,
    Pending(Box<Pending>),
}

struct Pending {
    state: PendingState,
    releases: Releases,
}

struct PendingState {
    repo: String,
    snapshot: Snapshot,
    work: Work,
    prior_tasks: BTreeMap<String, Vec<(u64, Option<Seat>)>>,
}

impl PendingState {
    #[allow(clippy::too_many_arguments)]
    async fn recheck_and_admit(
        &mut self,
        bus: &Bus,
        s: &Settings,
        hosts: &[HostRecord],
        note: &Note,
        over_cap: Option<&str>,
        second_task: Option<&str>,
        ready: &BTreeSet<(&str, &str)>,
    ) -> Result<std::result::Result<(), String>> {
        reconcile_notes(
            bus,
            s,
            hosts,
            &mut self.snapshot,
            &mut self.work,
            &mut self.prior_tasks,
        )
        .await?;
        let rotation =
            super::rotation::blocked_seat_for(bus, s, hosts, &note.recipient, chrono::Utc::now())
                .await;
        Ok(check_admission(
            s,
            hosts,
            &self.snapshot,
            &self.work,
            &self.repo,
            note,
            over_cap,
            second_task,
            ready,
            rotation.as_deref(),
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn check_admission(
    s: &Settings,
    hosts: &[HostRecord],
    snapshot: &Snapshot,
    work: &Work,
    repo: &str,
    note: &Note,
    over_cap: Option<&str>,
    second_task: Option<&str>,
    ready: &BTreeSet<(&str, &str)>,
    rotation: Option<&str>,
) -> std::result::Result<(), String> {
    if let Some(task) = note.task() {
        let foreign: BTreeSet<_> = work
            .trees
            .iter()
            .filter(|t| {
                t.task.repo.eq_ignore_ascii_case(repo)
                    && t.task.issue == task.issue
                    && t.seat != note.recipient
            })
            .map(|t| t.seat.as_str())
            .collect();
        if !foreign.is_empty() {
            let names = foreign.into_iter().collect::<Vec<_>>().join(", ");
            return Err(format!(
                "task {}#{} is already held by {names} (live worktree registered); send `closed` first or use `hgl-ai gh sendback --to` to move it",
                task.repo, task.issue
            ));
        }
        if let Some(a) = work
            .pending
            .iter()
            .find(|a| a.task.issue == task.issue && a.task.repo == repo)
        {
            if a.seat == note.recipient {
                // The pending holder branch also exempts a resend from the rotation gate
                // (hgl-ai#2188): an assignment accepted below the limit may still be in
                // transit after usage rises or its reading goes stale.
                return Ok(());
            }
            return Err(format!(
                "task {repo}#{} is already held by {}",
                task.issue, a.seat
            ));
        }
    }
    if let Some(why) = rotation {
        return Err(why.to_string());
    }
    if let Some(why) = repo_refusal(s, hosts, snapshot, repo, note, over_cap) {
        return Err(why);
    }
    if second_task.is_none()
        && let Some(why) =
            crate::routing::worker::assign_limit(s, &note.recipient, snapshot, work, ready.clone())
    {
        return Err(why);
    }
    Ok(())
}

async fn assignment<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    note: &Note,
    over_cap: Option<&str>,
    second_task: Option<&str>,
) -> Result<Preflight> {
    let Some(task) = note.task() else {
        return Ok(Preflight::Exempt);
    };
    if HostRecord::sleeping_seat(hosts, &note.recipient) {
        return Ok(Preflight::Refused(format!(
            "seat {} is asleep; select an awake host",
            note.recipient
        )));
    }
    let trees = bus.trees_strict().await?;
    let held =
        crate::routing::worker::live_holders(bus, &trees, hosts, &task.repo, task.issue).await?;
    if held.iter().any(|seat| seat != &note.recipient) {
        let names = held.iter().map(Seat::as_str).collect::<Vec<_>>().join(", ");
        return Ok(Preflight::Refused(format!(
            "task {}#{} is already held by {names} (live worktree registered); send `closed` first or use `hgl-ai gh sendback --to` to move it",
            task.repo, task.issue
        )));
    }
    if !held.is_empty() || !implementor(hosts, &note.recipient) {
        return Ok(Preflight::Exempt);
    }
    let repo = repo_key(&task.repo);

    let (snapshot, work, mut releases, prior_tasks) =
        observe_with_prior(forge_for, bus, s, hosts, &repo).await?;
    if let Some(a) = work
        .pending
        .iter()
        .find(|a| a.task.issue == task.issue && a.task.repo == repo)
    {
        return Ok(if a.seat == note.recipient {
            Preflight::Exempt
        } else {
            Preflight::Refused(format!(
                "task {repo}#{} is already held by {}",
                task.issue, a.seat
            ))
        });
    }
    if let Some(why) =
        super::rotation::blocked_seat_for(bus, s, hosts, &note.recipient, chrono::Utc::now()).await
    {
        return Ok(Preflight::Refused(why));
    }
    if let Some(why) = repo_refusal(s, hosts, &snapshot, &repo, note, over_cap) {
        return Ok(Preflight::Refused(why));
    }
    if second_task.is_none() {
        let tasks = crate::routing::worker::assigned_tasks(&note.recipient, &work.trees);
        crate::routing::worker::collect_ready(
            forge_for,
            s,
            &s.implementor_pool,
            [&tasks],
            &mut releases,
        )
        .await?;
    }
    Ok(Preflight::Pending(Box::new(Pending {
        state: PendingState {
            repo,
            snapshot,
            work,
            prior_tasks,
        },
        releases,
    })))
}

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests {
    use super::*;

    #[tokio::test]
    async fn removing_simple_on_a_large_change_withdraws_the_release() {
        let Some(h) = crate::live_tests::hub() else {
            return;
        };
        let b = crate::live_tests::bus(&h).await;
        let fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
        let head = "a".repeat(40);
        let main = "c".repeat(40);
        fx.api.set(|r| {
            r.main = main.clone();
            r.pull(7, &head).branch = Some("work".into());
            r.change_file(7, "code", "", &"added\n".repeat(41));
            r.issue(980);
        });
        crate::authors::record(&b, "alpha", 7, [980], [hgl_ai_proto::Family::Gpt])
            .await
            .unwrap();
        let mut row = Row {
            main: Some(main),
            ..Default::default()
        };
        row.pulls.push(Pull {
            number: 7,
            head,
            branch: Some("work".into()),
            draft: false,
            clean: true,
            ready: true,
            exempt: false,
            reason: String::new(),
            release: Some(capacity::Release {
                authors: vec![hgl_ai_proto::Family::Gpt],
                simple: Some(true),
                skipped_verdicts: false,
            }),
        });
        fx.run(refresh_inventory(
            &|r| crate::forge::for_repo(&fx.gh, &fx.s, r),
            &b,
            &fx.s,
            "alpha",
            &mut row,
            &BTreeMap::new(),
        ))
        .await
        .unwrap();
        assert!(!row.pulls[0].clean);
        assert!(
            row.pulls[0].reason.contains("review requirement changed"),
            "{}",
            row.pulls[0].reason
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_adds_new_drafts_and_keeps_a_clean_fork_without_a_local_binding() {
        let mut row = Row::default();
        let open = |number, draft| crate::forge::OpenPull {
            number,
            head: "a".repeat(40),
            branch: "work".into(),
            head_repo: Some("fork/demo".into()),
            draft,
        };
        reconcile(&mut row, vec![open(1, false)], "owner/demo");
        row.pulls[0].clean = true;
        reconcile(&mut row, vec![open(1, false), open(2, true)], "owner/demo");
        assert_eq!(row.total(), 1);
        assert!(row.pulls[0].clean && row.pulls[0].branch.is_none());
        assert!(row.pulls[1].draft);
        let mut moved = open(1, false);
        moved.head = "b".repeat(40);
        reconcile(&mut row, vec![moved], "owner/demo");
        assert_eq!(row.pulls.len(), 1);
        assert!(!row.pulls[0].clean);
    }

    #[test]
    fn missing_stale_and_inconsistent_rows_never_free_capacity() {
        let mut snapshot = Snapshot {
            observed: 100,
            cadence_secs: 30,
            ..Default::default()
        };
        let mut s = crate::testutil::settings();
        s.open_pr_caps.insert("demo".into(), 2);
        assert!(check_limit(&s, &snapshot, "demo").is_err());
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
            check_limit(&s, &Snapshot::read(&encoded, 160).unwrap(), "demo").unwrap(),
            Some("cap: 0 of 2".into())
        );
        s.open_pr_caps.clear();
        assert_eq!(
            check_limit(&s, &snapshot, "demo").unwrap_err(),
            "no local cap for demo (coordinator cap 2)"
        );
        s.open_pr_caps.insert("demo".into(), 3);
        assert_eq!(
            check_limit(&s, &snapshot, "demo").unwrap_err(),
            "cap mismatch for demo (coordinator cap 2, local cap 3)"
        );
        snapshot.repos.get_mut("demo").unwrap().cap = None;
        assert_eq!(
            check_limit(&s, &snapshot, "demo").unwrap_err(),
            "coordinator has no cap for demo (local cap 3)"
        );
        s.open_pr_caps.clear();
        assert_eq!(check_limit(&s, &snapshot, "demo").unwrap(), None);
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
                draft: true,
                release: None,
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
            draft: true,
            release: None,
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
    #[test]
    fn pending_holder_is_exempt_from_rotation_on_resend_and_recheck() {
        let s = crate::testutil::settings();
        let snapshot = Snapshot::default();
        let ready = BTreeSet::new();
        let w1 = Seat::new("w1").unwrap();
        let mut note = Note::new(s.controller.clone(), w1.clone(), Kind::Assign, "work");
        note.repo = Some("demo".into());
        note.issue = 7;

        // No pending assignment: a new assignment is refused by the rotation gate.
        let empty = Work::default();
        let err = check_admission(
            &s,
            &[],
            &snapshot,
            &empty,
            "demo",
            &note,
            None,
            None,
            &ready,
            Some("seat w1 is out of rotation: profile claude-e-hn all-models week is 90% used (rotation limit 85%)"),
        )
        .unwrap_err();
        assert!(err.contains("out of rotation"), "{err}");

        // An assignment to the same recipient already in transit is exempt, as in the
        // preflight pending-holder branch.
        let mut work = Work::default();
        fold(&mut work.pending, 1, &note);
        assert_eq!(
            check_admission(
                &s,
                &[],
                &snapshot,
                &work,
                "demo",
                &note,
                None,
                None,
                &ready,
                Some("seat w1 is out of rotation"),
            ),
            Ok(())
        );
        // Another recipient's pending holder is still a refusal.
        let w2 = Seat::new("w2").unwrap();
        let mut foreign = note.clone();
        foreign.recipient = w2;
        let err = check_admission(
            &s,
            &[],
            &snapshot,
            &work,
            "demo",
            &foreign,
            None,
            None,
            &ready,
            Some("seat w2 is out of rotation"),
        )
        .unwrap_err();
        assert!(err.contains("already held by w1"), "{err}");
    }
}
