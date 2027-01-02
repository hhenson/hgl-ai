//! Drain stops new starts, while the hub keeps queued records available
//! for resume. A successor takes them through startup reconciliation.
use super::*;
pub(super) mod policy;
use crate::{
    lane::gates::Gate,
    rank::{self, Order},
};
use futures::future::{MaybeDone, maybe_done};
use hgl_ai_kit::{
    clock::Time,
    fleet::{self, Asked},
    rank::Rank,
};
use std::pin::{Pin, pin};
use std::sync::Weak;
use tokio::sync::watch;

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(repo: &str, n: u64) -> Value {
        json!({
            "id": n.to_string(), "repo": repo, "purpose": "gate",
            "asked": {"request": {"env": {"about": {"issue": n}}}}
        })
    }

    #[tokio::test(start_paused = true)]
    async fn later_gates_from_another_repo_take_turns_at_two_places() {
        for later in [1, 2] {
            let places = Places::new(2);
            if later == 2 {
                let ranks = Order::read(&json!({"queue_order":{"a":[]}}), "a").unwrap();
                places.configure(2, BTreeMap::new(), BTreeMap::new(), ranks);
            }
            let ask = |repo, n| places.build(places.number(), &gate(repo, n)).unwrap();
            let a: Vec<_> = (1..=24).map(|n| ask("a", n)).collect();
            let first = a[0].take().unwrap();
            let second = a[1].take().unwrap();
            let b: Vec<_> = (1..=later).map(|n| ask("b", 24 + n)).collect();
            assert!(b[0].take().is_none());
            drop(first);
            let now = crate::parse_stamp("20261218T163500Z").unwrap();
            for (asker, position, count) in [(&a[2], later as usize + 1, 1), (&b[0], 1, 0)] {
                let (at, _, rule, _) = asker.position(&places.0.borrow(), now);
                assert_eq!(at, position);
                assert!(
                    rule.contains(&format!("fewer running gates first ({count} in repo)")),
                    "{rule}"
                );
            }
            assert!(a[2].take().is_none());
            let other = b[0].take().unwrap();
            drop(second);
            let third = a[2].take().unwrap();
            drop(other);
            if later == 2 {
                assert!(a[3].take().is_none());
                let next = b[1].take().unwrap();
                drop(third);
                assert!(a[3].take().is_some());
                drop(next);
            } else {
                assert!(a[3].take().is_some());
            }
        }
    }

    /// A build that moves here keeps the time of its ask.
    #[tokio::test(start_paused = true)]
    async fn the_earlier_ask_goes_first_whatever_came_first() {
        for (section, older_first) in [(json!({}), true), (json!({"queue_order":{"a":[]}}), false)]
        {
            let places = Places::new(1);
            let ranks = Order::read(&section, "a").unwrap();
            places.configure(1, BTreeMap::new(), BTreeMap::new(), ranks);
            let ask = |n, asked: &str| {
                let mut r = gate("demo", n);
                r["rank"] = json!({"class":"gate","asked":asked});
                places.build(n, &r).unwrap()
            };
            let newer = ask(1, "2026-12-18T16:35:30Z");
            let older = ask(2, "2026-12-18T16:35:00Z");
            let (first, second) = match older_first {
                true => (&older, &newer),
                false => (&newer, &older),
            };
            assert!(second.take().is_none(), "{section}");
            drop(first.take().unwrap());
            assert!(second.take().is_some());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn main_waits_behind_later_ready_and_gate() {
        let places = Places::new(1);
        let main = places
            .build(
                1,
                &json!({"id":"main","repo":"demo","purpose":"main","unit":"repository"}),
            )
            .unwrap();
        let ready = places
            .build(
                2,
                &json!({"id":"ready","repo":"demo","purpose":"ready","issue":1}),
            )
            .unwrap();
        let gate = places.build(3, &gate("demo", 2)).unwrap();
        assert!(main.take().is_none());
        drop(gate.take().unwrap());
        assert!(main.take().is_none());
        drop(ready.take().unwrap());
        assert!(main.take().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn fixed_main_still_trails_new_ready_after_wait_threshold() {
        let places = Places::new(1);
        let now = crate::parse_stamp("20261218T170100Z").unwrap();
        let clock = Arc::new(hgl_ai_kit::clock::ScriptedClock::new(now));
        places.0.send_modify(|held| held.clock = Some(clock));
        let busy = places.acquire().await.unwrap();
        let main = places
            .build(
                places.number(),
                &json!({
                    "id": "main", "repo": "demo", "purpose": "main",
                    "unit": "repository", "started_at": "20261218T160000Z"
                }),
            )
            .unwrap();
        let ready = places
            .build(
                places.number(),
                &json!({
                    "id": "ready", "repo": "demo", "purpose": "ready",
                    "issue": 1, "started_at": "20261218T170100Z"
                }),
            )
            .unwrap();
        {
            let held = places.0.borrow();
            let (ready_at, ready_for, ready_rule, ready_deadline) = ready.position(&held, now);
            assert_eq!(
                (ready_at, ready_for, ready_rule.as_str()),
                (
                    1,
                    For::Slot,
                    "ready) (ahead: other 1; first by age at 20261218T180100Z"
                )
            );
            assert!(ready_deadline.is_some());
            let (main_at, main_for, main_rule, main_deadline) = main.position(&held, now);
            assert_eq!(
                (main_at, main_for, main_rule.as_str(), main_deadline),
                (2, For::Slot, "after foreground builds", None)
            );
        }
        drop(busy);
        assert!(main.take().is_none());
        drop(ready.take().unwrap());
        assert!(main.take().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn iterate_first_ranks_ahead_of_fresh_gate_on_the_same_checkout() {
        let places = Places::new(2);
        let ranks = Order::read(
            &json!({"queue_order": {"a": ["iterate", "ready", "artifact", "gate"]}}),
            "a",
        )
        .unwrap();
        places.configure(
            2,
            BTreeMap::from([("demo".into(), 1)]),
            BTreeMap::new(),
            ranks,
        );
        let holder = places
            .build(
                places.number(),
                &json!({"id": "holder", "repo": "demo", "purpose": "ready", "issue": 7}),
            )
            .unwrap();
        let held_tree = holder.take().unwrap();
        let gate_req = json!({
            "id": "g1", "repo": "demo", "purpose": "gate",
            "started_at": "20261218T163500Z",
            "asked": {"request": {"env": {"about": {"issue": 7}}}}
        });
        let iterate_req = json!({
            "id": "i1", "repo": "demo", "purpose": "iterate", "issue": 7,
            "started_at": "20261218T163500Z",
            "asked": {"request": {"env": {"sender": "worker.impl.demo.7", "role": "impl", "about": {"issue": 7}}}}
        });
        let queued_gate = places.build(places.number(), &gate_req).unwrap();
        let queued_iterate = places.build(places.number(), &iterate_req).unwrap();
        assert!(queued_gate.take().is_none());
        assert!(queued_iterate.take().is_none());
        let now = crate::parse_stamp("20261218T163500Z").unwrap();
        {
            let held = places.0.borrow();
            let (it_at, it_for, it_rule, _) = queued_iterate.position(&held, now);
            let (gate_at, gate_for, gate_rule, _) = queued_gate.position(&held, now);
            assert_eq!(
                (it_at, it_for, it_rule.as_str()),
                (
                    1,
                    For::Tree("holder".into()),
                    "iterate) (first by age at 20261218T173500Z"
                )
            );
            assert_eq!(gate_at, 2);
            assert_eq!(gate_for, For::Tree("holder".into()));
            assert!(gate_rule.starts_with("gate"), "{gate_rule}");
        }
        drop(held_tree);
        assert!(queued_gate.take().is_none());
        let running = queued_iterate.take().unwrap();
        assert!(queued_gate.take().is_none());
        drop(running);
        assert!(queued_gate.take().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn gates_keep_arrival_order_within_one_repo_and_pass_ordinary_builds() {
        let places = Places::new(2);
        let ordinary = json!({"id":"ordinary", "repo":"b", "purpose":"ready", "issue":1});
        let ordinary = places.build(1, &ordinary).unwrap();
        let line: Vec<_> = (2..=25)
            .map(|n| places.build(n, &gate("a", n)).unwrap())
            .collect();
        let mut running = Vec::new();
        for (i, next) in line.iter().enumerate() {
            if running.len() == 2 {
                drop(running.remove(0));
            }
            assert!(ordinary.take().is_none());
            if let Some(later) = line.get(i + 1) {
                assert!(later.take().is_none());
            }
            running.push(next.take().unwrap());
        }
        drop(running);
        assert!(ordinary.take().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn equal_builds_start_by_the_time_asked_after_a_move() {
        let places = Places::new(1);
        let ask = |id: &str, purpose: &str, issue: u64, at: &str| {
            let about = json!({"request": {"env": {"about": {"issue": issue}}}});
            let r = json!({"id": id, "repo": "demo", "purpose": purpose, "issue": issue,
                "asked": about, "started_at": at});
            places.build(places.number(), &r).unwrap()
        };
        let now = crate::parse_stamp("20261218T100500Z").unwrap();
        for purpose in ["ready", "gate", "main"] {
            let later = ask("later", purpose, 1, "20261218T100100Z");
            let earlier = ask("earlier", purpose, 2, "20261218T100000Z");
            for (asker, expected) in [(&earlier, 1), (&later, 2)] {
                let (position, _, rule, _) = asker.position(&places.0.borrow(), now);
                assert_eq!(position, expected, "{purpose}");
                assert_eq!(rule.contains(", then time asked"), purpose == "gate");
            }
            assert!(later.take().is_none(), "{purpose}");
            drop(earlier.take().unwrap());
            drop(later.take().unwrap());
        }
        // The empty order keeps to arrival.
        let ranks = Order::read(&json!({"queue_order": {"a": []}}), "a").unwrap();
        places.configure(1, BTreeMap::new(), BTreeMap::new(), ranks);
        let later = ask("later", "ready", 1, "20261218T100100Z");
        let earlier = ask("earlier", "ready", 2, "20261218T100000Z");
        assert!(earlier.take().is_none());
        assert!(later.take().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_predecessors_gate_counts_until_its_place_returns() {
        let places = Places::new(2);
        let old = gate("a", 1);
        let old = places.beside_build(Some(tree(&old)), "1", &old);
        let a = places.build(places.number(), &gate("a", 2)).unwrap();
        let b = places.build(places.number(), &gate("b", 3)).unwrap();
        assert!(a.take().is_none());
        let b = b.take().unwrap();
        drop(old);
        assert!(a.take().is_some());
        drop(b);
    }
}

/// What a queued build waits for. Those that need only a place start first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum For {
    Slot,
    TestSlot,
    NamedSlot,
    Tree(String),
    Activation,
    Inputs,
    Resume,
}

/// Snapshot of the host's places, running gates, and asks waiting for a place alone
/// (`doc.builder.offer.<host>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OfferLine {
    pub places: u32,
    pub used: u32,
    pub running_gates: BTreeMap<String, u32>,
    pub waiting: Vec<hgl_ai_kit::fleet::Asked>,
    pub waiting_more: u32,
}

fn valid_offer_id(id: &str) -> bool {
    (1..=160).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn offer_class(rank: &Rank, is_gate: bool) -> hgl_ai_kit::fleet::Class {
    use hgl_ai_kit::fleet::Class;
    if rank::is_main(rank) {
        return Class::Other;
    }
    if is_gate {
        return Class::Gate;
    }
    match rank.class.as_str() {
        "gate" => Class::Gate,
        "ready" => Class::Ready,
        "iterate" => Class::Iterate,
        "artifact" | "release" => Class::Artifact,
        _ => Class::Other,
    }
}

/// Positive numbers identify task checkouts. Zero serializes one landed
/// unit while it borrows a checkout. None is a missing task identity.
pub(super) type Tree = Option<(String, u64)>;

#[derive(Default)]
struct Build {
    id: String,
    repo: String,
    test_repo: Option<String>,
    /// An implementor named its steps, so `author_step_slots` counts it too.
    named: bool,
}

impl Build {
    fn of(id: &str, r: &Value) -> Self {
        Self {
            id: id.into(),
            repo: r["repo"].as_str().unwrap_or_default().into(),
            test_repo: test_repo(r).map(str::to_owned),
            named: request::author_names_steps(&r["asked"]["request"]),
        }
    }
}

/// What a build asks for.
enum Ask {
    Build(Tree, Box<Build>, Option<Gate>),
    /// A build of this unit already starting or running on a peer.
    Peer(String),
    /// The end of a build that replaces an input. Like the next, nothing here gives it.
    Inputs,
    /// The end of a drain.
    Resume,
    /// A place alone.
    #[cfg(test)]
    Slot,
}

/// What the first build of a start waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum First {
    /// The checkouts have not been listed, and freed where their build has ended.
    List,
    /// The saved ends of tasks have not been carried out. A task that was opened again would
    /// otherwise get the place that its former end still removes.
    Landings,
    /// Nothing, any more.
    Over,
}

/// The places of the host, the checkouts in use and the builds that wait.
pub(super) struct Held {
    ranks: Order,
    clock: Option<Arc<dyn hgl_ai_kit::clock::Clock>>,
    /// Below 0 while the builders beside this one run more builds than there are places.
    free: isize,
    limit: isize,
    // Iterate counts are a subset of the host's places, including a draining predecessor.
    test_slots: BTreeMap<String, u32>,
    /// True once `configure` has applied rules (or last-good rules) at least once.
    test_slots_loaded: bool,
    testing: BTreeMap<String, u32>,
    /// Within those, for builds whose steps an implementor named. Without an entry: no limit.
    named_slots: BTreeMap<String, u32>,
    /// The places that the builds of this builder have.
    used: usize,
    /// By how many it is stopped: no build may start while any does. See [`Places::pause`].
    stopped: usize,
    /// No build may start any more. See [`Places::close`].
    closed: bool,
    /// No build may start yet. See [`Places::await_look`].
    first: First,
    /// By how many. A build of another builder can have freed its checkout, and is counted
    /// until it ends.
    trees: BTreeMap<Tree, Users>,
    /// A saved end can still remove these checkouts, even when no build holds them.
    retiring: BTreeSet<Tree>,
    /// A dropped async waiter does not end its blocking writer.
    /// True for a recovery, which another recovery can wait for.
    writers: BTreeMap<String, bool>,
    /// Those of them that no stop waits for. See [`Places::leave_writer`].
    left: BTreeSet<String>,
    /// The last number given to a build.
    last: u64,
    /// Last arrival before recipe refresh began.
    activating: Option<u64>,
    /// Who waits, by number, so in the order asked.
    line: BTreeMap<u64, (Rank, Ask)>,
    /// Place grants have their own numbers. A predecessor has no arrival in this line.
    last_grant: u64,
    /// Builds holding a place, including those finishing beside this builder.
    running: BTreeMap<u64, (Rank, Build)>,
    attached: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Users {
    // Includes blocking writers which outlive their place.
    counts: BTreeMap<String, usize>,
    offer: Option<Weak<Gate>>,
}

impl Users {
    fn accepts(&self, gate: &Option<Gate>) -> bool {
        self.offer
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|offered| Some(offered.as_ref()) == gate.as_ref())
    }
}

impl Held {
    /// The limit within the places that keeps `ask` from one.
    fn cap(&self, ask: &Ask) -> Option<For> {
        let Ask::Build(_, build, _) = ask else {
            return None;
        };
        let repo = build.test_repo.as_ref()?;
        if self.testing.get(repo).copied().unwrap_or(0)
            >= self.test_slots.get(repo).copied().unwrap_or(0)
        {
            return Some(For::TestSlot);
        }
        let most = self.named_slots.get(repo).filter(|_| build.named)?;
        let same = |b: &Build| b.named && b.test_repo.as_ref() == Some(repo);
        let running = self.running.values().filter(|(_, b)| same(b)).count();
        (running >= *most as usize).then_some(For::NamedSlot)
    }

    fn start(&mut self, rank: Rank, build: Build) -> u64 {
        if let Some(repo) = &build.test_repo {
            *self.testing.entry(repo.clone()).or_default() += 1;
        }
        self.last_grant += 1;
        self.running.insert(self.last_grant, (rank, build));
        self.last_grant
    }

    fn end(&mut self, grant: u64) {
        let (_, build) = self.running.remove(&grant).expect("build counted");
        if let Some(repo) = build.test_repo {
            let count = self.testing.get_mut(&repo).expect("test counted");
            *count -= 1;
            if *count == 0 {
                self.testing.remove(&repo);
            }
        }
    }

    fn is_gate(&self, rank: &Rank, build: &Build) -> bool {
        rank::is_gate(rank) || self.attached.contains_key(&build.id)
    }

    fn running_gates(&self) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        for (rank, build) in self.running.values() {
            if self.is_gate(rank, build) {
                *counts.entry(build.repo.as_str()).or_default() += 1;
            }
        }
        counts
    }

    fn asked(&self, entry: &(Rank, Ask), id: String) -> Asked {
        let (rank, ask) = entry;
        let (repo, joined) = match ask {
            Ask::Build(_, build, _) => (build.repo.as_str(), self.attached.contains_key(&build.id)),
            _ => ("", false),
        };
        rank::asked(id, rank, repo, joined)
    }

    fn running_asks(&self) -> Vec<Asked> {
        self.running
            .iter()
            .map(|(grant, (rank, build))| {
                rank::asked(
                    grant.to_string(),
                    rank,
                    &build.repo,
                    self.is_gate(rank, build),
                )
            })
            .collect()
    }

    fn place(&self, entry: &(Rank, Ask), running: &[Asked], now: Option<Time>) -> rank::Place {
        let (rank, ask) = entry;
        let (repo, joined) = match ask {
            Ask::Build(_, build, _) => (build.repo.as_str(), self.attached.contains_key(&build.id)),
            _ => ("", false),
        };
        self.ranks
            .place(String::new(), rank, repo, joined, running, now)
    }

    /// The builds that wait, in the order in which they start, with what each waits for.
    /// One whose checkout is in use cannot start, so it changes the order of no other.
    pub(super) fn order(&self, now: Option<Time>) -> Vec<(u64, For)> {
        // Recount on each grant. Stable sorting keeps arrival order on ties.
        let running = self.running_asks();
        let line = |keep: &dyn Fn(&Ask) -> bool| {
            let kept = self.line.iter().filter(|(_, (_, ask))| keep(ask));
            let mut kept: Vec<_> = kept.collect();
            kept.sort_by_cached_key(|(_, entry)| self.place(entry, &running, now));
            kept
        };
        let after_activation = |n: u64, ask: &Ask| {
            self.activating.is_some_and(|last| n > last) && matches!(ask, Ask::Build(..))
        };
        let can_start = |ask: &Ask| match ask {
            Ask::Build(tree, _, gate) => {
                self.cap(ask).is_none()
                    && !self.retiring.contains(tree)
                    && self.trees.get(tree).is_none_or(|users| users.accepts(gate))
            }
            Ask::Inputs | Ask::Resume | Ask::Peer(_) => false,
            #[cfg(test)]
            Ask::Slot => true,
        };
        let mut order = Vec::new();
        let mut taken = BTreeMap::new();
        for (n, (_, ask)) in line(&can_start) {
            if after_activation(*n, ask) {
                continue;
            }
            // A free checkout goes to the first request. A shared checkout
            // can serve every compatible reader in slot order.
            let first = match ask {
                Ask::Build(tree, build, ..) => {
                    let first = !taken.contains_key(tree);
                    taken.entry(tree).or_insert(&build.id);
                    first || self.trees.contains_key(tree)
                }
                _ => true,
            };
            if first {
                order.push((*n, For::Slot));
            }
        }
        let starts: BTreeSet<_> = order.iter().map(|(n, _)| *n).collect();
        // Preserve arrival order across blocked checkouts. Within one
        // checkout show the order that would apply if it were free.
        let mut waits = Vec::new();
        let mut deferred = Vec::new();
        let mut same: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (n, entry) in &self.line {
            let ask = &entry.1;
            if let Ask::Peer(id) = ask {
                deferred.push((*n, For::Tree(id.clone())));
            } else if after_activation(*n, ask) {
                deferred.push((*n, For::Activation));
            } else if let Some(cap) = self.cap(ask) {
                deferred.push((*n, cap));
            } else if let Ask::Build(tree, ..) = ask
                && !starts.contains(n)
            {
                waits.push(tree);
                same.entry(tree)
                    .or_default()
                    .push((*n, self.place(entry, &[], now)));
            }
        }
        let mut same: BTreeMap<_, _> = same
            .into_iter()
            .map(|(tree, mut line)| {
                line.sort_by(|a, b| a.1.cmp(&b.1));
                (tree, line.into_iter())
            })
            .collect();
        for tree in waits {
            let next = same.get_mut(tree).and_then(|line| line.next());
            let blocker = self
                .trees
                .get(tree)
                .and_then(|u| u.counts.keys().next())
                .or_else(|| taken.get(tree).copied())
                .cloned()
                .unwrap_or_default();
            order.extend(next.map(|(n, _)| (n, For::Tree(blocker))));
        }
        order.extend(deferred);
        let inputs = line(&|ask| matches!(ask, Ask::Inputs));
        order.extend(inputs.into_iter().map(|(n, _)| (*n, For::Inputs)));
        let drained = line(&|ask| matches!(ask, Ask::Resume));
        order.extend(drained.into_iter().map(|(n, _)| (*n, For::Resume)));
        order
    }
}

/// Gives a build its checkout and its place on the host together, so that no build that
/// waits for one keeps the other from a gate.
#[derive(Clone)]
pub(super) struct Places(Arc<watch::Sender<Held>>);

/// A place on the host, or a checkout, until this is dropped.
pub(super) struct Hold {
    places: Places,
    what: What,
}

enum What {
    Activation,
    Place(Option<u64>),
    Writer(String, Option<Tree>),
    Tree(Tree, String, bool),
    /// The place of a build that another builder of this host runs, and its checkout.
    Beside(Option<Tree>, String, u64),
}

impl Held {
    fn enter(&mut self, tree: &Tree, id: &str) {
        let users = self.trees.entry(tree.clone()).or_default();
        *users.counts.entry(id.into()).or_default() += 1;
    }

    fn leave(&mut self, tree: &Tree, id: &str) {
        let users = self.trees.get_mut(tree).expect("checkout held");
        let count = users.counts.get_mut(id).expect("build counted");
        *count -= 1;
        if *count == 0 {
            users.counts.remove(id);
        }
        if users.counts.is_empty() {
            self.trees.remove(tree);
        }
    }
}

impl Hold {
    pub(super) fn reader(&self) -> bool {
        matches!(self.what, What::Tree(_, _, true))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.places.0.send_modify(|held| match &self.what {
            What::Activation => held.activating = None,
            What::Writer(id, tree) => {
                held.writers.remove(id);
                held.left.remove(id);
                if let Some(tree) = tree {
                    held.leave(tree, id);
                }
            }
            What::Tree(tree, id, _) => held.leave(tree, id),
            What::Place(grant) => {
                if let Some(grant) = grant {
                    held.end(*grant);
                }
                held.free += 1;
                held.used -= 1;
            }
            What::Beside(tree, id, grant) => {
                held.end(*grant);
                held.free += 1;
                if let Some(tree) = tree {
                    held.leave(tree, id);
                }
            }
        });
    }
}

/// No build starts until this is dropped.
pub(super) struct Stopped(Places);

impl Stopped {
    /// Replacing shared roots must also wait for writers whose slots expired.
    pub(super) async fn idle(&self) {
        let mut changes = self.0.0.subscribe();
        let idle = changes
            .wait_for(|held| held.used == 0 && held.writers.is_empty())
            .await
            .map(drop);
        idle.expect("the sender lives in self");
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.0.send_modify(|held| held.stopped -= 1);
    }
}

/// One build in the line. It leaves when this is dropped.
struct Asker<'a> {
    places: &'a Places,
    asked: u64,
}

impl Drop for Asker<'_> {
    fn drop(&mut self) {
        self.places
            .0
            .send_if_modified(|held| held.line.remove(&self.asked).is_some());
    }
}

impl Asker<'_> {
    /// Its place in the line, and what it waits for.
    fn position(&self, held: &Held, now: Time) -> (usize, For, String, Option<Time>) {
        let order = held.order(Some(now));
        let at = order.iter().position(|(asked, _)| *asked == self.asked);
        let at = at.expect("it waits");
        let (rule, deadline) = held.rule(self.asked, now);
        (at + 1, order[at].1.clone(), rule, deadline)
    }

    /// The build that ended last of those with its checkout, and when, if each of them has
    /// `ended` and none lends it. A unit turn has no fixed physical checkout.
    fn left_by(&self, held: &Held, ended: impl Fn(&str) -> Option<Time>) -> Option<(Time, String)> {
        let (_, Ask::Build(tree, _, gate)) = held.line.get(&self.asked)? else {
            return None;
        };
        if tree.as_ref()?.1 == 0 {
            return None;
        }
        let users = held.trees.get(tree).filter(|users| !users.accepts(gate))?;
        let mut last = None;
        for id in users.counts.keys() {
            last = last.max(Some((ended(id)?, id.clone())));
        }
        last
    }

    /// Take what it asks for, if it is the next to start.
    fn take(&self) -> Option<(Option<Hold>, Hold)> {
        let mut got = None;
        let mut grant = None;
        let took = self.places.0.send_if_modified(|held| {
            let own = (self.asked, For::Slot);
            if held.free <= 0
                || held.stopped > 0
                || held.closed
                || held.first != First::Over
                || held.order(held.clock.as_ref().map(|c| c.now())).first() != Some(&own)
            {
                return false;
            }
            held.free -= 1;
            held.used += 1;
            let (rank, ask) = held.line.remove(&self.asked).expect("next in line");
            if let Ask::Build(tree, build, _) = ask {
                let reader = held.trees.contains_key(&tree);
                held.enter(&tree, &build.id);
                got = Some(What::Tree(tree, build.id.clone(), reader));
                grant = Some(held.start(rank, *build));
            }
            true
        });
        let hold = |what| Hold {
            places: self.places.clone(),
            what,
        };
        took.then(|| (got.map(hold), hold(What::Place(grant))))
    }

    /// Wait for what it asks for.
    async fn taken(&self, cancel: &Cancel) -> Result<(Option<Hold>, Hold)> {
        let mut changes = self.places.0.subscribe();
        let mut ended = pin!(cancelled(cancel));
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            drop(changes.borrow_and_update());
            if let Some(got) = self.take() {
                return Ok(got);
            }
            tokio::select! {
                biased;
                () = &mut ended => bail!("ended"),
                changed = changes.changed() => changed?,
            }
        }
    }
}

/// The identity includes the lane. Count gate followers here so that
/// cancellation restores ordinary priority only when the last one leaves.
pub(super) struct Attachment<'a> {
    worker: &'a Worker,
    id: String,
}

impl Worker {
    pub(super) fn attach_gate(&self, id: &str) -> Attachment<'_> {
        self.slots.0.send_modify(|held| {
            let n = held.attached.entry(id.into()).or_default();
            *n += 1;
            if *n == 1
                && let Some(pool) = self.lane.pool()
            {
                pool.gate_attached(id, true);
            }
        });
        Attachment {
            worker: self,
            id: id.into(),
        }
    }
}

impl Drop for Attachment<'_> {
    fn drop(&mut self) {
        self.worker.slots.0.send_modify(|held| {
            let n = held.attached.get_mut(&self.id).expect("counted follower");
            *n -= 1;
            if *n == 0 {
                held.attached.remove(&self.id);
                if let Some(pool) = self.worker.lane.pool() {
                    pool.gate_attached(&self.id, false);
                }
            }
        });
    }
}

impl Places {
    pub(super) fn new(free: usize) -> Self {
        Self(Arc::new(watch::Sender::new(Held {
            ranks: Order::default(),
            clock: None,
            free: free.try_into().unwrap_or(isize::MAX),
            limit: free.try_into().unwrap_or(isize::MAX),
            used: 0,
            test_slots: Default::default(),
            test_slots_loaded: false,
            testing: Default::default(),
            named_slots: Default::default(),
            stopped: 0,
            closed: false,
            first: First::Over,
            trees: Default::default(),
            retiring: Default::default(),
            writers: Default::default(),
            left: Default::default(),
            last: 0,
            activating: None,
            line: Default::default(),
            last_grant: 0,
            running: Default::default(),
            attached: Default::default(),
        })))
    }

    #[cfg(test)]
    pub(super) fn resize(&self, slots: u32, tests: BTreeMap<String, u32>) {
        self.configure(slots, tests, BTreeMap::new(), Order::default());
    }

    pub(super) fn configure(
        &self,
        slots: u32,
        tests: BTreeMap<String, u32>,
        named: BTreeMap<String, u32>,
        ranks: Order,
    ) {
        self.0.send_if_modified(|held| {
            let limit = slots as isize;
            if held.test_slots_loaded
                && limit == held.limit
                && tests == held.test_slots
                && named == held.named_slots
                && held.ranks == ranks
            {
                return false;
            }
            held.test_slots_loaded = true;
            held.ranks = ranks;
            held.test_slots = tests;
            held.named_slots = named;
            held.free += limit - held.limit;
            held.limit = limit;
            true
        });
    }

    /// How many TEST builds of `repo` may run at a time, by the figures in force.
    pub(super) fn test_slots(&self, repo: &str) -> u32 {
        self.0.borrow().test_slots.get(repo).copied().unwrap_or(0)
    }

    /// What `builder.test_slots.<host>.<repo>` is in force, distinguishing an unloaded
    /// startup state from a confirmed missing key or count.
    pub(super) fn test_slot_setting(&self, repo: &str) -> TestSlotSetting {
        let held = self.0.borrow();
        if !held.test_slots_loaded {
            return TestSlotSetting::Unknown;
        }
        match held.test_slots.get(repo).copied() {
            Some(n) => TestSlotSetting::Count(n),
            None => TestSlotSetting::Missing,
        }
    }

    /// How many of them may have steps that an implementor named. `None`: no limit of its own.
    pub(super) fn named_slots(&self, repo: &str) -> Option<u32> {
        self.0.borrow().named_slots.get(repo).copied()
    }

    pub(super) fn counts(&self) -> (u32, usize, usize) {
        let held = self.0.borrow();
        (
            held.limit as u32,
            (held.limit - held.free) as usize,
            held.line.len(),
        )
    }

    /// Snapshot of places, running gates and asks waiting for a place alone,
    /// ordered first to start first (`offer.v1`).
    pub(super) fn offer_line(&self, now: Time, max_waiting: usize) -> OfferLine {
        let held = self.0.borrow();
        let places = u32::try_from(held.limit).unwrap_or(0);
        let used = u32::try_from(held.limit - held.free).unwrap_or(0);
        let running_gates = held
            .running_gates()
            .into_iter()
            .filter(|(repo, count)| !repo.is_empty() && *count > 0)
            .map(|(repo, count)| (repo.to_owned(), u32::try_from(count).unwrap_or(u32::MAX)))
            .collect();
        let mut waiting = Vec::new();
        let mut waiting_more = 0u32;
        for (n, what) in held.order(Some(now)) {
            if what != For::Slot {
                continue;
            }
            let Some((rank, ask)) = held.line.get(&n) else {
                continue;
            };
            if waiting.len() >= max_waiting {
                waiting_more = waiting_more.saturating_add(1);
                continue;
            }
            if let Ask::Build(_, build, _) = ask
                && valid_offer_id(&build.id)
            {
                let class = offer_class(rank, held.is_gate(rank, build));
                let priority = rank.priority && !rank::is_main(rank);
                let repo = (!build.repo.is_empty() && hgl_ai_kit::hub::is_repo(&build.repo))
                    .then(|| build.repo.clone());
                let asked_at = rank.asked.unwrap_or(now);
                waiting.push(hgl_ai_kit::fleet::Asked {
                    id: build.id.clone(),
                    class: hgl_ai_kit::contract::Open::Known(class),
                    priority,
                    repo,
                    asked_at,
                });
            } else {
                waiting_more = waiting_more.saturating_add(1);
            }
        }
        OfferLine {
            places,
            used,
            running_gates,
            waiting,
            waiting_more,
        }
    }

    pub(super) fn changes(&self) -> watch::Receiver<Held> {
        self.0.subscribe()
    }

    pub(super) fn limit(&self) -> u32 {
        self.0.borrow().limit as u32
    }

    /// The number of a build that is asked now. It keeps it however often it waits.
    pub(super) fn number(&self) -> u64 {
        let mut number = 0;
        self.0.send_if_modified(|held| {
            held.last += 1;
            number = held.last;
            false
        });
        number
    }

    /// Count a build that another builder of this host runs, whose checkout is `tree` if that
    /// is known. It has its place already, so this waits for none.
    #[cfg(test)]
    pub(super) fn beside(&self, tree: Option<Tree>) -> Hold {
        self.beside_build(tree, "", &Value::Null)
    }

    pub(super) fn beside_build(&self, tree: Option<Tree>, id: &str, r: &Value) -> Hold {
        let mut grant = 0;
        self.0.send_modify(|held| {
            held.free -= 1;
            grant = held.start(rank::of_record(r), Build::of(id, r));
            if let Some(tree) = &tree {
                held.enter(tree, id);
            }
        });
        Hold {
            places: self.clone(),
            what: What::Beside(tree, id.into(), grant),
        }
    }

    /// Start no build from now on. Those that have a place go on.
    pub(super) fn pause(&self) -> Stopped {
        self.0.send_modify(|held| held.stopped += 1);
        Stopped(self.clone())
    }

    /// Start no build until [`Places::looked`]: ended builds may still have checkouts. Unlike
    /// [`Places::pause`] this lets those be freed.
    pub(super) fn await_look(&self) {
        self.0.send_modify(|held| held.first = First::List);
    }

    /// The checkouts are listed, so places can be removed.
    pub(super) fn listed(&self) {
        self.0.send_modify(|held| held.first = First::Landings);
    }

    pub(super) fn pending_removals(&self) -> Vec<(String, u64)> {
        self.0.borrow().retiring.iter().flatten().cloned().collect()
    }

    /// A cleanup retry takes no slot. Check it in the same step that grants a checkout.
    pub(super) fn retiring(&self, repo: &str, issue: u64, pending: bool) {
        let tree = Some((repo.to_owned(), issue));
        self.0.send_if_modified(|held| {
            if pending {
                held.retiring.insert(tree)
            } else {
                held.retiring.remove(&tree)
            }
        });
    }

    /// The first look at the checkouts and the landings is over.
    pub(super) fn looked(&self) {
        self.0.send_if_modified(|held| {
            std::mem::replace(&mut held.first, First::Over) != First::Over
        });
    }

    /// Whether the first list is still to come.
    pub(super) fn awaits_list(&self) -> bool {
        self.0.borrow().first == First::List
    }

    /// Whether the first look is not over.
    pub(super) fn awaits_look(&self) -> bool {
        self.0.borrow().first != First::Over
    }

    /// Wait for [`Places::looked`].
    #[cfg(test)]
    pub(super) async fn first_look(&self) {
        let mut changes = self.0.subscribe();
        let looked = changes
            .wait_for(|held| held.first == First::Over)
            .await
            .map(drop);
        looked.expect("the sender lives in self");
    }

    /// Start no build any more: what others hold is no longer known.
    pub(super) fn close(&self) {
        self.0.send_modify(|held| held.closed = true);
    }

    fn is_closed(&self) -> bool {
        self.0.borrow().closed
    }

    /// Wait for [`Places::close`].
    pub(super) async fn closed(&self) {
        let mut changes = self.0.subscribe();
        let closed = changes.wait_for(|held| held.closed).await.map(drop);
        closed.expect("the sender lives in self");
    }

    /// Wait until a build is in the line.
    #[cfg(test)]
    pub(super) async fn asked(&self) {
        let mut changes = self.0.subscribe();
        let asked = changes.wait_for(|held| !held.line.is_empty()).await;
        asked.map(drop).expect("the sender lives in self");
    }

    /// Wait until no build may start for now.
    #[cfg(test)]
    pub(super) async fn paused(&self) {
        let mut changes = self.0.subscribe();
        let paused = changes.wait_for(|held| held.stopped > 0).await.map(drop);
        paused.expect("the sender lives in self");
    }

    fn ask(&self, asked: u64, rank: Rank, ask: Ask) -> Asker<'_> {
        self.0.send_modify(|held| {
            held.line.insert(asked, (rank, ask));
        });
        Asker {
            places: self,
            asked,
        }
    }

    /// Wait for the checkout and a place, as the build with number `asked`.
    #[cfg(test)]
    pub(super) async fn both(
        &self,
        asked: u64,
        rank: Rank,
        tree: Tree,
        cancel: &Cancel,
    ) -> Result<(Option<Hold>, Hold)> {
        let build = Build {
            id: String::new(),
            repo: tree
                .as_ref()
                .map(|(repo, _)| repo.clone())
                .unwrap_or_default(),
            ..Build::default()
        };
        self.ask(asked, rank, Ask::Build(tree, Box::new(build), None))
            .taken(cancel)
            .await
    }

    fn build(&self, asked: u64, r: &Value) -> Result<Asker<'_>> {
        Ok(self.ask(
            asked,
            rank::of_record(r),
            Ask::Build(
                tree(r),
                Box::new(Build::of(field(r, "id")?, r)),
                Gate::of(r),
            ),
        ))
    }

    /// Wait for the checkout and a place for `r`, which has no record on the hub.
    pub(super) async fn for_build(
        &self,
        r: &Value,
        cancel: &Cancel,
    ) -> Result<(Option<Hold>, Hold)> {
        self.build(self.number(), r)?.taken(cancel).await
    }

    pub(super) fn share(&self, r: &Value, offer: Weak<Gate>) {
        self.0.send_modify(|held| {
            held.trees
                .get_mut(&tree(r))
                .expect("gate has its checkout")
                .offer = Some(offer);
        });
    }

    /// Wake whoever shows the line or waits in it.
    pub(super) fn look_again(&self) {
        self.0.send_modify(|_| {});
    }

    /// Hold the checkout independently of the slot until synchronous work has returned.
    /// Recovery by ID alone also excludes a concurrent release of that build.
    pub(super) fn writer(&self, id: &str, tree: Option<Tree>) -> Option<Hold> {
        self.writer_if(id, tree, || true)
    }

    fn writer_if(
        &self,
        id: &str,
        tree: Option<Tree>,
        needed: impl FnOnce() -> bool,
    ) -> Option<Hold> {
        let took = self.0.send_if_modified(|held| {
            if !needed() {
                return false;
            }
            // After the last slot returns, idle() and root replacement
            // must see the same writer set until the pause is lifted.
            if (held.stopped > 0 && held.used == 0) || held.writers.contains_key(id) {
                return false;
            }
            held.writers.insert(id.to_owned(), tree.is_none());
            if let Some(tree) = &tree {
                held.enter(tree, id);
            }
            true
        });
        took.then(|| Hold {
            places: self.clone(),
            what: What::Writer(id.into(), tree),
        })
    }

    /// Sweeps never wait on a running build. Concurrent releases of a kept
    /// checkout must, however, finish before preparation can use it again.
    pub(super) async fn releasing(&self, id: &str) -> Option<Hold> {
        self.releasing_if(id, || true).await
    }

    /// Recheck the sweep's snapshot on every attempt, under the same lock
    /// that excludes writers while without_writer retires the build.
    pub(super) async fn releasing_if(&self, id: &str, needed: impl Fn() -> bool) -> Option<Hold> {
        let mut changed = self.0.subscribe();
        loop {
            drop(changed.borrow_and_update());
            let mut stale = false;
            let writer = self.writer_if(id, None, || {
                stale = !needed();
                !stale
            });
            if writer.is_some() || stale || self.build_writing(id) {
                return writer;
            }
            deadline::waiting(changed.changed())
                .await
                .expect("places alive");
        }
    }

    /// The build's own writer, as opposed to a recovery sweep.
    pub(super) fn build_writing(&self, id: &str) -> bool {
        self.0.borrow().writers.get(id) == Some(&false)
    }

    /// Whether anything still writes in the checkout of the build `id`.
    pub(super) fn writing(&self, id: &str) -> bool {
        self.0.borrow().writers.contains_key(id)
    }

    /// Exclude a new recovery writer until the build's live file is released.
    pub(super) fn without_writer(&self, id: &str, release: impl FnOnce()) -> bool {
        let held = self.0.borrow();
        if held.writers.contains_key(id) {
            return false;
        }
        release();
        true
    }

    /// A stop has given up the writer of the build `id`, if there is one. It keeps its
    /// hold and the build's file until it returns or the process is gone.
    pub(super) fn leave_writer(&self, id: &str) {
        self.0.send_if_modified(|held| {
            held.writers.contains_key(id) && held.left.insert(id.to_owned())
        });
    }

    /// Wait for each writer but those that were left, and say whether there are such.
    pub(super) async fn written(&self) -> bool {
        let mut changed = self.0.subscribe();
        let written = changed
            .wait_for(|held| held.writers.keys().all(|id| held.left.contains(id)))
            .await
            .expect("places alive");
        !written.writers.is_empty()
    }

    /// Wait until no recovery sweep works on a checkout, but for one that was left.
    pub(super) async fn swept(&self) {
        let mut changed = self.0.subscribe();
        let swept = changed.wait_for(|held| {
            let mut writers = held.writers.iter();
            !writers.any(|(id, sweep)| *sweep && !held.left.contains(id))
        });
        swept.await.map(drop).expect("places alive");
    }

    pub(super) async fn writer_done(&self, id: &str) {
        let mut changed = self.0.subscribe();
        changed
            .wait_for(|held| !held.writers.contains_key(id))
            .await
            .expect("places alive");
    }

    /// Only activations use main now. The refresh owns this guard even
    /// when its async caller has gone away. No execution slot is needed.
    pub(super) fn try_activation(&self) -> Option<Hold> {
        let free = self.0.send_if_modified(|held| {
            if held.activating.is_some() {
                return false;
            }
            held.activating = Some(held.last);
            true
        });
        free.then(|| Hold {
            places: self.clone(),
            what: What::Activation,
        })
    }

    #[cfg(test)]
    pub(super) async fn acquire(&self) -> Result<Hold> {
        let asker = self.ask(self.number(), rank::of("main"), Ask::Slot);
        Ok(asker.taken(&Cancel::default()).await?.1)
    }

    #[cfg(test)]
    pub(super) fn available_permits(&self) -> usize {
        self.0.borrow().free.try_into().unwrap_or(0)
    }
}

/// The checkout that a build takes.
pub(super) fn tree(r: &Value) -> Tree {
    let repo = r["repo"].as_str().unwrap_or_default();
    if crate::lane::pooled(r) {
        let unit = r["unit"].as_str().unwrap_or_default();
        return Some((format!("{repo}={unit}"), 0));
    }
    task_issue(r).map(|n| (repo.into(), n))
}

/// Prefix for a build reason caused by a missing or zero slot rule rather than a queue wait.
pub(crate) const SETTINGS_FAULT: &str = "settings fault: ";

/// Local `builder.test_slots.<host>.<repo>` state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TestSlotSetting {
    /// Rules have not been loaded yet (e.g. a transient hub outage at startup).
    Unknown,
    /// Rules are loaded and do not name `builder.test_slots.<host>.<repo>`.
    Missing,
    /// Rules are loaded and set `builder.test_slots.<host>.<repo>` to this count.
    Count(u32),
}

pub(crate) fn test_repo(r: &Value) -> Option<&str> {
    let env = &r["asked"]["request"]["env"];
    (r["purpose"] == "iterate"
        && !request::debugger(
            env["sender"].as_str().unwrap_or_default(),
            env["role"].as_str(),
        ))
    .then(|| r["repo"].as_str().unwrap_or_default())
}

/// Why a TEST build of `repo` cannot run on `host`, where `builder.test_slots.<host>.<repo>`
/// is `configured`. `None` when at least one TEST slot is configured.
pub(crate) fn no_test_slot(host: &str, repo: &str, configured: Option<u32>) -> Option<String> {
    match configured {
        Some(1..) => None,
        Some(0) => Some(format!(
            "{SETTINGS_FAULT}no TEST slot on {host} for {repo}: \
             builder.test_slots.{host}.{repo} is 0"
        )),
        None => Some(format!(
            "{SETTINGS_FAULT}no TEST slot on {host} for {repo}: \
             builder.test_slots.{host}.{repo} is not set in the rules"
        )),
    }
}

impl Worker {
    /// Why this host cannot start the TEST build `r` under its rules in force.
    /// Returns `None` while rules have not yet loaded at startup.
    pub(super) fn no_test_slot_here(&self, r: &Value) -> Option<String> {
        let repo = test_repo(r)?;
        match self.slots.test_slot_setting(repo) {
            TestSlotSetting::Unknown => None,
            TestSlotSetting::Missing => no_test_slot(&self.lane.cfg.host, repo, None),
            TestSlotSetting::Count(n) => no_test_slot(&self.lane.cfg.host, repo, Some(n)),
        }
    }

    fn wait_reason(&self, what: For, r: &Value, input: &str) -> String {
        let host = self.lane.cfg.host.clone();
        let tree = tree(r);
        let in_tree = match &tree {
            Some((unit, 0)) => unit.clone(),
            Some((repo, n)) => format!("{repo}#{n}"),
            None => "main".into(),
        };
        // `input` is the build that replaces an input, if it waits for that.
        match (what, self.slots.limit()) {
            (For::Activation, _) => format!("waits for recipe activation on {host}"),
            (For::TestSlot, _) => {
                let repo = r["repo"].as_str().unwrap_or_default();
                match self.slots.test_slot_setting(repo) {
                    TestSlotSetting::Unknown => format!("waits for rules to load on {host}"),
                    TestSlotSetting::Missing => no_test_slot(&host, repo, None).unwrap(),
                    TestSlotSetting::Count(0) => no_test_slot(&host, repo, Some(0)).unwrap(),
                    TestSlotSetting::Count(_) => {
                        format!("waits for a TEST slot (builder.test_slots.{host}.{repo})")
                    }
                }
            }
            (For::NamedSlot, _) => format!(
                "waits for a slot for steps that an author names \
                 (builder.author_step_slots.{host}.{})",
                r["repo"].as_str().unwrap_or_default()
            ),
            (For::Resume, _) => format!(
                "waits until {host} starts builds again: it is drained, and \
                 `hgl-ai build override resume {host} --reason TEXT` ends that"
            ),
            (For::Inputs, _) => format!(
                "waits for build {input}, which replaces one of its inputs: \
                 `hgl-ai build list` shows it"
            ),
            (For::Tree(id), _) if id.is_empty() => format!("waits for the checkout of {in_tree}"),
            (For::Tree(id), _) if crate::lane::pooled(r) => {
                format!("waits for build {id} of the same unit")
            }
            (For::Tree(id), _) => format!("waits for the checkout of {id}"),
            (For::Slot, _) if self.slots.awaits_look() => {
                format!("waits until {host} has looked at its checkouts")
            }
            (For::Slot, 1) => {
                format!("waits for its turn on {host}, which runs one build at a time")
            }
            (For::Slot, n) => {
                format!("waits for one of the {n} places on {host}: other builds have them")
            }
        }
    }

    /// Wait until the checkout has been left unfree for the build limit by builds that have
    /// ended. Their writer may never end, and the queue has no limit of its own: a gate
    /// would hold the landing line for good, and nobody would be told.
    async fn never_freed(&self, h: &dyn Hub, asker: &Asker<'_>) -> anyhow::Error {
        let mut line = self.slots.changes();
        // A builder beside this one can hold it too.
        let (mut kept, mut beside) = (self.kept.added(), self.beside.ended());
        let (start, budget) = watch::channel(None);
        let mut limit = pin!(self.limit(h, budget));
        let mut holder = String::new();
        loop {
            let left = {
                let beside = beside.borrow_and_update();
                asker.left_by(&line.borrow_and_update(), |id| {
                    self.kept.since(id).or_else(|| beside.get(id).copied())
                })
            };
            start.send_replace(left.map(|(at, id)| {
                holder = id;
                deadline::Budget::from(at)
            }));
            tokio::select! {
                biased;
                _ = line.changed() => {}
                _ = kept.changed() => {}
                _ = beside.changed() => {}
                after = &mut limit => {
                    return anyhow::anyhow!(
                        "builder host fault: the checkout of {holder} is not free {}s after that \
                         build ended: a command may still write there",
                        after.as_secs()
                    );
                }
            }
        }
    }

    /// A promoted follower competes for the same checkout and slot again.
    pub(super) async fn wait_for_build(
        &self,
        h: &dyn Hub,
        row: &mut Row<'_>,
        asked: u64,
        cancel: &Cancel,
        stop: impl Future<Output = ()>,
        peer_turn: Option<Hold>,
    ) -> Result<Option<(Option<Hold>, Hold)>> {
        let label = pin!(maybe_done(self.label(h, &row.doc.value)));
        self.wait_labelled(h, row, asked, cancel, stop, peer_turn, label)
            .await
    }

    /// Whether the build's task has priority now.
    fn label<'a>(&self, h: &'a dyn Hub, r: &Value) -> impl Future<Output = bool> + use<'a> {
        let issue = r["asked"]["request"]["env"]["about"]["issue"]
            .as_u64()
            .or_else(|| r["issue"].as_u64())
            .or_else(|| r["landing"].as_u64())
            .filter(|n| *n > 0);
        let repo = r["repo"].as_str().unwrap_or_default().to_owned();
        async move { policy::priority(h, &repo, issue).await }
    }

    /// [`Self::wait_for_build`] with the `label` of its task, whose read may have begun.
    #[allow(clippy::too_many_arguments)]
    async fn wait_labelled(
        &self,
        h: &dyn Hub,
        row: &mut Row<'_>,
        asked: u64,
        cancel: &Cancel,
        stop: impl Future<Output = ()>,
        peer_turn: Option<Hold>,
        mut label: Pin<&mut MaybeDone<impl Future<Output = bool>>>,
    ) -> Result<Option<(Option<Hold>, Hold)>> {
        // What an earlier wait read of the priority counts no more.
        let mut rank = rank::of_record(&row.doc.value);
        rank.priority = false;
        row.granted = None;
        row.doc.value["rank"] = json!(rank);
        self.slots.0.send_if_modified(|held| {
            held.clock.get_or_insert_with(|| h.clock());
            false
        });
        if let Some(pool) = self.lane.pool() {
            pool.set_wall(|| h.clock());
        }
        let asker = self.slots.build(asked, &row.doc.value)?;
        // Rejoin at the original number before releasing the unit. Even a
        // concurrently polled retry now sees this build ahead of it.
        drop(peer_turn);
        let read = async {
            label.as_mut().await;
            if label
                .as_mut()
                .output_mut()
                .is_some_and(|priority| *priority)
            {
                self.slots.0.send_modify(|held| {
                    if let Some((rank, _)) = held.line.get_mut(&asked) {
                        rank.priority = true;
                    }
                });
            }
            std::future::pending::<()>().await
        };
        let taken = async {
            tokio::select! {
                biased;
                () = read => unreachable!(),
                taken = asker.taken(cancel) => taken.map(Some),
                () = stop => Ok(None),
                error = self.never_freed(h, &asker) => Err(error),
            }
        };
        let taken = self.wait_for(h, row, &asker, "", taken).await?;
        // The steps of the build have the rank with which it got its place.
        rank.priority = label.output_mut().is_some_and(|priority| *priority);
        row.doc.value["rank"] = json!(rank);
        row.granted = Some(rank);
        Ok(taken)
    }

    /// Wait for `end`, and meanwhile state in the build record what the build waits for
    /// and its place in the line. A build that need not wait writes nothing.
    async fn wait_for<T>(
        &self,
        h: &dyn Hub,
        row: &mut Row<'_>,
        asker: &Asker<'_>,
        input: &str,
        end: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut end = pin!(end);
        tokio::select! {
            biased;
            got = &mut end => return got,
            () = std::future::ready(()) => {}
        }
        let clock = h.clock();
        let mut line = self.slots.0.subscribe();
        loop {
            let (position, what, rule, deadline) =
                asker.position(&line.borrow_and_update(), clock.now());
            let rank = json!(line.borrow().line[&asker.asked].0);
            let aged = async {
                if let Some(at) = deadline {
                    clock.until(at).await;
                } else {
                    std::future::pending().await
                }
            };
            let stated = {
                let mut write = pin!(self.state(h, row, |r| {
                    r["queue_position"] = position.into();
                    r["rank"] = rank;
                    let ranked = matches!(what, For::Slot | For::Tree(_));
                    let mut reason = self.wait_reason(what, r, input);
                    if ranked && !rule.is_empty() {
                        reason.push_str(&format!(" (queue order: {rule})"));
                    }
                    r["reason"] = reason.into();
                }));
                // The hub may never answer the write, which must not hold up the end.
                tokio::select! {
                    biased;
                    stated = &mut write => stated,
                    got = &mut end => {
                        // A build that goes on writes the record next: a write that still
                        // comes after its look at the revision would end it. So give this
                        // one a while. If it was dropped, `row` is read again.
                        if got.is_ok() {
                            let waits = &self.lane.cfg.waits;
                            tokio::select! {
                                biased;
                                _ = &mut write => {}
                                () = waits.pause(clock.as_ref(), |w| w.owner_retry) => {}
                            }
                        }
                        return got;
                    }
                }
            };
            tokio::select! {
                biased;
                got = &mut end => return got,
                changed = line.changed() => changed?,
                () = aged => self.slots.0.send_modify(|_| {}),
                () = self.lane.cfg.waits.pause(clock.as_ref(), |w| w.owner_retry), if !stated => {}
            }
        }
    }

    /// Start no queued build from now on. Those that run go on, and requests are answered
    /// until the service has stopped.
    pub(crate) fn close(&self) {
        self.closing.cancel();
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.is_cancelled()
    }

    pub(crate) async fn closed(&self) {
        cancelled(&self.closing).await;
    }

    /// Whether no queued build starts here any more: this builder stops, or what others
    /// hold is no longer known and it is about to.
    pub(super) fn starts_none(&self) -> bool {
        self.is_closing() || self.slots.is_closed()
    }

    /// Wait for [`Worker::starts_none`].
    pub(super) async fn none_starts(&self) {
        tokio::select! {
            () = self.closed() => {}
            () = self.slots.closed() => {}
        }
    }

    /// End the builds that run as not run.
    pub(crate) fn end_running(&self) {
        self.close();
        self.ending.cancel();
    }

    /// The last wait before the exit. `true`: a writer that may never end is left.
    pub(crate) async fn leaves_writers(&self) -> bool {
        self.slots.written().await
    }

    pub(crate) async fn ended_running(&self) {
        cancelled(&self.ending).await;
    }

    pub fn quiesce(&self) {
        self.close();
        self.shutdown.cancel();
    }

    #[cfg(test)]
    pub(super) async fn claim(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
    ) -> Result<Option<(Option<Hold>, Hold)>> {
        self.claim_as(h, d, cancel, self.slots.number()).await
    }
    /// End the build of an author that has waited for a place too long. `false`: it has not.
    pub(super) async fn end_without_place(&self, h: &dyn Hub, row: &mut Row<'_>) -> Result<bool> {
        let Some(waited) = self.waited_out(h, &row.doc.value) else {
            return Ok(false);
        };
        self.settle(h, row).await?;
        let r = &mut row.doc.value;
        waits_no_more(r);
        let reason = authors::no_place(&self.lane.cfg.host, waited);
        authors::answer(h, r, &reason);
        self.conclude(h, row.doc.clone(), Some(&reason)).await?;
        Ok(true)
    }

    /// End a queued TEST build when this host's rules give it 0 TEST slots or do not name the
    /// key (`builder.test_slots.<host>.<repo>`). `false`: it needs none, or the host has one.
    pub(super) async fn end_without_test_slot(
        &self,
        h: &dyn Hub,
        row: &mut Row<'_>,
    ) -> Result<bool> {
        let Some(reason) = self.no_test_slot_here(&row.doc.value) else {
            return Ok(false);
        };
        self.settle(h, row).await?;
        let r = &mut row.doc.value;
        waits_no_more(r);
        not_run(h, r, &reason, None);
        if authors::answerable(r) {
            r["note_owed"] = true.into();
        }
        self.conclude(h, row.doc.clone(), Some(&reason)).await?;
        Ok(true)
    }

    /// Wait until this host's in-force TEST slots for `r` are loaded and drop to 0 or are removed.
    async fn loses_test_slot(&self, r: &Value) {
        let Some(repo) = test_repo(r) else {
            return std::future::pending().await;
        };
        let mut changes = self.slots.changes();
        loop {
            {
                let held = changes.borrow_and_update();
                if held.test_slots_loaded && held.test_slots.get(repo).copied().unwrap_or(0) == 0 {
                    return;
                }
            }
            if changes.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// Take the checkout and a place for the queued build `d`, with its number `asked`.
    pub(super) async fn claim_as(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
        asked: u64,
    ) -> Result<Option<(Option<Hold>, Hold)>> {
        ensure!(
            d.value["host"] == self.lane.cfg.host && d.value["status"] == "queued",
            "not this lane's queued work"
        );
        let control = format!("doc.builder.control.{}", self.lane.cfg.host);
        let stop = Arc::new(tokio::sync::Notify::new());
        let wake = stop.clone();
        let _end = cancel.hook(move || wake.notify_one());
        let wake = stop.clone();
        let _closing = self.closing.hook(move || wake.notify_one());
        // A successor can inherit a queued announcement from a stopped
        // process. It competes afresh, including if this host is drained.
        if d.value
            .as_object_mut()
            .unwrap()
            .remove("starting_unit")
            .is_some()
        {
            self.save(h, d).await?;
        }
        let mut peer_turn = None;
        let _author = self.author_waits(&d.value);
        // The record changes below, and neither who asked nor when does.
        let asked_for = d.value.clone();
        let mut row = Row::of(d);
        // Before the first look at `starts_none`: see `Worker::claimed`.
        let _claiming = handover::Claiming::new(self);
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            if self.starts_none() {
                return Ok(None);
            }
            // Before a free place is looked for: it may have waited while no builder ran.
            if self.end_without_place(h, &mut row).await? {
                return Ok(None);
            }
            if self.end_without_test_slot(h, &mut row).await? {
                return Ok(None);
            }
            // Read beside the control document, so that a build which need not wait has the
            // priority too. Only that document is waited for.
            let mut label = pin!(maybe_done(self.label(h, &row.doc.value)));
            let mut gate = pin!(h.doc_get(&control));
            let gate = std::future::poll_fn(|cx| {
                let _ = label.as_mut().poll(cx);
                gate.as_mut().poll(cx)
            });
            if let Some(gate) = gate.await? {
                match gate.value["state"].as_str() {
                    Some("active") => {}
                    Some("draining") => {
                        // Watch includes the current revision, including a
                        // resume that arrived between the read and watch.
                        let mut updates = h.doc_watch(&control).await?;
                        let resumed = async {
                            loop {
                                tokio::select! {
                                    _=stop.notified()=>return Ok(()),
                                    ()=self.slots.closed()=>return Ok(()),
                                    ()=self.waits_out(h,&asked_for)=>return Ok(()),
                                    ()=self.loses_test_slot(&asked_for)=>return Ok(()),
                                    row=updates.next()=>{
                                        if row.context("control stream ended")??.value["state"]!="draining"{return Ok(());}
                                    }
                                }
                            }
                        };
                        let asker =
                            self.slots
                                .ask(asked, rank::of_record(&row.doc.value), Ask::Resume);
                        self.wait_for(h, &mut row, &asker, "", resumed).await?;
                        continue;
                    }
                    Some("handover" | "retired") => return Ok(None),
                    _ => bail!("unknown builder state"),
                }
            }
            // A producer needs the checkout and a slot too, so wait without them.
            if row.doc.value["unit"] == "release"
                && let Some(input) = listed!(
                    self,
                    h,
                    row.doc,
                    cancel,
                    self.replaced_input(h, &row.doc.value)
                )
            {
                drop(peer_turn.take());
                let ended = async {
                    tokio::select! {
                        ended = self.replacement_changed(h, &input, &stop) => ended,
                        () = self.slots.closed() => Ok(()),
                        () = self.waits_out(h, &asked_for) => Ok(()),
                        () = self.loses_test_slot(&asked_for) => Ok(()),
                    }
                };
                let asker = self
                    .slots
                    .ask(asked, rank::of_record(&row.doc.value), Ask::Inputs);
                self.wait_for(h, &mut row, &asker, &input.id, ended).await?;
                continue;
            }
            // A build waiting for its unit takes no place on the host.
            let taken = self.wait_labelled(
                h,
                &mut row,
                asked,
                cancel,
                async {
                    tokio::select! {
                        () = self.none_starts() => {}
                        () = self.waits_out(h, &asked_for) => {}
                        () = self.loses_test_slot(&asked_for) => {}
                    }
                },
                peer_turn.take(),
                label,
            );
            let Some((tree, slot)) = taken.await? else {
                if self.starts_none() {
                    return Ok(None);
                }
                continue;
            };
            // A place can come free in the moment that the deadline is due, which goes first.
            if self.waited_out(h, &asked_for).is_some()
                || self.no_test_slot_here(&asked_for).is_some()
            {
                drop((tree, slot));
                continue;
            }
            deadline::start(h);
            if self.starts_none() {
                return Ok(None);
            }
            // An input can have been replaced while this waited, and its new build needs
            // both of these.
            if row.doc.value["unit"] == "release"
                && listed!(
                    self,
                    h,
                    row.doc,
                    cancel,
                    self.replaced_input(h, &row.doc.value)
                )
                .is_some()
            {
                drop((tree, slot));
                deadline::queued();
                continue;
            }
            self.settle(h, &mut row).await?;
            let fleet = h.host().is_some() && crate::lane::pooled(&row.doc.value);
            if fleet {
                row.doc.value["starting_unit"] = true.into();
                self.save(h, row.doc).await?;
            }
            // Whether the record says more than a queued build's may.
            let mut stated = fleet;
            if fleet || row.doc.value["landing"].is_u64() {
                let (decision, waited) = self.listed_unit_turn(h, row.doc, cancel).await?;
                stated |= waited;
                row.doc
                    .value
                    .as_object_mut()
                    .unwrap()
                    .remove("starting_unit");
                match decision {
                    landing::UnitTurn::Superseded(by) => {
                        let reason = landing::replaced_reason(&by);
                        waits_no_more(&mut row.doc.value);
                        row.doc.value["superseded_by"] = by.into();
                        drop((tree, slot));
                        self.conclude(h, row.doc.clone(), Some(&reason)).await?;
                        return Ok(None);
                    }
                    landing::UnitTurn::Wait(id) => {
                        // Only the local unit turn is held during a peer wait.
                        // The physical checkout is borrowed after admission.
                        peer_turn = tree;
                        drop(slot);
                        self.save(h, row.doc).await?;
                        deadline::queued();
                        let ended = async {
                            let mut updates = h.doc_watch(&key(&id)).await?;
                            loop {
                                tokio::select! {
                                    () = stop.notified() => return Ok(()),
                                    () = self.slots.closed() => return Ok(()),
                                    next = updates.next() => {
                                        if !landing::starting_or_running(&next.context("build stream ended")??.value) {
                                            return Ok(());
                                        }
                                    }
                                }
                            }
                        };
                        let asker = self.slots.ask(
                            asked,
                            rank::of_record(&row.doc.value),
                            Ask::Peer(id.clone()),
                        );
                        self.wait_for(h, &mut row, &asker, "", ended).await?;
                        continue;
                    }
                    landing::UnitTurn::Start => {}
                }
            }
            if self.starts_none() {
                if stated {
                    self.save(h, row.doc).await?;
                }
                return Ok(None);
            }
            // Before the record says so: the next builder tells by the file whether the
            // build still runs.
            let id = field(&row.doc.value, "id")?;
            if !self.live.take(id).context("cannot hold the build")? {
                tracing::error!(%id, "another process of this host runs this queued build");
                if stated {
                    self.save(h, row.doc).await?;
                }
                return Ok(None);
            }
            waits_no_more(&mut row.doc.value);
            row.doc.value["status"] = "running".into();
            deadline::progress(h, &mut row.doc.value, deadline::CHECKOUT);
            self.save(h, row.doc).await?;
            let control = h.doc_get(&control).await?;
            let active = control.is_none_or(|v| v.value["state"] == "active");
            if active && !self.starts_none() {
                return Ok(Some((tree, slot)));
            }
            // A drain or a stop may have arrived while the claim was in flight.
            // No tree or execution has started. Restore the queued job.
            row.doc.value["status"] = "queued".into();
            deadline::clear(&mut row.doc.value);
            self.save(h, row.doc).await?;
            deadline::queued();
        }
    }
}
