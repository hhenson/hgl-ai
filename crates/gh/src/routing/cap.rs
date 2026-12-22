//! Repository capacity (ROLE-26). Count work through landing, including
//! assignments the bridge has not yet admitted. All consumers use the same row.
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, StreamNote, TickClock, UtcClock};
use hgl_ai_proto::capacity::{self, Assignment, KEY, Pull, Row, Snapshot};
use hgl_ai_proto::{HostRecord, Kind, Note, Role, Seat, TreeRecord, check_head, repo_key};

use crate::exec::{GhCli, GhLaunch, ReadOnly};
use crate::forge::{Forge, LandPull, Round};
use crate::gate::land_check::{self as check, Facts, Shared, Status};
use crate::{Result, Settings, state, table};

pub(super) mod lifecycle;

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
pub(crate) fn needs_attention(f: &Facts, shared: &Shared) -> (bool, String) {
    // Diagnostic only. A clean review never releases capacity.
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

fn fold(pending: &mut Vec<Assignment>, seq: u64, note: &Note) {
    let Some(mut task) = note.task() else { return };
    task.repo = repo_key(&task.repo);
    match note.kind {
        Kind::Assign | Kind::Sendback if !note.recipient.is_broadcast() => {
            // A resend is a distinct delivery. Only its own completion can
            // promote it, and an end between deliveries retires the older one.
            if pending.iter().any(|a| {
                a.task == task && a.seat == note.recipient && a.stream.is_none() && a.seq == seq
            }) {
                return;
            }
            // A queued reroute cannot displace an admission until takeover.
            pending.push(Assignment {
                stream: None,
                task,
                seat: note.recipient.clone(),
                seq,
                class: note.class,
                branch: note.branch.clone(),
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
    pub(super) registrations: capacity::Registrations,
    pub(super) starts_revision: u64,
}

impl Work {
    /// Prefer the current tree after a transfer. Ignore leftovers with a newer end.
    async fn read(
        bus: &Bus,
        hosts: &[HostRecord],
        pending: &[Assignment],
        stream: &str,
    ) -> Result<Self> {
        // Retained notes outlive their reservations, including assignments from
        // before HGL_ENDED. Read each inbox once, before the trees: the bridge
        // can admit work and acknowledge the note during this observation.
        let start = lifecycle::created(stream)?;
        let (starts, starts_revision) = bus.handoff_starts().await?;
        let mut candidates = pending.to_vec();
        for claim in starts {
            if !candidates.iter().any(|a| {
                a.seat == claim.seat
                    && a.task == claim.task
                    && a.seq == claim.seq
                    && Some(a.stream.unwrap_or(start)) == claim.stream
            }) {
                candidates.push(claim);
            }
        }
        let mut queued = lifecycle::reservations(bus, hosts, &candidates, stream).await?;
        let trees = bus.trees_strict().await?;
        let registered = lifecycle::registered(bus, &trees, hosts, stream, None).await?;
        for a in &mut queued {
            a.stream.get_or_insert(start);
        }
        let mut live: Vec<_> = registered
            .trees
            .into_iter()
            .filter(|t| implementor(hosts, &t.seat))
            .collect();
        for host in &registered.hosts {
            for seat in host.seats.iter().filter(|s| s.role == Role::Implementor) {
                let Some(turn) = seat.turn.as_ref().filter(|t| !t.review) else {
                    continue;
                };
                let Some(task) = &turn.task else { continue };
                if live.iter().any(|t| &t.task == task && t.seat == seat.seat) {
                    continue;
                }
                let id = capacity::turn_id(&host.key(), &seat.seat, turn);
                let origin = lifecycle::origin(&registered.origins, &id).unwrap_or(start);
                let Some(seq) = turn.handoff_seq else {
                    continue;
                };
                if let Some(a) = queued.iter_mut().find(|a| {
                    &a.task == task
                        && a.seat == seat.seat
                        && (a.stream.unwrap_or(start), a.seq) == (origin, seq)
                }) {
                    a.in_flight = false;
                } else {
                    queued.push(Assignment {
                        stream: Some(origin),
                        task: task.clone(),
                        seat: seat.seat.clone(),
                        seq,
                        class: None,
                        branch: None,
                        in_flight: false,
                    });
                }
            }
        }
        // Only proven takeovers displace earlier admissions. Preserve every
        // newer queued generation for its own settlement and end checks.
        let mut newest = BTreeMap::new();
        for a in queued.iter().filter(|a| !a.in_flight) {
            let pos = (a.stream.unwrap_or(start), a.seq);
            let last = newest.entry(a.task.clone()).or_insert(pos);
            *last = (*last).max(pos);
        }
        let tree_position = |t: &TreeRecord| lifecycle::tree_position(&registered.origins, t);
        live.retain(|t| {
            newest
                .get(&t.task)
                .is_none_or(|pos| tree_position(t) >= *pos)
        });
        queued.retain(|a| {
            let pos = (a.stream.unwrap_or(start), a.seq);
            newest.get(&a.task).is_none_or(|latest| pos >= *latest)
                && !live
                    .iter()
                    .any(|t| t.task == a.task && tree_position(t) >= pos)
        });
        Ok(Self {
            trees: live,
            pending: queued,
            registrations: registered.origins,
            starts_revision,
        })
    }

    /// Include admitted work so dispatch can confirm release from a matching
    /// end even if the tree disappears between this observation and the next.
    fn reservations(&self) -> Vec<Assignment> {
        let mut all = self.pending.clone();
        all.extend(self.trees.iter().map(|t| Assignment {
            stream: lifecycle::origin(&self.registrations, &capacity::tree_generation(t)),
            task: t.task.clone(),
            seat: t.seat.clone(),
            class: t.class,
            branch: t.branch.clone(),
            seq: t.handoff_position().1.unwrap_or(0),
            in_flight: false,
        }));
        all
    }

    fn recount(&self, repo: &str, row: &mut Row) {
        let mut tasks = BTreeMap::<_, BTreeSet<_>>::new();
        // A queued Sendback is a separate delivery, but cannot rename
        // the admitted checkout until it actually takes over.
        let mut admitted = BTreeSet::new();
        for (task, branch) in self
            .trees
            .iter()
            .map(|t| (&t.task, t.branch.as_deref()))
            .chain(
                self.pending
                    .iter()
                    .filter(|a| !a.in_flight)
                    .map(|a| (&a.task, a.branch.as_deref())),
            )
        {
            if task.repo.eq_ignore_ascii_case(repo) {
                admitted.insert(task);
                let names = tasks.entry(task.issue).or_default();
                if let Some(name) = branch.filter(|b| !b.is_empty()) {
                    names.insert(name);
                }
            }
        }
        for a in self.pending.iter().filter(|a| a.in_flight) {
            if a.task.repo.eq_ignore_ascii_case(repo) && !admitted.contains(&a.task) {
                tasks
                    .entry(a.task.issue)
                    .or_default()
                    .extend(a.branch.as_deref().filter(|b| !b.is_empty()));
            }
        }
        // Reserve exact PR identities first. Branch evidence must be unique
        // in both directions, including before any tree has been registered.
        let mut branches = BTreeMap::new();
        for p in row.pulls.iter().filter(|p| !p.owner) {
            if tasks.remove(&p.number).is_none()
                && let Some(branch) = p.branch.as_deref()
            {
                *branches.entry(branch).or_insert(0) += 1;
            }
        }
        let mut paired = BTreeSet::new();
        for (branch, count) in branches {
            let mut candidates = tasks.iter().filter(|(_, names)| names.contains(branch));
            if let Some((&issue, names)) = candidates.next()
                && candidates.next().is_none()
                && names.len() == 1
                && count == 1
            {
                paired.insert(issue);
            }
        }
        row.tasks = tasks.into_keys().filter(|n| !paired.contains(n)).collect();
        row.count = row.total();
    }
}

/// A closed issue can outlive its bridge cleanup. Only discard the exact
/// reservations observed with it, never a later assignment of a reopened issue.
#[derive(Default)]
struct Prior {
    kept: Vec<u64>,
    closed: BTreeSet<(u64, Seat, Option<i128>, u64)>,
}

impl Prior {
    fn apply(&self, repo: &str, work: &mut Work) {
        work.trees.retain(|t| {
            !t.task.repo.eq_ignore_ascii_case(repo)
                || !self.closed.contains(&(
                    t.task.issue,
                    t.seat.clone(),
                    lifecycle::origin(&work.registrations, &capacity::tree_generation(t)),
                    t.handoff_position().1.unwrap_or(0),
                ))
        });
        work.pending.retain(|a| {
            !a.task.repo.eq_ignore_ascii_case(repo)
                || !self
                    .closed
                    .contains(&(a.task.issue, a.seat.clone(), a.stream, a.seq))
        });
    }
}

/// Only unpaired assignments need an issue lookup. A closed issue never
/// discounts its still-open PR (including a stack withdrawal for rework).
async fn reconcile_closed(
    forge: &impl Forge,
    repo: &str,
    row: &mut Row,
    work: &mut Work,
    prior: &mut Prior,
) -> Result<()> {
    let mut closed = BTreeSet::new();
    for &issue in &row.tasks {
        match forge.issue(repo, issue).await? {
            Some(item) if item.number == issue && item.state == "closed" => {
                closed.insert(issue);
            }
            Some(item) if item.number == issue && item.state == "open" => {}
            _ => return Err(crate::invalid("capacity task state not read")),
        }
    }
    if !closed.is_empty() {
        for a in work.reservations() {
            if a.task.repo.eq_ignore_ascii_case(repo) && closed.contains(&a.task.issue) {
                prior.closed.insert((a.task.issue, a.seat, a.stream, a.seq));
            }
        }
        prior.apply(repo, work);
        prior.kept.retain(|i| !closed.contains(i));
        work.recount(repo, row);
        row.tasks.extend_from_slice(&prior.kept);
        row.tasks.sort_unstable();
        row.tasks.dedup();
        row.count = row.total();
    }
    Ok(())
}

/// In-memory cursor for the coordinator. Rebuilt from retained notes after a restart.
/// Keep only the notes land check reads and outstanding reservations.
#[derive(Default)]
pub(crate) struct History {
    stream: String,
    restored_through: u64,
    through: u64,
    pending: Vec<Assignment>,
    notes: Vec<StreamNote>,
    git: BTreeMap<String, check::RoundGit>,
}

pub(crate) fn capacity_cadence_secs(
    interval: Duration,
    work: Duration,
    previous_work: Duration,
    preparation: Duration,
) -> u64 {
    // A healthy cycle includes both work and the post-round wait. Use the last
    // completed round as well, since work after publication also delays the next
    // snapshot.
    const MAX_ROUND_WORK: Duration = Duration::from_secs(25 * 60);
    // The reader allows twice this period. Leave room for the observed
    // 22-minute gap even after a fast round or process restart (#2936).
    const MIN_CAPACITY_CADENCE: Duration = Duration::from_secs(15 * 60);
    let cadence = interval
        .saturating_add(work.max(previous_work))
        .max(MIN_CAPACITY_CADENCE)
        .as_secs();
    // Expiry starts at observation, so charge preparation to the lifetime
    // before applying the same total-age bound. Half the added age goes into
    // cadence because readers double it.
    let preparation_secs = preparation
        .as_secs()
        .saturating_add(u64::from(preparation.subsec_nanos() != 0));
    cadence
        .saturating_add(preparation_secs.div_ceil(2))
        .min(interval.saturating_add(MAX_ROUND_WORK).as_secs())
}

async fn capacity_unheld(bus: &Bus) -> hgl_ai_bus::Result<bool> {
    let hold = bus.state_get(state::KEY_HOLD).await?;
    Ok(!hold.is_some_and(|entry| table::hold_active(&entry.value, chrono::Utc::now())))
}

impl History {
    async fn read_notes(&mut self, bus: &Bus, s: &Settings) -> Result<()> {
        while let (page, Some(last)) = bus.read_note_history_page(self.through + 1, 1000).await? {
            for n in page {
                if n.seq > self.restored_through {
                    fold(&mut self.pending, n.seq, &n.note);
                }
                if s.is_review_inbox(&n.note.recipient)
                    && !hgl_ai_proto::build::is_build_address(&n.note.sender)
                    && matches!(n.note.kind, Kind::Receipt | Kind::Note)
                {
                    self.notes.push(n);
                }
            }
            self.through = last;
        }
        Ok(())
    }

    /// Count again the work of a row published earlier in the round: routing and the train
    /// assign and end work after it. Pull requests stay as the round read them. `None`: a
    /// hold is active or the notes stream was replaced, before the count or during it.
    pub(crate) async fn refresh<F: Forge>(
        &mut self,
        forge_for: &impl Fn(&str) -> Result<F>,
        bus: &Bus,
        s: &Settings,
        mut snapshot: Snapshot,
    ) -> Result<Option<(Snapshot, Work)>> {
        if !self.countable(bus).await? {
            return Ok(None);
        }
        let hosts = bus.hosts().await?;
        self.read_notes(bus, s).await?;
        let mut work = Work::read(bus, &hosts, &self.pending, &self.stream).await?;
        for (repo, mut row) in std::mem::take(&mut snapshot.repos) {
            work.recount(&repo, &mut row);
            let forge = forge_for(&repo)?;
            if reconcile_closed(&forge, &repo, &mut row, &mut work, &mut Prior::default())
                .await
                .is_ok()
            {
                snapshot.repos.insert(repo, row);
            }
        }
        snapshot.pending = work.reservations();
        Ok(self.countable(bus).await?.then_some((snapshot, work)))
    }

    /// No hold is active and the notes are still those of the published row.
    async fn countable(&self, bus: &Bus) -> Result<bool> {
        Ok(capacity_unheld(bus).await? && bus.notes_tail().await?.0 == self.stream)
    }

    pub(crate) async fn publish<F: Forge>(
        &mut self,
        forge_for: &impl Fn(&str) -> Result<F>,
        bus: &Bus,
        s: &Settings,
        round: &Round,
        cadence_secs: impl FnOnce(Duration) -> u64,
    ) -> Result<Option<(Snapshot, Work)>> {
        if !capacity_unheld(bus).await? {
            return Ok(None);
        }
        let preparing = Instant::now();
        let observed = UtcClock.now_secs();
        let hosts = bus.hosts().await?;
        // Expiry invalidates admission policy, never proof of a reservation.
        // Replay retained review evidence in full, but fold only newer work.
        let (stream, _) = bus.notes_tail().await?;
        if self.stream != stream {
            let (pending, restored_through) = lifecycle::restore(bus, &stream).await?;
            *self = Self {
                stream,
                pending,
                restored_through,
                ..Default::default()
            };
        }
        self.read_notes(bus, s).await?;
        self.through = self.through.max(self.restored_through);
        // Bound the cache by the same retention as the notes stream.
        self.notes.retain(|n| {
            hgl_ai_proto::parse_stamp(&n.note.created_at).is_some_and(|at| {
                observed.saturating_sub(at.timestamp())
                    <= hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64
            })
        });
        let mut work = Work::read(bus, &hosts, &self.pending, &self.stream).await?;
        let mut snapshot = Snapshot {
            stream: self.stream.clone(),
            feature_intake: s.feature_intake,
            observed,
            through: self.through,
            registrations: work.registrations.clone(),
            ..Default::default()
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
                let (attention, reason) = if p.draft {
                    (true, "draft".into())
                } else if let Some(f) = facts.iter().find(|f| f.pr == p.number) {
                    needs_attention(f, &shared)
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
                let release = facts
                    .iter()
                    .find(|f| !attention && f.pr == p.number)
                    .map(|f| hgl_ai_proto::capacity::Release {
                        authors: f.authors.clone().unwrap_or_default(),
                        simple: Some(f.simple),
                        skipped_verdicts: matches!(f.verdicts, Ok(check::Verdicts::Skipped)),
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
                    clean: !attention,
                    owner: is_owner(p.author.as_deref(), &s.owner),
                    reason,
                });
            }
            work.recount(repo, &mut row);
            if reconcile_closed(&forge, repo, &mut row, &mut work, &mut Prior::default())
                .await
                .is_ok()
            {
                snapshot.repos.insert(repo.clone(), row);
            }
        }
        snapshot.pending = work.reservations();
        lifecycle::check_stream(bus, &self.stream).await?;
        snapshot.cadence_secs = cadence_secs(preparing.elapsed());
        let encoded = serde_json::to_string(&snapshot).expect("caps encode");
        if !bus
            .publish_capacity_if(&encoded, || capacity_unheld(bus))
            .await?
        {
            return Ok(None);
        }
        // An admitted tree may disappear before the next round. Its original
        // inbox acknowledgement is not an end marker.
        self.pending.clone_from(&snapshot.pending);
        tracing::info!(
            target: "hgl_ai_gh::meter",
            observed,
            cadence_secs = snapshot.cadence_secs,
            repos = snapshot.repos.len(),
            "coordinator capacity published"
        );
        bus.checkpoint_handoff_starts(work.starts_revision).await?;
        Ok(Some((snapshot, work)))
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

/// Refresh the inventory and the explanation of each clean wait.
pub(crate) async fn observe<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    repo: &str,
) -> Result<(Snapshot, Work, Reviews)> {
    let (snapshot, work, reviews, _) = observe_with_prior(forge_for, bus, s, hosts, repo).await?;
    Ok((snapshot, work, reviews))
}

async fn observe_with_prior<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    repo: &str,
) -> Result<(Snapshot, Work, Reviews, BTreeMap<String, Prior>)> {
    let mut snapshot = current_snapshot(bus).await?;

    let before = snapshot.pending.clone();
    let delta = scan_notes(bus, s, hosts, &mut snapshot).await?;
    let mut work = Work::read(bus, hosts, &snapshot.pending, &snapshot.stream).await?;
    let mut unavailable = Vec::new();
    let mut reviews = Reviews::default();
    let mut prior_tasks = BTreeMap::new();
    for (name, row) in &mut snapshot.repos {
        if name != repo
            && !work.trees.iter().any(|t| t.task.repo == *name)
            && !work.pending.iter().any(|a| a.task.repo == *name)
        {
            continue;
        }
        let local = s.open_pr_caps.get(name).copied();
        let capped = name == repo && (local.is_some() || row.cap.is_some());
        if capped || (name == repo && !row.pulls.is_empty()) || row.pulls.iter().any(|p| p.clean) {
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
                    reviews.add_clean(name, pull);
                }
            } else if capped && row.cap != local {
                // Keep the mismatch even when inventory fails. Removing this
                // row could erase the only limit. Do not trust the PR data.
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
        work.recount(name, row);
        let key = repo_key(name);
        let kept: Vec<u64> =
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
                .collect();
        row.tasks.extend_from_slice(&kept);
        row.tasks.sort_unstable();
        row.tasks.dedup();
        row.count = row.total();
        let mut prior = Prior {
            kept,
            ..Default::default()
        };
        if !row.tasks.is_empty() && row.cap == local {
            let Ok(forge) = forge_for(name) else {
                unavailable.push(name.clone());
                continue;
            };
            if reconcile_closed(&forge, name, row, &mut work, &mut prior)
                .await
                .is_err()
            {
                unavailable.push(name.clone());
                continue;
            }
        }
        prior_tasks.insert(name.clone(), prior);
    }
    for name in unavailable {
        snapshot.repos.remove(&name);
        prior_tasks.remove(&name);
    }
    Ok((snapshot, work, reviews, prior_tasks))
}

async fn reconcile_notes(
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    snapshot: &mut Snapshot,
    work: &mut Work,
    prior_tasks: &mut BTreeMap<String, Prior>,
) -> Result<()> {
    // Carry the seat and branch across both dispatch rechecks, even if the
    // tree disappears. Only a matching end or closure retires a reservation.
    snapshot.pending = work.reservations();
    let delta = scan_notes(bus, s, hosts, snapshot).await?;
    *work = Work::read(bus, hosts, &snapshot.pending, &snapshot.stream).await?;
    for (name, row) in &mut snapshot.repos {
        let Some(prior) = prior_tasks.get_mut(name) else {
            continue;
        };
        prior.apply(name, work);
        let kept = &mut prior.kept;
        for p in row.pulls.iter_mut().filter(|p| p.clean) {
            if review_invalidated(&delta.changes, name, p) {
                p.clean = false;
                p.reason = format!("review changed at {}", p.head);
            }
        }
        let key = repo_key(name);
        kept.retain(|issue| {
            let closed = delta
                .closed
                .iter()
                .any(|(r, i, recipient)| *r == key && *i == *issue && recipient.is_broadcast());
            !closed
                && !work
                    .trees
                    .iter()
                    .any(|t| t.task.repo.eq_ignore_ascii_case(name) && t.task.issue == *issue)
                && !row.pulls.iter().any(|p| p.number == *issue)
        });
        work.recount(name, row);
        row.tasks.extend_from_slice(kept);
        row.tasks.sort_unstable();
        row.tasks.dedup();
        row.count = row.total();
    }
    Ok(())
}

fn is_owner(author: Option<&str>, owner: &str) -> bool {
    !owner.is_empty() && author.is_some_and(|a| a.eq_ignore_ascii_case(owner))
}

/// A local branch can bind a tree. A fork still has an independent PR identity.
fn reconcile(row: &mut Row, open: Vec<crate::forge::OpenPull>, full: &str, owner: &str) {
    let mut before: BTreeMap<_, _> = std::mem::take(&mut row.pulls)
        .into_iter()
        .map(|p| (p.number, p))
        .collect();
    for q in open {
        let owner = is_owner(q.author.as_deref(), owner);
        let branch = q
            .head_repo
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(full))
            .then_some(q.branch);
        let prior = before.remove(&q.number).filter(|p| {
            p.owner == owner && p.head == q.head && p.branch == branch && p.draft == q.draft
        });
        row.pulls.push(prior.unwrap_or_else(|| {
            Pull {
                number: q.number,
                head: q.head,
                branch,
                draft: q.draft,
                clean: false,
                ready: false,
                owner,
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
    reconcile(row, forge.open_pulls(repo).await?, &s.full(repo), &s.owner);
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
            Some("review not confirmed")
        };
        if let Some(why) = why {
            p.clean = false;
            p.reason = format!("{why} at {}", p.head);
        }
    }
    Ok(identities)
}

#[derive(Default)]
pub(crate) struct Reviews(BTreeMap<String, BTreeMap<u64, LandPull>>);

impl Reviews {
    fn add_clean(&mut self, repo: &str, pull: LandPull) {
        self.0
            .entry(repo_key(repo))
            .or_default()
            .insert(pull.number, pull);
    }

    /// Finish all PR reads before checking any main, including when another
    /// repository has a slow PR. The forge has no atomic multi-ref snapshot.
    pub(crate) async fn confirm<F: Forge>(
        &self,
        forge_for: &impl Fn(&str) -> Result<F>,
        snapshot: &mut Snapshot,
    ) -> Result<()> {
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
                pulls.push(
                    async move { (repo, number, expected, forge.land_pull(repo, number).await) },
                );
            }
            mains.push(async move { (repo, forge.main_head(repo).await) });
        }
        for (repo, number, expected, result) in futures::future::join_all(pulls).await {
            let Ok(pull) = result else {
                snapshot.repos.remove(repo);
                continue;
            };
            if pull != *expected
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
        Ok(())
    }
}

pub(crate) fn check_limit(
    s: &Settings,
    snapshot: &Snapshot,
    repo: &str,
) -> std::result::Result<Option<String>, String> {
    let local = s.open_pr_caps.get(repo).copied();
    let Some(row) = snapshot.repos.get(repo) else {
        return Err(capacity::missing_row(repo));
    };
    if let Some(why) = capacity::cap_mismatch(repo, local, row.cap) {
        return Err(why);
    }
    let Some(limit) = local else { return Ok(None) };
    let owners = row.pulls.iter().filter(|p| p.owner).count();
    let separate = if owners == 0 {
        String::new()
    } else {
        format!(" + {owners} owner PRs")
    };
    if row.available() {
        return Ok(Some(format!("cap: {} of {limit}{separate}", row.count)));
    }
    let reasons = row
        .pulls
        .iter()
        .filter(|p| !p.owner)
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
        "cap reached: {repo} {} of {limit} ({}){separate}",
        row.count,
        reasons.join(", ")
    ))
}

async fn current_snapshot(bus: &Bus) -> Result<Snapshot> {
    let (stream, _) = bus.notes_tail().await?;
    let start = lifecycle::created(&stream)?;
    let mut snapshot = bus
        .state_get(KEY)
        .await?
        .filter(|v| v.created_nanos >= start)
        .and_then(|v| {
            let mut s = Snapshot::read(&v.value, UtcClock.now_secs())?;
            s.revision = v.revision;
            Some(s)
        })
        .filter(|s| s.stream.is_empty() || s.stream == stream)
        .unwrap_or_default();
    if snapshot.stream.is_empty() {
        snapshot.stream = stream;
        snapshot.through = 0;
    }
    Ok(snapshot)
}

fn policy_refusal(s: &Settings, snapshot: &Snapshot, repo: &str, fix: bool) -> Option<String> {
    let Some(row) = snapshot.repos.get(repo) else {
        return Some(capacity::missing_row(repo));
    };
    capacity::cap_mismatch(repo, s.open_pr_caps.get(repo).copied(), row.cap)
        .or_else(|| (!fix && !snapshot.feature_intake).then(|| "feature intake paused".into()))
}

fn repo_refusal(
    s: &Settings,
    snapshot: &Snapshot,
    repo: &str,
    note: &Note,
    over_cap: Option<&str>,
) -> Option<String> {
    if note.kind != Kind::Assign {
        return None;
    }
    if let Some(reason) = over_cap {
        if let Some(why) = exception_refusal(snapshot, repo, reason) {
            return Some(why);
        }
        // Override only a known numerical limit. Missing, stale and
        // mismatched capacity must still stop admission.
        if let Some(row) = snapshot.repos.get(repo)
            && row.cap.is_some()
            && row.cap == s.open_pr_caps.get(repo).copied()
        {
            return None;
        }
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
    pub async fn send<F>(
        &self,
        note: &Note,
        over_cap: Option<&str>,
        second_task: Option<&str>,
        publish: impl FnMut(hgl_ai_bus::NotePosition) -> F,
    ) -> Result<Admission>
    where
        F: Future<Output = hgl_ai_bus::Result<hgl_ai_bus::SendReceipt>>,
    {
        self.direct(note, over_cap, second_task, None, publish)
            .await
    }

    /// A dead-letter replay has no exemption of its own. Under the same
    /// assign lease, check the source stream, replay ID and matching end.
    pub async fn replay(&self, note: &Note, source: u64, stream: &str) -> Result<Admission> {
        let id = hgl_ai_proto::resend_note_id(&note.recipient, source);
        self.direct(
            note,
            None,
            None,
            Some((source, stream, &id)),
            async |position| self.bus.send_with_id_after(note, &id, &position).await,
        )
        .await
    }

    /// Other notes share the stream. Only a definite broker rejection of
    /// this exact predecessor can restart admission. Never replay an
    /// unconfirmed send or carry the decision into a replacement stream.
    async fn direct<F>(
        &self,
        note: &Note,
        over_cap: Option<&str>,
        second_task: Option<&str>,
        replay: Option<(u64, &str, &str)>,
        mut publish: impl FnMut(hgl_ai_bus::NotePosition) -> F,
    ) -> Result<Admission>
    where
        F: Future<Output = hgl_ai_bus::Result<hgl_ai_bus::SendReceipt>>,
    {
        let mut retries = 3;
        let mut original = None;
        loop {
            let mut attempted = None;
            let result = Box::pin(self.guarded(
                note,
                over_cap,
                second_task,
                std::convert::identity,
                (std::future::ready(Ok(None)), async {
                    if let Some((source, _, id)) = replay
                        && let Some(prior) = self
                            .bus
                            .retained_note(Some(&note.recipient), source + 1, id)
                            .await?
                    {
                        return Ok(Some(format!("already sent again as seq {}", prior.seq)));
                    }
                    Ok(None)
                }),
                async |position| {
                    if original
                        .as_ref()
                        .is_some_and(|s| s != &position.stream_created)
                    {
                        return Err(crate::invalid("notes stream changed during admission"));
                    }
                    if let Some((source, stream, _)) = replay {
                        if position.stream_created != stream {
                            return Ok(Admission::Refused(
                                "notes stream changed during replay".into(),
                            ));
                        }
                        let task = note
                            .task()
                            .ok_or_else(|| crate::invalid("assignment requires a task"))?;
                        if let Some((end, at)) =
                            self.bus.ended_marker(&note.recipient, &task).await?
                            && at >= lifecycle::created(stream)?
                            && end >= source
                        {
                            return Ok(Admission::Refused(format!(
                                "{}#{} ended after it (seq {end})",
                                task.repo, task.issue
                            )));
                        }
                    }
                    attempted = Some((position.stream_created.clone(), position.after));
                    Ok(Admission::Sent(publish(position).await?))
                },
            ))
            .await;
            if retries > 0
                && let Some((stream, after)) = attempted
                && let Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { key, expected })) =
                    &result
                && key == hgl_ai_proto::STREAM_NOTES
                && *expected == after
            {
                lifecycle::check_stream(self.bus, &stream).await?;
                original = Some(stream);
                retries -= 1;
                continue;
            }
            return result;
        }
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
        publish: impl AsyncFnOnce(hgl_ai_bus::NotePosition) -> Result<Admission<R>>,
    ) -> Result<Admission<R>> {
        if note.kind != Kind::Assign {
            return Err(crate::invalid("dispatch requires an assignment"));
        }
        if note.recipient.is_broadcast() {
            return Ok(Admission::Refused(refused(
                "assignment requires an individual recipient".into(),
            )));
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
            let (stream, _) = self.bus.notes_tail().await?;
            let starts_revision = self.bus.handoff_starts().await?.1;
            let mut hosts = self.bus.hosts().await?;
            let forge_for = self.adapters();
            let mut preflight = Box::pin(assignment(
                &forge_for,
                self.bus,
                self.settings,
                &hosts,
                note,
                over_cap,
            ))
            .await?;
            if let Preflight::Refused(why) = preflight {
                return Ok(Admission::Refused(refused(why)));
            }
            if let Some(reason) = recheck.await? {
                return Ok(Admission::Refused(reason));
            }
            let overrides = (over_cap, second_task);
            if let Preflight::Pending(check) = &mut preflight {
                check
                    .reviews
                    .confirm(&forge_for, &mut check.state.snapshot)
                    .await?;
                if let Err(why) = check
                    .state
                    .recheck_and_admit(&forge_for, self.bus, self.settings, &hosts, note, overrides)
                    .await?
                {
                    return Ok(Admission::Refused(refused(why)));
                }
            }
            if let Some(reason) = hub_gates.await? {
                return Ok(Admission::Refused(reason));
            }
            // A coordinator update can change the PR inventory or the set of
            // admitted tasks without changing the cap or the intake policy.
            let revision = self.bus.state_last(KEY).await?.1;
            let refresh = match &preflight {
                Preflight::Pending(check) => {
                    current_snapshot(self.bus).await?.revision != check.state.snapshot.revision
                }
                Preflight::Resend(_) => true,
                _ => false,
            };
            if refresh {
                // The bridge can end the reservation while the gates run.
                // Re-enter normal admission on release. Never transfer the
                // exemption to a replacement with the same seat and task.
                hosts = self.bus.hosts().await?;
                let mut current = Box::pin(assignment(
                    &forge_for,
                    self.bus,
                    self.settings,
                    &hosts,
                    note,
                    over_cap,
                ))
                .await?;
                match (&preflight, &mut current) {
                    (Preflight::Resend(previous), Preflight::Resend(now)) if now == previous => {}
                    (_, Preflight::Pending(check)) => {
                        check
                            .reviews
                            .confirm(&forge_for, &mut check.state.snapshot)
                            .await?;
                    }
                    (_, Preflight::Refused(why)) => {
                        return Ok(Admission::Refused(refused(why.clone())));
                    }
                    _ => {
                        return Ok(Admission::Refused(refused(
                            "assignment reservation changed".into(),
                        )));
                    }
                }
                preflight = current;
            }
            if let Preflight::Pending(check) = &mut preflight {
                if let Err(why) = check
                    .state
                    .recheck_and_admit(&forge_for, self.bus, self.settings, &hosts, note, overrides)
                    .await?
                {
                    return Ok(Admission::Refused(refused(why)));
                }
                // A second change during the refresh requires another attempt.
                let latest = current_snapshot(self.bus).await?;
                if latest.revision != check.state.snapshot.revision {
                    return Ok(Admission::Refused(refused(
                        "capacity changed during admission".into(),
                    )));
                }
                if let Some(why) = policy_refusal(
                    self.settings,
                    &latest,
                    &check.state.repo,
                    !reasons.is_empty(),
                ) {
                    return Ok(Admission::Refused(refused(why)));
                }
            } else if !reasons.is_empty() {
                let repo = repo_key(note.repo.as_deref().unwrap_or_default());
                let (snapshot, _, _) =
                    observe(&forge_for, self.bus, self.settings, &hosts, &repo).await?;
                if let Some(why) =
                    confirm_targets(&forge_for, &snapshot, &repo, over_cap, second_task).await?
                {
                    return Ok(Admission::Refused(refused(why)));
                }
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
            let position = self.bus.reserve_assignment_position().await?;
            if position.stream_created != stream {
                return Err(crate::invalid("notes stream changed during admission"));
            }
            // A previous lease holder's in-flight request can win immediately
            // before our fence. Include that predecessor in the decision. Any
            // later publish invalidates our position at the broker.
            if let Preflight::Pending(check) = &mut preflight
                && check.state.snapshot.through < position.after.saturating_sub(1)
                && let Err(why) = check
                    .state
                    .recheck_and_admit(&forge_for, self.bus, self.settings, &hosts, note, overrides)
                    .await?
            {
                return Ok(Admission::Refused(refused(why)));
            }
            if self.bus.state_last(KEY).await?.1 != revision
                || self.bus.handoff_starts().await?.1 != starts_revision
            {
                return Ok(Admission::Refused(refused(
                    "capacity changed during admission".into(),
                )));
            }
            if let Preflight::Resend(reservation) = preflight
                && let Some(task) = note.task()
                && let Some((end, at)) = self.bus.ended_marker(&note.recipient, &task).await?
                && (at.min(lifecycle::created(&stream)?), end) >= reservation.position
            {
                return Ok(Admission::Refused(refused(
                    "assignment ended during resend".into(),
                )));
            }
            lock.confirm("assign").await?;
            publish(position).await
        }
        .await;
        lock.release().await;
        result
    }
}

/// An explicit attestation by the dispatcher, never inferred from priority,
/// labels, seat or model. Specific blockers also need a live item in this repo.
enum LandingFix {
    General,
    Item(u64),
}

fn landing_fix(reason: &str) -> Option<LandingFix> {
    let mut fields = reason.split('|').map(str::trim);
    let scope = fields.next()?.strip_prefix("landing ")?;
    let blocker = fields.next()?;
    let fix = fields.next()?;
    let concrete = |s: &str| {
        s.split_whitespace()
            .filter(|w| w.chars().any(char::is_alphabetic))
            .count()
            >= 2
    };
    if fields.next().is_some()
        || !concrete(blocker)
        || !concrete(fix)
        || blocker.eq_ignore_ascii_case(fix)
        || reason.chars().any(char::is_control)
        || audit_reason(reason).len() > 300
    {
        return None;
    }
    if scope == "general" {
        Some(LandingFix::General)
    } else {
        let n = scope.strip_prefix('#')?.parse().ok()?;
        (n != 0).then_some(LandingFix::Item(n))
    }
}

fn audit_reason(reason: &str) -> String {
    hgl_ai_proto::redact::escape(&hgl_ai_proto::redact::redact(reason.trim()))
}

/// The initial inventory can go stale while checking leases and hub gates.
/// Check each named blocker again, including drafts and uncapped repositories.
async fn confirm_targets<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    snapshot: &Snapshot,
    repo: &str,
    over_cap: Option<&str>,
    second_task: Option<&str>,
) -> Result<Option<String>> {
    let mut open = None;
    for reason in [over_cap, second_task].into_iter().flatten() {
        let Some(LandingFix::Item(n)) = landing_fix(reason) else {
            continue;
        };
        let forge = forge_for(repo)?;
        let row = snapshot.repos.get(repo);
        let live = if row.is_some_and(|r| r.pulls.iter().any(|p| p.number == n)) {
            if open.is_none() {
                open = Some(forge.open_pulls(repo).await?);
            }
            open.as_ref()
                .is_some_and(|ps| ps.iter().any(|p| p.number == n))
        } else if row.is_some_and(|r| r.tasks.contains(&n)) {
            forge
                .issue(repo, n)
                .await?
                .is_some_and(|i| i.number == n && i.state == "open")
        } else {
            false
        };
        if !live {
            return Ok(Some(format!(
                "no current landing blocker target {repo}#{n}"
            )));
        }
    }
    Ok(None)
}

fn exception_refusal(snapshot: &Snapshot, repo: &str, reason: &str) -> Option<String> {
    match landing_fix(reason) {
        Some(LandingFix::General) => None,
        Some(LandingFix::Item(n))
            if snapshot
                .repos
                .get(repo)
                .is_some_and(|r| r.tasks.contains(&n) || r.pulls.iter().any(|p| p.number == n)) =>
        {
            None
        }
        Some(LandingFix::Item(n)) => Some(format!("no current landing blocker target {repo}#{n}")),
        None => Some("expected a current landing blocker and its fix".into()),
    }
}

fn override_reasons(over_cap: Option<&str>, second_task: Option<&str>) -> Result<String> {
    let mut parts = Vec::new();
    for (flag, value) in [("over-cap", over_cap), ("second-task", second_task)] {
        if let Some(reason) = value {
            if landing_fix(reason).is_none() {
                return Err(crate::invalid(format!(
                    "--{flag} requires 'landing general | current fault | concrete fix' or 'landing #N | current blocker | concrete fix'"
                )));
            }
            let reason = audit_reason(reason);
            parts.push(format!("--{flag} {reason}"));
        }
    }
    Ok(parts.join(" "))
}

enum Preflight {
    Refused(String),
    Exempt,
    Resend(Reservation),
    Pending(Box<Pending>),
}

#[derive(PartialEq)]
struct Reservation {
    registration: Option<String>,
    position: (i128, u64),
}

struct Pending {
    state: PendingState,
    reviews: Reviews,
}

struct PendingState {
    repo: String,
    snapshot: Snapshot,
    work: Work,
    prior_tasks: BTreeMap<String, Prior>,
}

impl PendingState {
    async fn recheck_and_admit<F: Forge>(
        &mut self,
        forge_for: &impl Fn(&str) -> Result<F>,
        bus: &Bus,
        s: &Settings,
        hosts: &[HostRecord],
        note: &Note,
        (over_cap, second_task): (Option<&str>, Option<&str>),
    ) -> Result<std::result::Result<(), String>> {
        if let Some(why) =
            confirm_targets(forge_for, &self.snapshot, &self.repo, over_cap, second_task).await?
        {
            return Ok(Err(why));
        }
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
            &self.snapshot,
            &self.work,
            &self.repo,
            note,
            over_cap,
            second_task,
            rotation.as_deref(),
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn check_admission(
    s: &Settings,
    snapshot: &Snapshot,
    work: &Work,
    repo: &str,
    note: &Note,
    over_cap: Option<&str>,
    second_task: Option<&str>,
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
            .filter(|a| a.task.issue == task.issue && a.task.repo == repo)
            .min_by_key(|a| a.in_flight)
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
    if let Some(why) = repo_refusal(s, snapshot, repo, note, over_cap) {
        return Err(why);
    }
    let refusal = match second_task {
        Some(reason) => exception_refusal(snapshot, repo, reason),
        None => crate::routing::worker::round_limit(s, &note.recipient, snapshot, work),
    };
    if let Some(why) = refusal {
        return Err(why);
    }
    if let Some(why) = policy_refusal(
        s,
        snapshot,
        repo,
        over_cap.is_some() || second_task.is_some(),
    ) {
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
    let (stream, _) = bus.notes_tail().await?;
    let registered =
        lifecycle::registered(bus, &trees, hosts, &stream, Some((&task.repo, task.issue))).await?;
    let held = registered.holders(&task.repo, task.issue);
    if held.iter().any(|seat| seat != &note.recipient) {
        let names = held.iter().map(Seat::as_str).collect::<Vec<_>>().join(", ");
        return Ok(Preflight::Refused(format!(
            "task {}#{} is already held by {names} (live worktree registered); send `closed` first or use `hgl-ai gh sendback --to` to move it",
            task.repo, task.issue
        )));
    }
    if !held.is_empty() {
        if let Some(t) = registered
            .trees
            .iter()
            .filter(|t| {
                !t.review
                    && t.seat == note.recipient
                    && t.task.issue == task.issue
                    && t.task.repo.eq_ignore_ascii_case(&task.repo)
            })
            .max_by_key(|t| lifecycle::tree_position(&registered.origins, t))
        {
            return Ok(Preflight::Resend(Reservation {
                registration: Some(capacity::tree_generation(t)),
                position: lifecycle::tree_position(&registered.origins, t),
            }));
        }
        for host in &registered.hosts {
            if let Some(turn) = host
                .seats
                .iter()
                .filter(|s| s.seat == note.recipient)
                .filter_map(|s| s.turn.as_ref())
                .find(|t| !t.review && t.task.as_ref() == Some(&task) && t.handoff_seq.is_some())
            {
                let id = capacity::turn_id(&host.key(), &note.recipient, turn);
                let origin = lifecycle::origin(&registered.origins, &id)
                    .unwrap_or(lifecycle::created(&stream)?);
                return Ok(Preflight::Resend(Reservation {
                    registration: Some(id),
                    position: (origin, turn.handoff_seq.unwrap_or(0)),
                }));
            }
        }
        // Ordinary activity alone grants no exemption. Look for a durable
        // admission before applying the normal pause and capacity checks.
    }
    if !implementor(hosts, &note.recipient) {
        return Ok(Preflight::Exempt);
    }
    let repo = repo_key(&task.repo);

    let (snapshot, work, reviews, prior_tasks) =
        observe_with_prior(forge_for, bus, s, hosts, &repo).await?;
    if let Some(a) = work
        .pending
        .iter()
        .filter(|a| a.task.issue == task.issue && a.task.repo == repo)
        .min_by_key(|a| a.in_flight)
    {
        return Ok(if a.seat == note.recipient {
            Preflight::Resend(Reservation {
                registration: None,
                position: (a.stream.unwrap_or(lifecycle::created(&stream)?), a.seq),
            })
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
    if let Some(why) = repo_refusal(s, &snapshot, &repo, note, over_cap) {
        return Ok(Preflight::Refused(why));
    }
    Ok(Preflight::Pending(Box::new(Pending {
        state: PendingState {
            repo,
            snapshot,
            work,
            prior_tasks,
        },
        reviews,
    })))
}

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests {
    use super::*;

    #[tokio::test]
    async fn a_departed_draft_cannot_authorize_either_exception() {
        let Some(h) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&h).await;
        let mut fx = crate::testutil::forgejo::Fixture::new(&["demo"]);
        let reason = "landing #7 | gate loses verdicts | restore verdict lookup";
        for cap in [None, Some(1)] {
            fx.s.open_pr_caps = cap.map(|n| ("demo".to_string(), n)).into_iter().collect();
            let forge = |r: &str| crate::forge::for_repo(&fx.gh, &fx.s, r);
            let mut note = Note::new(
                fx.s.controller.clone(),
                Seat::new("worker").unwrap(),
                Kind::Assign,
                "work",
            );
            note.repo = Some("demo".into());
            note.issue = 9;
            let head = "a".repeat(40);
            fx.api.set(|r| r.pull(7, &head).draft = true);
            fx.run(async {
                let mut row = Row {
                    cap,
                    ..Default::default()
                };
                reconcile(
                    &mut row,
                    forge("demo").unwrap().open_pulls("demo").await.unwrap(),
                    &fx.s.full("demo"),
                    &fx.s.owner,
                );
                row.count = row.total();
                let snapshot = Snapshot {
                    observed: UtcClock.now_secs(),
                    cadence_secs: 60,
                    repos: [("demo".into(), row)].into(),
                    ..Default::default()
                };
                bus.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
                    .await
                    .unwrap();
                let Preflight::Pending(mut check) =
                    assignment(&forge, &bus, &fx.s, &[], &note, Some(reason))
                        .await
                        .unwrap()
                else {
                    panic!("open draft")
                };
                check
                    .state
                    .recheck_and_admit(&forge, &bus, &fx.s, &[], &note, (Some(reason), None))
                    .await
                    .unwrap()
                    .unwrap();
                fx.api
                    .set(|r| r.pulls.get_mut(&7).unwrap().merged = Some("b".repeat(40)));
                for (over, second) in [(Some(reason), None), (None, Some(reason))] {
                    assert!(
                        check
                            .state
                            .recheck_and_admit(&forge, &bus, &fx.s, &[], &note, (over, second))
                            .await
                            .unwrap()
                            .unwrap_err()
                            .contains("demo#7")
                    );
                }
                let (fresh, _, _) = observe(&forge, &bus, &fx.s, &[], "demo").await.unwrap();
                assert!(fresh.repos["demo"].pulls.is_empty());
                assert!(exception_refusal(&fresh, "demo", reason).is_some());

                // A named unpaired assignment needs a live issue too.
                let task_fix = "landing #8 | gate loses verdicts | restore verdict lookup";
                fx.api.set(|r| r.issue(8).closed = false);
                let mut pending = note.clone();
                pending.issue = 8;
                pending.recipient = Seat::new("other").unwrap();
                let event = if cap.is_some() { "capped" } else { "uncapped" };
                let seq = bus.send_with_id(&pending, event).await.unwrap().seq;
                let Preflight::Pending(mut check) =
                    assignment(&forge, &bus, &fx.s, &[], &note, Some(task_fix))
                        .await
                        .unwrap()
                else {
                    panic!("open task in {event} repository")
                };
                fx.api.set(|r| r.issue(8).closed = true);
                assert!(
                    check
                        .state
                        .recheck_and_admit(&forge, &bus, &fx.s, &[], &note, (Some(task_fix), None))
                        .await
                        .unwrap()
                        .unwrap_err()
                        .contains("demo#8")
                );
                bus.ended_put(&pending.recipient, &pending.task().unwrap(), seq)
                    .await
                    .unwrap();
            })
            .await;
        }
    }

    #[tokio::test]
    async fn closed_trees_and_owner_prs_stay_out_of_both_dispatch_rechecks() {
        use crate::forge::{RateLimit, RepoRound};
        use serde_json::json;
        let Some(h) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&h).await;
        let mut fx = crate::testutil::forgejo::Fixture::new(&["demo"]);
        fx.s.open_pr_caps.insert("demo".into(), 2);
        let forge = |r: &str| crate::forge::for_repo(&fx.gh, &fx.s, r);
        let head = "a".repeat(40);
        for n in [1, 2, 3, 4] {
            bus.tree_put(&serde_json::from_value(json!({
                "host":"test", "seat":format!("w{n}"), "task":{"repo":"demo","issue":n},
                "seq":n, "path":"unused", "branch":format!("work-{n}"), "created_at":"20260401T080000Z"
            })).unwrap()).await.unwrap();
        }
        fx.api.set(|r| {
            r.issue(1).closed = true;
            r.issue(2).closed = true;
            r.issue(3);
            r.issue(4);
            r.pull(7, &head).branch = Some("work-4".into());
            r.pull(8, &head).author = Some(fx.s.owner.to_ascii_uppercase());
        });
        fx.run(async {
            let pulls = forge("demo")
                .unwrap()
                .open_pull_evidence("demo")
                .await
                .unwrap();
            let round = Round {
                repos: vec![RepoRound {
                    repo: "demo".into(),
                    complete: true,
                    listed: pulls.len(),
                    pulls: Some(pulls),
                    ..Default::default()
                }],
                missing: vec![],
                allowance: RateLimit::unmetered(),
            };
            let (published, _) = History::default()
                .publish(&forge, &bus, &fx.s, &round, |_| 60)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(published.pending.len(), 2);
            let row = &published.repos["demo"];
            assert_eq!(row.tasks, [3]);
            assert_eq!(row.count, 2);
            assert!(row.pulls.iter().any(|p| p.number == 8 && p.owner));
            let (mut snapshot, mut work, _, mut prior) =
                observe_with_prior(&forge, &bus, &fx.s, &[], "demo")
                    .await
                    .unwrap();
            for _ in 0..2 {
                reconcile_notes(&bus, &fx.s, &[], &mut snapshot, &mut work, &mut prior)
                    .await
                    .unwrap();
                let reason = check_limit(&fx.s, &snapshot, "demo").unwrap_err();
                assert!(
                    reason.contains("2 of 2")
                        && reason.contains("#7 ")
                        && reason.contains("task #3")
                        && reason.contains("1 owner"),
                    "{reason}"
                );
                assert!(!reason.contains("#1") && !reason.contains("#2") && !reason.contains("#8"));
                assert_eq!(work.trees.len(), 2);
                assert!(
                    crate::routing::worker::round_limit(
                        &fx.s,
                        &Seat::new("w1").unwrap(),
                        &snapshot,
                        &work
                    )
                    .is_none()
                );
            }
            // One landing, one release. The bridge has not cleaned any trees.
            fx.api.set(|r| {
                r.pulls.get_mut(&7).unwrap().merged = Some("b".repeat(40));
                r.issue(4).closed = true;
            });
            let (after, held, _) = observe(&forge, &bus, &fx.s, &[], "demo").await.unwrap();
            assert_eq!(after.repos["demo"].count, 1);
            assert_eq!(held.trees.len(), 1);
            assert_eq!(bus.trees_strict().await.unwrap().len(), 4);
            fx.api.set(|r| {
                r.issues.remove(&3);
            });
            let (unread, _, _) = observe(&forge, &bus, &fx.s, &[], "demo").await.unwrap();
            assert_eq!(
                check_limit(&fx.s, &unread, "demo").unwrap_err(),
                capacity::missing_row("demo")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn removing_simple_on_a_large_change_invalidates_clean_status() {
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
            owner: false,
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
    fn audit_reason_must_fit_in_full_after_redaction_and_escaping() {
        let prefix = "landing general | gate loses receipts | restore lookup ";
        let padded = format!("{prefix}{}", "a".repeat(297 - prefix.len()));
        let exact = format!("{padded}界");
        assert_eq!(
            override_reasons(Some(&exact), None).unwrap(),
            format!("--over-cap {exact}")
        );
        for too_long in [
            format!("{exact} preserve the remedy"),
            format!("{padded}''"),
        ] {
            assert!(override_reasons(None, Some(&too_long)).is_err());
        }
        let sensitive = format!("{prefix}token={}", "a".repeat(340));
        assert_eq!(
            override_reasons(None, Some(&sensitive)).unwrap(),
            format!("--second-task {prefix}[redacted]")
        );
    }

    #[test]
    fn ambiguous_branch_never_absorbs_two_pending_tasks_or_an_exact_match() {
        let s = crate::testutil::settings();
        let mut work = Work::default();
        let mut note = Note::new(
            s.controller,
            Seat::new("worker").unwrap(),
            Kind::Assign,
            "work",
        );
        note.repo = Some("demo".into());
        note.branch = Some("shared".into());
        for i in [1, 2] {
            note.issue = i;
            fold(&mut work.pending, i, &note);
        }
        let pull = |number| crate::forge::OpenPull {
            author: None,
            number,
            head: "a".repeat(40),
            branch: "shared".into(),
            head_repo: Some("owner/demo".into()),
            draft: true,
        };
        let mut row = Row::default();
        reconcile(&mut row, vec![pull(7)], "owner/demo", "owner");
        work.recount("demo", &mut row);
        assert_eq!(row.tasks, [1, 2]);
        assert_eq!(row.count, 3);
        reconcile(&mut row, vec![pull(1)], "owner/demo", "owner");
        work.recount("demo", &mut row);
        assert_eq!(row.tasks, [2]);
        assert_eq!(row.count, 2);
        work.pending.remove(0);
        reconcile(&mut row, vec![pull(7), pull(8)], "owner/demo", "owner");
        work.recount("demo", &mut row);
        assert_eq!(row.tasks, [2]);
        reconcile(&mut row, vec![pull(8)], "owner/demo", "owner");
        work.recount("demo", &mut row);
        assert_eq!(row.count, 1);
    }

    #[test]
    fn reconcile_adds_new_drafts_and_keeps_a_clean_fork_without_a_local_binding() {
        let mut row = Row::default();
        let open = |number, draft| crate::forge::OpenPull {
            author: None,
            number,
            head: "a".repeat(40),
            branch: "work".into(),
            head_repo: Some("fork/demo".into()),
            draft,
        };
        reconcile(&mut row, vec![open(1, false)], "owner/demo", "owner");
        row.pulls[0].clean = true;
        reconcile(
            &mut row,
            vec![open(1, false), open(2, true)],
            "owner/demo",
            "owner",
        );
        assert_eq!(row.total(), 2);
        assert!(row.pulls[0].clean && row.pulls[0].branch.is_none());
        assert!(row.pulls[1].draft);
        let mut moved = open(1, false);
        moved.head = "b".repeat(40);
        reconcile(&mut row, vec![moved], "owner/demo", "owner");
        assert_eq!(row.pulls.len(), 1);
        assert!(!row.pulls[0].clean);
    }

    #[test]
    fn slow_round_capacity_stays_usable_and_expires_when_publication_stops() {
        let interval = Duration::from_secs(300);
        let previous_work = Duration::from_secs(17 * 60);
        let mut snapshot = Snapshot {
            observed: 100,
            cadence_secs: capacity_cadence_secs(
                interval,
                Duration::ZERO,
                previous_work,
                Duration::ZERO,
            ),
            ..Default::default()
        };
        let mut s = crate::testutil::settings();
        s.open_pr_caps.insert("demo".into(), 2);
        snapshot.repos.insert(
            "demo".into(),
            Row {
                cap: Some(2),
                count: 1,
                tasks: vec![1],
                ..Default::default()
            },
        );

        // The next publication can take 17 minutes of work plus the 5-minute wait.
        let during_round = snapshot.observed + 22 * 60;
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let current = Snapshot::read(&encoded, during_round).unwrap();
        assert_eq!(
            check_limit(&s, &current, "demo").unwrap(),
            Some("cap: 1 of 2".into())
        );

        let row = snapshot.repos.get_mut("demo").unwrap();
        row.tasks.push(2);
        row.count = row.total();
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let current = Snapshot::read(&encoded, during_round).unwrap();
        assert!(
            check_limit(&s, &current, "demo")
                .unwrap_err()
                .starts_with("cap reached:")
        );

        let expiry = snapshot.observed + 44 * 60;
        assert!(Snapshot::read(&encoded, expiry).is_some());
        let stale = Snapshot::read(&encoded, expiry + 1).unwrap_or_default();
        assert_eq!(
            check_limit(&s, &stale, "demo").unwrap_err(),
            capacity::missing_row("demo")
        );
    }

    #[test]
    fn capacity_cadence_covers_fast_to_slow_rounds_and_bounds_outliers() {
        let interval = Duration::from_secs(300);
        let fast = capacity_cadence_secs(interval, Duration::ZERO, Duration::ZERO, Duration::ZERO);
        assert_eq!(
            fast * 2,
            30 * 60,
            "a fast round leaves time for a slow successor"
        );
        assert_eq!(
            capacity_cadence_secs(
                interval,
                Duration::from_secs(15 * 60),
                Duration::ZERO,
                Duration::ZERO
            ),
            20 * 60
        );
        assert_eq!(
            capacity_cadence_secs(
                interval,
                Duration::from_secs(2 * 3600),
                Duration::ZERO,
                Duration::from_secs(3600)
            ),
            30 * 60
        );
    }

    #[test]
    fn preparation_leaves_time_until_the_next_capacity_publication() {
        let minute = Duration::from_secs(60);
        let preparation = 9 * minute;
        let wait = 5 * minute;
        let snapshot = Snapshot {
            observed: minute.as_secs() as i64,
            cadence_secs: capacity_cadence_secs(
                wait,
                minute + preparation,
                Duration::ZERO,
                preparation,
            ),
            ..Default::default()
        };
        let published = snapshot.observed + preparation.as_secs() as i64;
        let next_publication = published + (wait + 17 * minute).as_secs() as i64;
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(Snapshot::read(&encoded, next_publication).is_some());
        assert!(Snapshot::read(&encoded, published + (30 * minute).as_secs() as i64).is_some());
        assert!(Snapshot::read(&encoded, published + (30 * minute).as_secs() as i64 + 1).is_none());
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
                owner: false,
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
        work.recount("demo", &mut row);
        assert_eq!(row.count, 8);
        snapshot.repos.insert("demo".into(), row);
        note.issue = 8;
        note.recipient = Seat::new("w8").unwrap();
        let refusal = |settings: &Settings, n: &Note, reason| {
            repo_refusal(settings, &snapshot, "demo", n, reason)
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
        assert!(refusal(&s, &note, Some("expedite")).is_some());
        let general = "landing general | verdict lookup fails | repair gate lookup";
        let specific = "landing #101 | merge loses receipts | restore receipt transfer";
        assert!(refusal(&s, &note, Some(general)).is_none());
        assert!(refusal(&s, &note, Some(specific)).is_none());
        assert!(
            refusal(
                &s,
                &note,
                Some("landing #99 | merge loses receipts | restore receipt transfer")
            )
            .is_some()
        );
        assert!(repo_refusal(&s, &Snapshot::default(), "demo", &note, Some(general)).is_some());
        for reason in [
            "",
            "repair",
            "priority",
            "feature",
            "landing general",
            "landing general | priority | repair",
            "landing #0 | gate fails | restore gate",
            "landing general | gate fails | ",
        ] {
            assert!(override_reasons(Some(reason), None).is_err());
            assert!(override_reasons(None, Some(reason)).is_err());
        }
        assert!(override_reasons(Some(general), Some(specific)).is_ok());
        note.kind = Kind::Sendback;
        assert!(refusal(&s, &note, None).is_none());
        note.kind = Kind::Assign;
        s.preferences.push(hgl_ai_config::Preference {
            seats: vec![note.recipient.clone()],
            outside_cap: true,
            ..Default::default()
        });
        assert!(refusal(&s, &note, None).is_some());
        fold(&mut work.pending, 8, &note);
        let row = snapshot.repos.get_mut("demo").unwrap();
        work.recount("demo", row);
        assert_eq!(row.count, 9);
        note.issue = 7;
        note.recipient = Seat::new("w7").unwrap();
        note.kind = Kind::Closed;
        fold(&mut work.pending, 9, &note);
        work.recount("demo", row);
        assert_eq!(row.count, 8);
        assert!(!row.available());
    }

    #[test]
    fn a_task_counts_once_from_assignment_through_rework_and_landing() {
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
        work.recount("demo", &mut row);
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
            owner: false,
        });
        work.trees.push(serde_json::from_value(serde_json::json!({
          "host":"test","seat":"worker","task":{"repo":"demo","issue":1},"path":"unused","created_at":"now","branch":"work"
        })).unwrap());
        work.pending.clear();
        work.recount("demo", &mut row);
        assert_eq!(row.count, 1);
        assert!(row.tasks.is_empty());
        let mut settings = s;
        settings.open_pr_caps.insert("demo".into(), 1);
        row.cap = Some(1);
        let mut snapshot = Snapshot::default();
        snapshot.repos.insert("demo".into(), row);
        for (stage, clean) in [
            ("Ready", false),
            ("review", false),
            ("build", true),
            ("gate", true),
            ("sign-off", true),
            ("owner hold", true),
            ("landing", true),
            ("withdrawn for correction", false),
            ("Ready again", false),
        ] {
            let row = snapshot.repos.get_mut("demo").unwrap();
            let pull = &mut row.pulls[0];
            pull.draft = false;
            pull.ready = stage != "withdrawn for correction";
            pull.clean = clean;
            pull.reason = stage.into();
            if stage == "Ready again" {
                pull.head = "b".repeat(40);
            }
            work.recount("demo", row);
            assert_eq!(row.count, 1);
            let refusal = check_limit(&settings, &snapshot, "demo").unwrap_err();
            assert!(refusal.contains(&format!("#2 {stage}")), "{refusal}");
        }
        let row = snapshot.repos.get_mut("demo").unwrap();
        row.pulls.clear();
        work.trees.clear();
        work.recount("demo", row);
        assert_eq!(row.count, 0);
        assert!(row.available());
    }

    #[test]
    fn withdrawal_and_corrected_ready_keep_the_slot_and_change_the_prefix() {
        use crate::train::{Car, ahead::prefix_key};
        let car = |pr, head: &str| -> Car {
            serde_json::from_value(serde_json::json!({
                "pr":pr, "head":head, "own":head, "ready_at":"20261215T000000Z"
            }))
            .unwrap()
        };
        let main = "a".repeat(40);
        let old = car(7, &"b".repeat(40));
        let successor = car(8, &"c".repeat(40));
        let corrected = car(7, &"d".repeat(40));
        let before = prefix_key(&main, &[old.clone(), successor.clone()]);
        let withdrawn = prefix_key(&main, std::slice::from_ref(&successor));
        let after = prefix_key(&main, &[corrected.clone(), successor]);
        assert_ne!(before, withdrawn);
        assert_ne!(before, after);
        assert_ne!(withdrawn, after);

        let mut row = Row::default();
        let open = |head| crate::forge::OpenPull {
            number: 7,
            author: None,
            head,
            branch: "work".into(),
            head_repo: Some("owner/demo".into()),
            draft: false,
        };
        reconcile(&mut row, vec![open(old.head)], "owner/demo", "owner");
        row.pulls[0].ready = true;
        row.pulls[0].clean = true;
        assert_eq!(row.total(), 1);
        // Re-entry cannot carry the old Ready or review to a different head.
        reconcile(&mut row, vec![open(corrected.head)], "owner/demo", "owner");
        assert!(!row.pulls[0].ready && !row.pulls[0].clean);
        row.pulls[0].ready = true;
        assert_eq!(row.total(), 1);
    }

    #[test]
    fn pending_holder_is_exempt_from_rotation_on_resend_and_recheck() {
        let s = crate::testutil::settings();
        let snapshot = Snapshot::default();
        let w1 = Seat::new("w1").unwrap();
        let mut note = Note::new(s.controller.clone(), w1.clone(), Kind::Assign, "work");
        note.repo = Some("demo".into());
        note.issue = 7;

        // No pending assignment: a new assignment is refused by the rotation gate.
        let empty = Work::default();
        let err = check_admission(
            &s,
            &snapshot,
            &empty,
            "demo",
            &note,
            None,
            None,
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
                &snapshot,
                &work,
                "demo",
                &note,
                None,
                None,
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
            &snapshot,
            &work,
            "demo",
            &foreign,
            None,
            None,
            Some("seat w2 is out of rotation"),
        )
        .unwrap_err();
        assert!(err.contains("already held by w1"), "{err}");
    }
}
