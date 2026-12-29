//! More work from triage while places and allowance stand unused (#6826).
//!
//! A watcher measures the free places with the picker itself and compares the
//! preferred accounts with an even pace to the target. Where both leave room it
//! sends one `note.triage` with the cause `refill`. The event consumer takes the
//! answer or the end of that note. Both write `doc.coordinator.refill`, each over
//! the revision that it read. The request is saved before its note goes out.
//!
//! Nothing starts by the answer: a released task comes by its label event and the
//! usual admission.
use super::*;
use crate::{LandingSettings, Live, Refill, Tuning, UsageRecord, accounts, redact};
use futures::{FutureExt, stream::SelectAll};
use hgl_ai_kit::{
    About, Draft,
    clock::{parse_stamp, utc_stamp},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{convert::Infallible, sync::Arc};

const DOC: &str = "doc.coordinator.refill";
const CAUSE: &str = "refill";
/// How the ID of each of its notes begins. No other note has it.
const NOTE: &str = "refill-";
const SHORT: &str = "refill-short";
const EVENT: &str = "evt.roles.refilled";
const ROLE: &str = "triage";
/// No more places than these are counted: the rules can leave out each limit.
const MOST: usize = 256;
const CLASSES: [Complexity; 3] = [
    Complexity::Simple,
    Complexity::Standard,
    Complexity::Complex,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ByClass {
    simple: usize,
    standard: usize,
    complex: usize,
}

impl ByClass {
    fn set(&mut self, class: Complexity, n: usize) {
        match class {
            Complexity::Simple => self.simple = n,
            Complexity::Standard => self.standard = n,
            Complexity::Complex => self.complex = n,
            Complexity::Any => (),
        }
    }
}

/// An account that is behind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Pace {
    used_pct: f64,
    even_pct: f64,
}

/// The request that is out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Request {
    note: String,
    repo: String,
    tasks: usize,
    at: String,
}

/// What `doc.coordinator.refill.v1` names, and `own`, which is the unit's alone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    free: usize,
    by_class: ByClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since: Option<String>,
    accounts: BTreeMap<String, Pace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request: Option<Request>,
    answers: BTreeMap<String, Value>,
    #[serde(default)]
    own: Own,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Own {
    /// The last request's number.
    number: i64,
    /// The free places of the accounts that are behind. `free` is of the fleet.
    room: usize,
    /// The note of the request that is out.
    #[serde(skip_serializing_if = "Option::is_none")]
    out: Option<Out>,
    #[serde(skip_serializing_if = "Option::is_none")]
    round: Option<Round>,
    /// The operator knows, and the places were not filled since.
    told: bool,
    /// The word to the operator, until it is out.
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<Notice>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Out {
    to: String,
    body: Value,
    sent: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Notice {
    id: String,
    reason: String,
}

/// Each repository is asked at most once in a round, one after the other.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Round {
    at: String,
    /// The places were filled since it began, so it is no shortage.
    filled: bool,
    /// No repository is left to ask.
    over: bool,
    /// How each repository's request ended.
    done: BTreeMap<String, String>,
    /// When a failed request is tried once more.
    again: BTreeMap<String, String>,
}

fn seconds(n: u64) -> chrono::Duration {
    const LONGEST: i64 = 10 * 365 * 86_400;
    chrono::Duration::seconds(i64::try_from(n).unwrap_or(LONGEST).min(LONGEST))
}

/// How long a usage window is, by the names that usage gives them.
fn length(window: &str) -> Option<chrono::Duration> {
    let minutes = match window {
        "week" => 7 * 1440,
        "month" => 30 * 1440,
        w => {
            let unit = match w.as_bytes().last()? {
                b'm' => 1,
                b'h' => 60,
                b'd' => 1440,
                _ => return None,
            };
            let n: i64 = w[..w.len() - 1].parse().ok()?;
            n.checked_mul(unit)?
        }
    };
    chrono::Duration::try_minutes(minutes).filter(|l| *l > chrono::Duration::zero())
}

/// The preferred accounts whose use is below an even pace to the target, and when
/// time alone next puts one there.
fn behind(
    rules: &Rules,
    set: &Refill,
    usage: &[UsageRecord],
    now: Time,
) -> (BTreeMap<String, Pace>, Option<Time>) {
    let mut found = BTreeMap::new();
    let mut next: Option<Time> = None;
    let Some(length) = length(&set.window) else {
        return (found, next);
    };
    let whole = length.num_seconds() as f64;
    for login in &set.accounts {
        let Some(account) = rules.accounts.get(login) else {
            continue;
        };
        let read = crate::rotation::reading(login, account, &rules.usage_dispatch, usage);
        let bucket = read.and_then(|r| {
            let mut buckets = r.buckets.iter();
            buckets.find(|b| b.scope == "all" && b.window == set.window)
        });
        let Some(bucket) = bucket else { continue };
        // A figure from before the reset says nothing of the window that runs now.
        let resets = bucket.resets_at.as_deref().and_then(parse_stamp);
        let start = resets
            .filter(|t| *t > now)
            .and_then(|t| t.checked_sub_signed(length));
        let Some(start) = start else { continue };
        let used = bucket.used_pct;
        if !(0.0..=100.0).contains(&used) {
            continue;
        }
        let passed = (now - start).num_seconds() as f64 / whole;
        let even = set.target_pct * passed.clamp(0.0, 1.0);
        if used < even {
            // One decimal, so that the passing of time alone is seldom a write.
            let even_pct = (even * 10.0).round() / 10.0;
            let pace = Pace {
                used_pct: used,
                even_pct,
            };
            found.insert(login.clone(), pace);
        } else if used < set.target_pct {
            let at = (whole * used / set.target_pct).ceil() as i64 + 1;
            let at = start.checked_add_signed(chrono::Duration::seconds(at));
            next = next.into_iter().chain(at).min();
        }
    }
    (found, next)
}

/// The repositories that can be asked, in the owner's order.
fn order(rules: &Rules, set: &Refill, landing: &LandingSettings) -> Vec<String> {
    let mut repos = set.repos.clone();
    repos.retain(|r| !rules.freezes.contains_key(r) && !landing.followed(r));
    repos.sort_by_key(|r| rules.priority(r));
    repos
}

impl Saved {
    async fn read(hub: &dyn Hub) -> Result<(Self, Option<Revision>)> {
        Ok(match hub.doc_get(DOC).await? {
            Some(d) if d.is_deleted() => (Self::default(), Some(d.revision)),
            Some(d) => (serde_json::from_value(d.value)?, Some(d.revision)),
            None => (Self::default(), None),
        })
    }

    async fn save(&self, hub: &dyn Hub, revision: &mut Option<Revision>) -> Result<(), HubError> {
        let value = json!(self);
        *revision = Some(match *revision {
            Some(at) => hub.doc_update(DOC, value, at).await?,
            None => hub.doc_create(DOC, value).await?,
        });
        Ok(())
    }

    /// The rules want no more work. A request that is out still ends by its event.
    fn switch_off(&mut self) {
        self.free = 0;
        self.by_class = ByClass::default();
        self.since = None;
        self.accounts.clear();
        self.own.room = 0;
        self.own.round = None;
        self.own.told = false;
        self.own.notice = None;
    }

    fn end_request(&mut self, how: Option<&str>) {
        self.own.out = None;
        let Some(request) = self.request.take() else {
            return;
        };
        if let Some(how) = how {
            let round = self.own.round.get_or_insert_default();
            round.done.insert(request.repo, how.to_owned());
        }
    }

    /// The note of the request had its turn, or was dropped, with no answer.
    fn unanswered(&mut self, how: &str, again: Time) {
        let Some(repo) = self.request.as_ref().map(|r| r.repo.clone()) else {
            return;
        };
        let round = self.own.round.get_or_insert_default();
        if how == "dropped" {
            self.end_request(Some("its note was dropped"));
        } else if round.again.insert(repo, utc_stamp(again)).is_none() {
            self.end_request(None);
        } else {
            self.end_request(Some("no answer in two turns"));
        }
    }

    /// Take this answer if it is that of the request. Gives whether it is.
    fn answered(&mut self, m: &Message) -> bool {
        let b = &m.body;
        let (Some(request), Some(out)) = (&self.request, &self.own.out) else {
            return false;
        };
        let about = m.env.about.as_ref();
        let own = b["note"].as_str() == Some(request.note.as_str())
            && b["repo"].as_str() == Some(request.repo.as_str())
            && about.is_some_and(|a| a.repo.as_ref() == Some(&request.repo) && a.issue.is_none())
            && m.env.role.as_deref() == Some(ROLE)
            && m.env.seat.as_ref() == Some(&out.to);
        if !own {
            return false;
        }
        let released: Vec<_> = b["released"].as_array().into_iter().flatten().collect();
        let within = released.len() <= request.tasks
            && CLASSES.iter().all(|class| {
                let class = class.text();
                let n = released.iter().filter(|r| r["class"] == class.as_str());
                let most = out.body["refill"]["by_class"][class.as_str()].as_u64();
                n.count() as u64 <= most.unwrap_or(0)
            });
        let repo = request.repo.clone();
        if within {
            self.answers.insert(repo, b.clone());
            self.end_request(Some("answered"));
        } else {
            // Its labels are set. Asking again would release still more.
            eprintln!("coordinator: triage released more of {repo} than it was asked for");
            self.end_request(Some("released more than it was asked for"));
        }
        true
    }

    /// What the operator is told where triage found too little.
    fn shortage(&self, set: &Refill, round: &Round) -> String {
        let mut said = format!(
            "triage found too little work: {} places are free on accounts that are behind",
            self.own.room
        );
        for (login, pace) in &self.accounts {
            said += &format!(
                "; {login} has used {}% of its {} and {}% is even",
                pace.used_pct, set.window, pace.even_pct
            );
        }
        for repo in &set.repos {
            let Some(answer) = self.answers.get(repo) else {
                let how = round.done.get(repo).map(String::as_str);
                let how = how.unwrap_or("not asked, as nothing of it can start now");
                said += &format!("; {repo}: {how}");
                continue;
            };
            let released = answer["released"].as_array().map_or(0, Vec::len);
            said += &format!("; {repo}: {released} released of {}", answer["looked_at"]);
            for held in answer["held"].as_array().into_iter().flatten() {
                said += &format!(
                    ", #{} needs the {} ({})",
                    held["issue"],
                    held["by"].as_str().unwrap_or_default(),
                    held["reason"].as_str().unwrap_or_default()
                );
            }
        }
        said
    }
}

/// What the picker sees now, with the tasks that wait in the queue placed first.
struct Seen {
    places: Snapshot,
    usage: Vec<UsageRecord>,
    signed_out: BTreeSet<allowance::Login>,
    now: Time,
    /// The tasks that wait for a place or are about to have one.
    waiting: BTreeSet<Task>,
}

impl Seen {
    async fn read(
        hub: &dyn Hub,
        reading: &Reading,
        rules: &Rules,
        landing: &LandingSettings,
        tuning: Tuning,
    ) -> Result<Self> {
        // First: else a row that only the pool has is not found below, after a start.
        let rows = reading.rows(hub).await?;
        let mut s = Box::pin(places(hub, reading.clone())).await?;
        // For any task, so also the hosts that one of the listed tasks waits for.
        s.silent = again::silent_hosts(hub, None).await?;
        let tasks = reading.slots(hub, &mut s).await?;
        let nobody = Task {
            repo: String::new(),
            issue: 0,
        };
        Box::pin(reading.restore(hub, &nobody, &mut s, Some((rules, landing, tuning)))).await?;
        let open = reading.questions(hub).await?;
        if !open.is_empty() {
            let held = Box::pin(holding(hub, reading, &open, s.staffed())).await?;
            let held = held.into_iter().filter(|(_, asks)| !asks.is_empty());
            s.asked.extend(held.map(|(task, _)| task));
        }
        let usage = reading.usage(hub).await?;
        let (signed_out, offers) = allowance::state(hub).await?;
        s.waiting_offers = offers;
        let mut seen = Self {
            places: s,
            usage,
            signed_out,
            now: hub.clock().now(),
            waiting: BTreeSet::new(),
        };
        let Some((rows, _)) = rows else {
            return Ok(seen);
        };
        for row in rows {
            let task = &row.task;
            if row.work.ended {
                continue;
            }
            if row.pending.is_some() {
                // Its place is reserved.
                seen.waiting.insert(task.clone());
                continue;
            }
            let queued = tasks.of(task).iter().any(|doc| {
                let v = &doc.value;
                v["queue"].is_object()
                    && v["withdrawn"] != true
                    && v.get("closed_at").is_none()
                    && v.get("landed").is_none()
            });
            if !queued || row.begun() || !row.eligible(rules, landing.followed(&task.repo)) {
                continue;
            }
            seen.waiting.insert(task.clone());
            let Some(class) = row.work.class else {
                continue;
            };
            if !row.asks_owner(hub, reading).await?.is_empty() {
                continue;
            }
            seen.places.tasks.insert(task.clone(), row.work.clone());
            let worker = task.worker("impl");
            let pick = seen.pool(rules, &seen.places);
            let pick = pick.recommend(&worker, class, crate::Request::Bind, None);
            if let Ok(pick) = pick {
                seen.places.pending.insert(worker, pick.binding);
            }
        }
        Ok(seen)
    }

    fn pool<'a>(&'a self, rules: &'a Rules, snapshot: &'a Snapshot) -> Pool<'a> {
        Pool {
            rules,
            snapshot,
            usage: &self.usage,
            signed_out: &self.signed_out,
            now: self.now,
        }
    }

    /// How many further tasks of these repositories the picker could give an
    /// implementor, in all and of each class alone. With logins, only the places on
    /// those accounts count. It is tried with tasks that do not exist.
    fn room(
        &self,
        rules: &Rules,
        repos: &[String],
        logins: Option<&BTreeSet<String>>,
    ) -> (usize, ByClass) {
        let mut by_class = ByClass::default();
        let mut all = 0;
        for class in CLASSES {
            // This class first, and then what else fits beside it.
            let mut s = self.places.clone();
            let mut issue = u64::MAX;
            let mut n = self.place(rules, repos, logins, class, (&mut s, &mut issue));
            by_class.set(class, n);
            for other in CLASSES.into_iter().filter(|c| *c != class) {
                n += self.place(rules, repos, logins, other, (&mut s, &mut issue));
            }
            all = all.max(n);
        }
        (all, by_class)
    }

    /// Place tasks of this class until the picker refuses. Those that it puts on
    /// another account take their place too, and are not counted.
    fn place(
        &self,
        rules: &Rules,
        repos: &[String],
        logins: Option<&BTreeSet<String>>,
        class: Complexity,
        (s, issue): (&mut Snapshot, &mut u64),
    ) -> usize {
        let mut n = 0;
        for _ in 0..MOST {
            let pick = repos.iter().find_map(|repo| {
                let task = Task {
                    repo: repo.clone(),
                    issue: *issue,
                };
                let worker = task.worker("impl");
                let pool = self.pool(rules, s);
                let pick = pool.recommend(&worker, class, crate::Request::Bind, None);
                Some((worker, pick.ok()?.binding))
            });
            let Some((worker, binding)) = pick else {
                break;
            };
            *issue -= 1;
            let login = binding.account.as_ref();
            let counts = logins.is_none_or(|own| login.is_some_and(|l| own.contains(l)));
            n += usize::from(counts);
            s.tasks.entry(worker.task.clone()).or_default().class = Some(class);
            s.pending.insert(worker, binding);
        }
        n
    }
}

/// One look, with all that it read.
struct Look<'a> {
    hub: &'a dyn Hub,
    reading: &'a Reading,
    rules: &'a Rules,
    set: &'a Refill,
    tuning: Tuning,
    seen: Seen,
    /// The repositories that can be asked.
    repos: Vec<String>,
    /// The accounts whose places count.
    logins: BTreeSet<String>,
}

impl Look<'_> {
    /// The released issues whose labels the coordinator has not seen yet. Each
    /// will take a place that still looks free.
    async fn unseen(&self, answers: &BTreeMap<String, Value>) -> Result<usize> {
        let staffed = self.seen.places.staffed();
        let mut n = 0;
        for (repo, answer) in answers {
            for released in answer["released"].as_array().into_iter().flatten() {
                let Some(issue) = released["issue"].as_u64() else {
                    continue;
                };
                let repo = repo.clone();
                let task = Task { repo, issue };
                if staffed.contains(&task) || self.seen.waiting.contains(&task) {
                    continue;
                }
                let row = self.reading.row(self.hub, &task).await?;
                n += usize::from(!row.work.ended && !row.begun());
            }
        }
        Ok(n)
    }

    /// The tasks of the repository that are at work or wait for a place, with the
    /// files that their pull requests change.
    async fn in_hand(&self, repo: &str) -> Result<Vec<Value>> {
        let s = &self.seen.places;
        let mut tasks = s.staffed();
        tasks.extend(s.slots.iter().chain(&self.seen.waiting).cloned());
        tasks.retain(|t| t.repo == repo && !s.ended(t));
        let mut found = Vec::new();
        for task in tasks {
            let row = self.reading.row(self.hub, &task).await?;
            let (pr, paths) = match row.review.open_files() {
                Some((pr, paths)) => (Some(pr), paths),
                None => (s.task_prs.get(&task).copied(), None),
            };
            let all = paths.unwrap_or_default();
            let shown = &all[..all.len().min(self.tuning.refill_files)];
            found.push(json!({"issue":task.issue,"pr":pr,"files":shown,
                "files_complete":paths.is_some() && shown.len() == all.len()}));
        }
        Ok(found)
    }

    /// Work is wanted and nothing is out. Ask the next repository, or note that
    /// none is left. Gives when to look again for it, if time alone decides.
    async fn ask(&self, doc: &mut Saved) -> Result<Option<Time>> {
        let (set, now) = (self.set, self.seen.now);
        // The health check says why there is none.
        let Ok(to) = triage::seat(self.rules) else {
            return Ok(None);
        };
        let every = seconds(set.every_seconds);
        let ends = |r: &Round| parse_stamp(&r.at).map_or(now, |at| at + every);
        let unseen = self.unseen(&doc.answers).await?;
        let mut left = doc.own.room.saturating_sub(unseen);
        // One with repositories to ask goes on past its time.
        let old = doc.own.round.take().filter(|r| {
            let waits = r.over || r.filled || left < set.least_free;
            now < ends(r) || !waits
        });
        let mut round = old.unwrap_or_else(|| {
            doc.answers.clear();
            left = doc.own.room;
            Round {
                at: utc_stamp(now),
                ..Round::default()
            }
        });
        if round.over || left < set.least_free {
            let at = ends(&round);
            doc.own.round = Some(round);
            return Ok(Some(at));
        }
        let mut busy = false;
        let mut next: Option<Time> = None;
        for repo in &self.repos {
            if round.done.contains_key(repo) {
                continue;
            }
            let again = round.again.get(repo).and_then(|at| parse_stamp(at));
            if let Some(at) = again.filter(|at| *at > now) {
                busy = true;
                next = Some(next.map_or(at, |other| other.min(at)));
                continue;
            }
            let one = std::slice::from_ref(repo);
            let (room, by_class) = self.seen.room(self.rules, one, Some(&self.logins));
            let tasks = room.min(left).min(set.most_tasks);
            if tasks == 0 {
                continue;
            }
            if triage::running(self.hub, repo).await? {
                // Its end changes a document that the watcher follows.
                busy = true;
                continue;
            }
            let number = (doc.own.number + 1).max(now.timestamp());
            let digest = format!("{:x}", Sha256::digest(repo.as_bytes()));
            let in_hand = self.in_hand(repo).await?;
            let body = json!({"cause":CAUSE,"refill":{"tasks":tasks,"by_class":by_class,
                "labels":set.labels,"unblock":set.unblock,"in_hand":in_hand}});
            doc.request = Some(Request {
                note: format!("{NOTE}{number}-{}", &digest[..12]),
                repo: repo.clone(),
                tasks,
                at: utc_stamp(now),
            });
            doc.own.number = number;
            doc.own.out = Some(Out {
                to,
                body,
                sent: false,
            });
            doc.own.round = Some(round);
            return Ok(None);
        }
        if !busy {
            round.over = true;
            next = Some(ends(&round));
            if !round.filled && !doc.own.told {
                doc.own.told = true;
                let reason = doc.shortage(set, &round);
                doc.own.notice = Some(Notice {
                    id: format!("{SHORT}-{}", round.at),
                    reason: redact::single_line(&reason, self.tuning.escalation_bytes),
                });
            }
        }
        doc.own.round = Some(round);
        Ok(next)
    }
}

/// Asks triage for more work beside the decisions, never in the path of one.
pub struct Refiller {
    notes: Arc<dyn Notes>,
    landing: LandingSettings,
}

impl Refiller {
    pub fn new(notes: Arc<dyn Notes>, landing: LandingSettings) -> Self {
        Self { notes, landing }
    }

    /// Send what is saved and not out yet, and note that it is.
    async fn deliver(
        &self,
        hub: &dyn Hub,
        doc: &mut Saved,
        revision: &mut Option<Revision>,
    ) -> Result<()> {
        let mut sent = false;
        if let (Some(request), Some(out)) = (&doc.request, &mut doc.own.out)
            && !out.sent
        {
            let to = Seat::Control {
                name: out.to.clone(),
            };
            // It names no issue, so it opens no topic at the seat.
            let note = Draft::new("note.triage", out.body.clone())
                .v(2)
                .id(&request.note)
                .about(About {
                    repo: Some(request.repo.clone()),
                    ..About::default()
                });
            if routing::published(hub, &note, Some(&to)).await?.is_none() {
                self.notes.send(hub, &to, note).await?;
            }
            out.sent = true;
            sent = true;
        }
        if let Some(notice) = doc.own.notice.take() {
            let body = json!({"trigger":0,"rule":SHORT,"action":"escalate","state":"applied",
                "to":null,"candidates":[],"reason":notice.reason});
            let event = Draft::new("evt.coordinator.decision", body)
                .v(2)
                .id(notice.id);
            if routing::published(hub, &event, None).await?.is_none() {
                hub.publish(event).await?;
            }
            sent = true;
        }
        if sent {
            doc.save(hub, revision).await?;
        }
        Ok(())
    }

    /// Look once: write the figures if they changed, and ask if work is wanted.
    /// Gives when the answer can change with no event.
    pub async fn check(&self, hub: &dyn Hub, kept: &Kept, tuning: Tuning) -> Result<Option<Time>> {
        let (mut doc, mut revision) = Saved::read(hub).await?;
        self.deliver(hub, &mut doc, &mut revision).await?;
        let before = doc.clone();
        let rules = rules(hub).await?;
        // The health check names a section that is wrong.
        let Ok(Some(set)) = rules.refilling() else {
            doc.switch_off();
            if doc != before {
                doc.save(hub, &mut revision).await?;
            }
            return Ok(None);
        };
        let reading = Reading::new(kept, tuning);
        let seen = Seen::read(hub, &reading, &rules, &self.landing, tuning);
        let seen = Box::pin(seen).await?;
        let now = seen.now;
        let (accounts, slower) = behind(&rules, set, &seen.usage, now);
        let logins: BTreeSet<_> = if accounts.is_empty() {
            set.accounts.iter().cloned().collect()
        } else {
            accounts.keys().cloned().collect()
        };
        let repos = order(&rules, set, &self.landing);
        (doc.free, doc.by_class) = seen.room(&rules, &repos, None);
        (doc.own.room, _) = seen.room(&rules, &repos, Some(&logins));
        doc.accounts = accounts;
        let enough = doc.own.room >= set.least_free;
        if !enough {
            doc.own.told = false;
            if let Some(round) = &mut doc.own.round {
                round.filled = true;
            }
        }
        let wanted = enough && !doc.accounts.is_empty();
        if wanted {
            doc.since.get_or_insert_with(|| utc_stamp(now));
        } else {
            doc.since = None;
        }
        let turn = seen.pool(&rules, &seen.places).next_turn();
        let mut asks = None;
        if wanted && doc.request.is_none() {
            let look = Look {
                hub,
                reading: &reading,
                rules: &rules,
                set,
                tuning,
                seen,
                repos,
                logins,
            };
            asks = Box::pin(look.ask(&mut doc)).await?;
        }
        if doc != before {
            doc.save(hub, &mut revision).await?;
            self.deliver(hub, &mut doc, &mut revision).await?;
        }
        let every = now + seconds(set.every_seconds);
        let next = [turn, slower, asks, Some(every)].into_iter().flatten();
        Ok(next.filter(|at| *at > now).min())
    }

    /// Look after each change and when time alone can change the answer. No fault
    /// of the hub or of a record ends this: it is logged, and tried again.
    pub async fn watch(self, hub: Arc<dyn Hub>, tuning: Live, kept: Kept) -> Infallible {
        let clock = hub.clock();
        let mut last = None;
        loop {
            let Err(e) = self.follow(hub.as_ref(), &tuning, &kept, &mut last).await;
            log(&mut last, &e, tuning.get());
            clock.until(clock.now() + accounts::every(&tuning)).await;
        }
    }

    async fn follow(
        &self,
        hub: &dyn Hub,
        tuning: &Live,
        kept: &Kept,
        last: &mut Option<String>,
    ) -> Result<Infallible> {
        let clock = hub.clock();
        let mut changed = SelectAll::new();
        for name in [RULES, KEY, DOC, allowance::WAITS, BIND.doc] {
            changed.push(accounts::changes(hub.doc_watch(name).await?));
        }
        for prefix in [allowance::ACCOUNTS, accounts::SEATS, triage::DOCS] {
            changed.push(accounts::changes(hub.doc_watch_all(prefix).await?));
        }
        loop {
            // One look serves every change that is here already.
            while let Some(Some(change)) = changed.next().now_or_never() {
                change?;
            }
            let ready = clock.now() + accounts::every(tuning);
            let next = match Box::pin(self.check(hub, kept, tuning.get())).await {
                Ok(next) => {
                    *last = None;
                    next
                }
                Err(e) => {
                    // The event consumer wrote meanwhile: look at what it wrote.
                    let moved = e.downcast_ref::<HubError>();
                    if !matches!(moved, Some(HubError::Conflict { .. })) {
                        log(last, &e, tuning.get());
                    }
                    Some(ready)
                }
            };
            let due = async {
                match next {
                    Some(at) => clock.until(at).await,
                    None => futures::future::pending().await,
                }
            };
            tokio::select! {
                Some(change) = changed.next() => change?,
                () = due => (),
            }
            clock.until(ready).await;
        }
    }
}

/// Say a failure once for as long as it stays the same.
fn log(last: &mut Option<String>, e: &anyhow::Error, tuning: Tuning) {
    let why = redact::single_line(&format!("{e:#}"), tuning.escalation_bytes);
    if last.as_ref() != Some(&why) {
        eprintln!("coordinator: the look for free places failed: {why}");
        *last = Some(why);
    }
}

impl Handling<'_> {
    /// Take the answer to the request that is out, or the end of its note.
    pub(super) async fn refill(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let ended = triage::ended(m, NOTE);
        if ended.is_none() && m.env.kind != EVENT {
            return Ok(());
        }
        let retry = seconds(self.tuning.get().triage_retry_seconds as u64);
        loop {
            let (mut doc, mut revision) = Saved::read(hub).await?;
            let Some(note) = doc.request.as_ref().map(|r| r.note.clone()) else {
                return Ok(());
            };
            match &ended {
                Some((notes, how)) if notes.contains(&note.as_str()) => {
                    doc.unanswered(how, hub.clock().now() + retry);
                }
                Some(_) => return Ok(()),
                None if doc.answered(m) => (),
                None => return Ok(()),
            }
            match doc.save(hub, &mut revision).await {
                Ok(()) => return Ok(()),
                // The watcher wrote its figures: read them again.
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Whether more work is asked for, and what is free now.
pub(super) async fn check(hub: &dyn Hub, rules: Option<&Rules>) -> Check {
    const NAME: &str = "refill";
    const FIX: &str = "correct the section refill of doc.rules";
    let Some(rules) = rules else {
        return Check::warn(NAME, "no readable rules", "check doc.rules.rules");
    };
    let set = match rules.refilling() {
        Ok(Some(set)) => set,
        Ok(None) => return Check::ok(NAME, "off: triage is not asked for more work"),
        Err(why) => return Check::warn(NAME, format!("nothing is asked for: {why}"), FIX),
    };
    if length(&set.window).is_none() {
        let why = format!("the length of the window {} is not known", set.window);
        return Check::warn(NAME, format!("nothing is asked for: {why}"), FIX);
    }
    if let Err(why) = triage::seat(rules) {
        return Check::warn(
            NAME,
            format!("nothing is asked for: {why}"),
            format!("give one control seat of the rules the role {ROLE}"),
        );
    }
    let Ok((doc, _)) = Saved::read(hub).await else {
        return Check::warn(
            NAME,
            format!("{DOC} cannot be read"),
            "check the hub and the coordinator's documents",
        );
    };
    let mut said = format!("{} places free", doc.free);
    if let Some(since) = &doc.since {
        let logins: Vec<_> = doc.accounts.keys().map(String::as_str).collect();
        said += &format!(" since {since} while {} is behind", logins.join(", "));
    }
    if let Some(request) = &doc.request {
        said += &format!(
            ", {} asks {} for {} tasks since {}",
            request.note, request.repo, request.tasks, request.at
        );
    }
    Check::ok(NAME, said)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_has_the_length_that_its_name_says() {
        let hours = |w: &str| length(w).map(|l| l.num_hours());
        assert_eq!(hours("week"), Some(168));
        assert_eq!(hours("month"), Some(720));
        assert_eq!(hours("5h"), Some(5));
        assert_eq!(hours("300m"), Some(5));
        assert_eq!(hours("2d"), Some(48));
        for unknown in ["", "h", "0h", "-5h", "fortnight", "5é"] {
            assert_eq!(length(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn a_failed_request_is_tried_once_more_and_a_dropped_one_is_not() {
        let out = |doc: &mut Saved| {
            doc.request = Some(Request {
                note: "refill-1".into(),
                repo: "demo".into(),
                tasks: 1,
                at: "20261229T120000Z".into(),
            });
        };
        let again = parse_stamp("20261229T121000Z").unwrap();
        let mut doc = Saved::default();
        out(&mut doc);
        doc.unanswered("failed", again);
        assert_eq!(doc.request, None);
        let round = doc.own.round.clone().unwrap();
        assert!(round.done.is_empty());
        assert_eq!(round.again["demo"], "20261229T121000Z");
        out(&mut doc);
        doc.unanswered("done", again);
        assert!(doc.own.round.unwrap().done.contains_key("demo"));

        let mut doc = Saved::default();
        out(&mut doc);
        doc.unanswered("dropped", again);
        assert!(doc.own.round.unwrap().done.contains_key("demo"));
    }
}
