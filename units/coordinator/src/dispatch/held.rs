//! The documents that the tasks are judged by, held in memory from message to
//! message (#4861). A document is parsed when it changes. What is closed is kept
//! apart, so no step walks it.
use super::*;
use hgl_ai_kit::{Doc, Held, HeldDocs, Seat, Time};
use std::sync::Arc;

/// What is kept of the documents under one prefix.
pub(super) trait Shape: Clone + Default + Send + Sync {
    const PREFIX: &'static str;

    /// The document `key` was `old`, and is `new` now or gone. After an error
    /// nothing of it is kept.
    fn change(&mut self, key: &str, old: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()>;
}

/// The documents under one prefix. The hub is asked at each use.
pub(super) struct Set<T>(tokio::sync::Mutex<Option<Following<T>>>);

struct Following<T> {
    held: Held,
    /// The documents that `shape` is of.
    docs: HeldDocs,
    shape: Arc<T>,
    /// Why a document cannot be read, by its key.
    bad: BTreeMap<String, String>,
}

impl<T> Default for Set<T> {
    fn default() -> Self {
        Self(tokio::sync::Mutex::new(None))
    }
}

impl<T: Shape> Set<T> {
    /// All that the hub held when this was called, with the documents themselves.
    pub async fn newest(&self, hub: &dyn Hub) -> Result<(Arc<T>, HeldDocs)> {
        let mut set = self.0.lock().await;
        if set.is_none() {
            *set = Some(Following {
                held: hub.doc_hold(T::PREFIX).await?,
                docs: HeldDocs::default(),
                shape: Arc::default(),
                bad: BTreeMap::new(),
            });
        }
        let set = set.as_mut().context("no held set")?;
        let docs = set.held.newest().await?;
        set.take(docs);
        if let Some((key, why)) = set.bad.first_key_value() {
            bail!("{key} cannot be read: {why}");
        }
        Ok((set.shape.clone(), set.docs.clone()))
    }
}

impl<T: Shape> Following<T> {
    /// Take in what was written since. The kit gives the whole map and not what
    /// changed in it, so one pass over the two finds that by the pointers alone.
    /// With nothing written there is no pass.
    fn take(&mut self, now: HeldDocs) {
        if Arc::ptr_eq(&self.docs, &now) {
            return;
        }
        // A message that still has the shape keeps it as it was.
        let shape = Arc::make_mut(&mut self.shape);
        let bad = &mut self.bad;
        let mut change = |key: &String, old: Option<&Arc<Doc>>, new: Option<&Arc<Doc>>| {
            bad.remove(key);
            if let Err(why) = shape.change(key, old.map(|old| &**old), new) {
                bad.insert(key.clone(), why.to_string());
            }
        };
        // Both are in the order of the keys.
        let mut was = self.docs.iter().peekable();
        for (key, new) in now.iter() {
            while let Some((gone, old)) = was.next_if(|(old, _)| *old < key) {
                change(gone, Some(old), None);
            }
            let old = was.next_if(|(old, _)| *old == key).map(|(_, old)| old);
            if !old.is_some_and(|old| Arc::ptr_eq(old, new)) {
                change(key, old, Some(new));
            }
        }
        for (gone, old) in was {
            change(gone, Some(old), None);
        }
        self.docs = now;
    }
}

/// Sets shared by successive messages.
#[derive(Default)]
pub(super) struct Sets {
    pub seats: Set<Seats>,
    pub tasks: Set<Tasks>,
    pub pulls: Set<Pulls>,
    pub questions: Set<Questions>,
    pub usage: Set<Usage>,
    pub served: Set<Served>,
    pub builds: Set<Attempts<false>>,
    pub runs: Set<Attempts<true>>,
}

/// Producer document keys by original ask, and Ready rebuild fences by build.
/// A revision can move the same key between asks or remove a fence.
#[derive(Clone, Default)]
pub(super) struct Attempts<const TEST: bool> {
    #[cfg(test)]
    changes: usize,
    asks: BTreeMap<String, BTreeSet<String>>,
    fences: BTreeMap<String, BTreeSet<String>>,
}

impl<const TEST: bool> Shape for Attempts<TEST> {
    const PREFIX: &'static str = if TEST {
        "doc.tester.run."
    } else {
        "doc.builder.build."
    };

    fn change(&mut self, key: &str, old: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        #[cfg(test)]
        {
            self.changes += 1;
        }
        for (add, doc) in [(false, old), (true, new.map(Arc::as_ref))] {
            let Some(doc) = doc else { continue };
            let asked = &doc.value["asked"];
            let event = &asked["event"];
            let update = |index: &mut BTreeMap<String, BTreeSet<String>>, id: &Value| {
                let Some(id) = id.as_str() else { return };
                if add {
                    list(index, id, key);
                } else {
                    unlist(index, id, key);
                }
            };
            update(&mut self.asks, &asked["request"]["env"]["id"]);
            update(&mut self.asks, &event["ask"]);
            if TEST
                && doc.value["ready_rebuild"] == true
                && key.strip_prefix(Self::PREFIX) == doc.value["id"].as_str()
            {
                update(&mut self.fences, &event["build"]);
            }
        }
        Ok(())
    }
}

impl<const TEST: bool> Set<Attempts<TEST>> {
    /// Refresh even on a miss. Another producer can supersede an attempt
    /// without an intervening event for this task.
    pub async fn attempts(&self, hub: &dyn Hub, ask: &str) -> Result<Vec<Arc<Doc>>> {
        let (index, docs) = self.newest(hub).await?;
        Ok(index
            .asks
            .get(ask)
            .into_iter()
            .flatten()
            .map(|key| docs[key].clone())
            .collect())
    }
}

impl Attempts<true> {
    pub fn fenced(&self, build: &str, since: &str) -> bool {
        self.fences.get(build).into_iter().flatten().any(|key| {
            key.strip_prefix(Self::PREFIX).and_then(|id| id.get(..15)) >= since.get(..15)
        })
    }
}

/// The bridges' seats.
#[derive(Clone, Default)]
pub(super) struct Seats {
    // Indexed separately from past writers, who may now be on another task.
    running: BTreeMap<String, Task>,
    /// What each document says by itself.
    read: BTreeMap<String, Arc<Snapshot>>,
    /// The documents that say something of a task, or whose key names it.
    of: BTreeMap<Task, BTreeSet<String>>,
    /// Those that show a worker of the task that is not cleared.
    live: BTreeMap<Task, BTreeSet<String>>,
    /// Those that cannot be read.
    bad: BTreeSet<String>,
}

fn list<K: Ord + ToOwned + ?Sized>(
    index: &mut BTreeMap<K::Owned, BTreeSet<String>>,
    id: &K,
    key: &str,
) where
    K::Owned: Ord,
{
    index.entry(id.to_owned()).or_default().insert(key.into());
}

fn unlist<K: Ord + ToOwned + ?Sized>(
    index: &mut BTreeMap<K::Owned, BTreeSet<String>>,
    id: &K,
    key: &str,
) where
    K::Owned: Ord,
{
    if let Some(keys) = index.get_mut(id) {
        keys.remove(key);
        if keys.is_empty() {
            index.remove(id);
        }
    }
}

fn seat_task(key: &str) -> Option<Task> {
    match Seat::from_key(key.strip_prefix(Seats::PREFIX)?).ok()? {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => {
            Some(Task { repo, issue })
        }
        Seat::Control { .. } => None,
    }
}

/// The tasks that a seat's document is of.
fn touched(key: &str, read: &Snapshot) -> BTreeSet<Task> {
    let named = seat_task(key);
    let workers = read.workers.keys().map(|w| &w.task);
    let said = workers.chain(read.tasks.keys()).chain(read.unread.keys());
    said.cloned().chain(named).collect()
}

impl Shape for Seats {
    const PREFIX: &'static str = "doc.bridge.seat.";

    fn change(&mut self, key: &str, _: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        self.running.remove(key);
        if let Some(was) = self.read.remove(key) {
            for task in touched(key, &was) {
                unlist(&mut self.of, &task, key);
                unlist(&mut self.live, &task, key);
            }
            self.bad.remove(key);
        }
        let Some(new) = new else {
            return Ok(());
        };
        let turn = &new.value["turn"];
        if turn.is_object()
            && let Some(task) = Task::deserialize(&turn["task"])
                .ok()
                .or_else(|| seat_task(key))
        {
            self.running.insert(key.into(), task);
        }
        let mut read = Snapshot::default();
        read.take(key, &new.value);
        for task in touched(key, &read) {
            list(&mut self.of, &task, key);
        }
        for (worker, _) in read.workers.iter().filter(|(_, h)| !h.cleared) {
            list(&mut self.live, &worker.task, key);
        }
        if !read.faults.is_empty() {
            self.bad.insert(key.into());
        }
        self.read.insert(key.into(), Arc::new(read));
        Ok(())
    }
}

impl Seats {
    pub fn running(&self) -> impl Iterator<Item = &Task> {
        self.running.values()
    }

    /// All that the seats say of each task with a worker that is not cleared, and
    /// of the named ones. Of the others only what cannot be read is in it.
    pub fn snapshot(&self, named: &[&Task]) -> Snapshot {
        let mut s = Snapshot::default();
        let tasks: BTreeSet<_> = self.live.keys().chain(named.iter().copied()).collect();
        for task in tasks {
            for key in self.of.get(task).into_iter().flatten() {
                if let Some(one) = self.read.get(key) {
                    s.join(one, task);
                }
            }
        }
        for one in self.bad.iter().filter_map(|key| self.read.get(key)) {
            s.faults.extend(one.faults.iter().cloned());
            for (task, why) in &one.unread {
                let first = s.unread.entry(task.clone());
                first.or_insert_with(|| why.clone());
            }
        }
        s
    }

    /// The keys of the documents of this task, in order.
    pub fn keys(&self, task: &Task) -> impl Iterator<Item = &String> {
        self.of.get(task).into_iter().flatten()
    }

    /// The tasks with a worker that is not cleared.
    pub fn with_worker(&self) -> BTreeSet<Task> {
        self.live.keys().cloned().collect()
    }
}

/// State's tasks.
#[derive(Clone, Default)]
pub(super) struct Tasks {
    docs: BTreeMap<Task, BTreeMap<String, Arc<Doc>>>,
    slots: BTreeSet<Task>,
}

impl Shape for Tasks {
    const PREFIX: &'static str = "doc.state.task.";

    fn change(&mut self, key: &str, old: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        if let Some(task) = old.and_then(|old| Task::deserialize(&old.value).ok()) {
            if let Some(docs) = self.docs.get_mut(&task) {
                docs.remove(key);
                if docs.is_empty() {
                    self.docs.remove(&task);
                }
            }
            self.slot(task);
        }
        if let Some(new) = new {
            let task = Task::deserialize(&new.value)?;
            let docs = self.docs.entry(task.clone()).or_default();
            docs.insert(key.into(), new.clone());
            self.slot(task);
        }
        Ok(())
    }
}

impl Tasks {
    fn slot(&mut self, task: Task) {
        let mut docs = self.docs.get(&task).into_iter().flatten();
        if docs.any(|(_, doc)| doc.value["slot"].is_object()) {
            self.slots.insert(task);
        } else {
            self.slots.remove(&task);
        }
    }

    /// A place in an older EVT cannot cover a label in the current one.
    pub(super) fn caught_up(&self, task: &Task, at: At) -> bool {
        at.seq == 0
            || self.docs.get(task).is_some_and(|docs| {
                docs.len() == 1
                    && docs.values().all(|doc| {
                        !at.origin.is_some_and(|evt| evt.after(doc.created))
                            && doc.value["folded"]["place"]
                                .as_u64()
                                .is_some_and(|n| n >= at.seq)
                    })
            })
    }

    pub(super) fn labels(&self, task: &Task, at: At) -> Option<Vec<String>> {
        if !self.caught_up(task, at) {
            return None;
        }
        let docs = self.docs.get(task)?;
        if docs.len() != 1 {
            return None;
        }
        serde_json::from_value(docs.values().next()?.value.get("labels")?.clone()).ok()
    }

    /// The documents of this task: one, unless state is wrong.
    pub fn of(&self, task: &Task) -> Vec<Arc<Doc>> {
        let docs = self.docs.get(task).into_iter().flatten();
        docs.map(|(_, doc)| doc.clone()).collect()
    }

    /// The tasks with a slot.
    pub fn slots(&self) -> &BTreeSet<Task> {
        &self.slots
    }

    /// The pull request that state links with this task.
    pub fn pull(&self, task: &Task) -> Option<u64> {
        let mut docs = self.docs.get(task)?.values().rev();
        docs.find_map(|doc| doc.value["pr"]["number"].as_u64())
    }
}

/// An open pull request, as state holds it.
#[derive(Clone)]
pub(super) struct Open {
    pub repo: String,
    pub number: u64,
    pub head: Option<String>,
    pub task: Option<Task>,
    /// The place that state folded it through, and when it wrote that.
    pub folded: Option<(u64, Time)>,
}

/// State's open pull requests.
#[derive(Clone, Default)]
pub(super) struct Pulls(BTreeMap<String, Open>);

impl Shape for Pulls {
    const PREFIX: &'static str = "doc.state.pr.";

    fn change(&mut self, key: &str, _: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        self.0.remove(key);
        let Some(new) = new else {
            return Ok(());
        };
        let pr = &new.value;
        if pr["closed"] == true || pr.get("landed").is_some() {
            return Ok(());
        }
        let open = Open {
            repo: pr["repo"].as_str().context("missing repo")?.into(),
            number: pr["number"].as_u64().context("missing PR")?,
            head: pr["head"].as_str().map(str::to_owned),
            task: pr.get("task").map(Task::deserialize).transpose()?,
            folded: pr["folded"]["place"].as_u64().map(|at| (at, new.created)),
        };
        self.0.insert(key.into(), open);
        Ok(())
    }
}

impl Pulls {
    pub fn open(&self) -> impl Iterator<Item = &Open> {
        self.0.values()
    }
}

/// The open questions to the owner.
#[derive(Clone, Default)]
pub(crate) struct Questions(BTreeMap<String, Arc<Doc>>);

impl Shape for Questions {
    const PREFIX: &'static str = "doc.owner.thread.";

    fn change(&mut self, key: &str, _: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        match new.filter(|new| crate::question::is_open(&new.value)) {
            Some(new) => self.0.insert(key.into(), new.clone()),
            None => self.0.remove(key),
        };
        Ok(())
    }
}

impl Questions {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Each as its thread.
    pub fn threads(&self) -> impl Iterator<Item = &Value> {
        self.0.values().map(|doc| &doc.value)
    }

    /// The revision of this open question's document, if it is open.
    pub fn revision(&self, id: &str) -> Option<Revision> {
        let key = format!("{}{id}", Self::PREFIX);
        self.0.get(&key).map(|doc| doc.revision)
    }
}

/// The accounts' readings.
#[derive(Clone, Default)]
pub(super) struct Usage(BTreeMap<String, crate::UsageRecord>);

impl Shape for Usage {
    const PREFIX: &'static str = allowance::ACCOUNTS;

    fn change(&mut self, key: &str, _: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        self.0.remove(key);
        if let Some(new) = new {
            let record = serde_json::from_value(new.value.clone())?;
            self.0.insert(key.into(), record);
        }
        Ok(())
    }
}

impl Usage {
    pub fn records(&self) -> Vec<crate::UsageRecord> {
        self.0.values().cloned().collect()
    }
}

/// By the key of its document, where each standing role serves (place.rs).
#[derive(Clone, Default)]
pub(super) struct Served(BTreeMap<String, (String, allowance::Offered)>);

impl Shape for Served {
    const PREFIX: &'static str = crate::place::PREFIX;

    fn change(&mut self, key: &str, _: Option<&Doc>, new: Option<&Arc<Doc>>) -> Result<()> {
        self.0.remove(key);
        // One that cannot be read holds up no task: the role then counts at its row's
        // own account, and the watcher of the places names the document.
        if let Some(new) = new
            && let Some(seat) = new.value["seat"].as_str()
            && let Ok(at) = serde_json::from_value(new.value["place"].clone())
        {
            self.0.insert(key.into(), (seat.into(), at));
        }
        Ok(())
    }
}

impl Served {
    pub fn seats(&self) -> BTreeMap<String, allowance::Offered> {
        self.0.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};
    use serde_json::json;

    fn task(issue: u64) -> Task {
        let repo = "demo".into();
        Task { repo, issue }
    }

    fn key(role: &str, issue: u64) -> String {
        format!("doc.bridge.seat.worker.{role}.demo.{issue}")
    }

    /// A worker's document. Its turn wrote for this task.
    fn seat(role: &str, issue: u64, cleared: bool, wrote: u64) -> Value {
        let binding = json!({"number":3,"host":"host-a","account":"worker-a",
            "model":"vendor/model-1","session":"s"});
        let turn = json!({"body":{"can_write":true,"family":role,"task":task(wrote)}});
        json!({"seat":task(issue).worker(role).seat(),"repo":"demo","issue":issue,
            "bindings":[binding],"cleared":cleared,"turns":[turn]})
    }

    fn client(unit: &str) -> MemoryClient {
        MemoryHub::scripted().0.connect(unit)
    }

    async fn write(hub: &MemoryClient, key: &str, value: Value) {
        match hub.doc_get(key).await.unwrap() {
            Some(old) => hub.doc_update(key, value, old.revision).await.unwrap(),
            None => hub.doc_create(key, value).await.unwrap(),
        };
    }

    #[tokio::test]
    async fn retries_and_fences_follow_revisions_and_deletions() {
        let hub = client("tester");
        let set = Set::<Attempts<true>>::default();
        let id = "20261220-020200-cd0001";
        let key = format!("doc.tester.run.{id}");
        let doc = |ask: &str, build: &str| {
            json!({"id":id,"ready_rebuild":true,
            "asked":{"event":{"ask":ask,"build":build}}})
        };
        write(&hub, &key, doc("first", "old")).await;
        let other = "doc.tester.run.20261220-020200-cd0002";
        write(&hub, other, json!({"asked":{"event":{"ask":"other"}}})).await;
        let (before, cold) = set.newest(&hub).await.unwrap();
        assert_eq!(cold.len(), 2);
        assert_eq!(before.changes, cold.len());
        let (same, warm) = set.newest(&hub).await.unwrap();
        assert!(Arc::ptr_eq(&before, &same));
        assert!(Arc::ptr_eq(&cold, &warm));
        assert!(before.fenced("old", id));
        assert_eq!(set.attempts(&hub, "first").await.unwrap().len(), 1);
        write(&hub, &key, doc("second", "new")).await;
        assert!(set.attempts(&hub, "first").await.unwrap().is_empty());
        let (now, docs) = set.newest(&hub).await.unwrap();
        assert_eq!(now.changes, before.changes + 1);
        assert!(Arc::ptr_eq(&cold[other], &docs[other]));
        assert!(!Arc::ptr_eq(&cold[&key], &docs[&key]));
        assert!(before.fenced("old", id));
        assert!(!now.fenced("old", id));
        assert!(now.fenced("new", id));
        assert_eq!(set.attempts(&hub, "second").await.unwrap().len(), 1);
        hub.doc_delete(&key, docs[&key].revision).await.unwrap();
        assert!(set.attempts(&hub, "second").await.unwrap().is_empty());
        assert!(!set.newest(&hub).await.unwrap().0.fenced("new", id));
    }

    #[tokio::test]
    async fn running_turns_follow_the_current_task_only() {
        let hub = client("bridge");
        let set = Set::<Seats>::default();
        let key = key("pin", 8);
        let mut doc = seat("pin", 8, false, 7);
        doc["turn"] = json!({"id":"active"});
        write(&hub, &key, doc.clone()).await;
        let (seats, _) = set.newest(&hub).await.unwrap();
        assert!(seats.keys(&task(7)).any(|k| k == &key));
        assert_eq!(seats.running().cloned().collect::<Vec<_>>(), [task(8)]);
        doc["turn"]["task"] = json!(task(9));
        write(&hub, &key, doc.clone()).await;
        let (seats, _) = set.newest(&hub).await.unwrap();
        assert_eq!(seats.running().cloned().collect::<Vec<_>>(), [task(9)]);
        doc["turn"] = Value::Null;
        write(&hub, &key, doc).await;
        assert_eq!(set.newest(&hub).await.unwrap().0.running().count(), 0);
    }

    #[tokio::test]
    async fn cleared_seats_are_in_the_snapshot_only_with_their_task() {
        let hub = client("bridge");
        for (role, issue, cleared, wrote) in [
            ("impl", 7, false, 7),
            ("review", 7, true, 7),
            ("impl", 8, true, 8),
            // It is over, and its turn wrote for a task that is not.
            ("pin", 8, true, 7),
        ] {
            write(&hub, &key(role, issue), seat(role, issue, cleared, wrote)).await;
        }
        let set = Set::<Seats>::default();
        let (seats, _) = set.newest(&hub).await.unwrap();
        assert_eq!(seats.with_worker(), BTreeSet::from([task(7)]));
        let s = seats.snapshot(&[]);
        let workers: Vec<_> = s.workers.keys().cloned().collect();
        assert_eq!(workers, ["impl", "review"].map(|r| task(7).worker(r)));
        let families = BTreeSet::from(["impl", "pin", "review"].map(String::from));
        assert_eq!(s.tasks[&task(7)].writers, families);
        assert!(!s.tasks.contains_key(&task(8)));

        let named = seats.snapshot(&[&task(8)]);
        assert_eq!(named.workers[&task(8).worker("impl")].last_number, 3);
        assert_eq!(named.workers.len(), 4);

        // The end of the last worker takes the whole task out.
        write(&hub, &key("impl", 7), seat("impl", 7, true, 7)).await;
        let (seats, _) = set.newest(&hub).await.unwrap();
        assert!(seats.snapshot(&[]).workers.is_empty());
        assert!(seats.with_worker().is_empty());
        let keys: Vec<_> = seats.keys(&task(7)).cloned().collect();
        assert_eq!(keys, [key("impl", 7), key("pin", 8), key("review", 7)]);
    }

    #[tokio::test]
    async fn a_seat_that_cannot_be_read_is_told_until_it_is_mended() {
        let hub = client("bridge");
        let mut bad = seat("impl", 7, true, 7);
        bad["bindings"] = json!("none");
        write(&hub, &key("impl", 7), bad).await;
        let set = Set::<Seats>::default();
        let (seats, _) = set.newest(&hub).await.unwrap();
        let s = seats.snapshot(&[]);
        assert!(s.unread.contains_key(&task(7)));
        assert_eq!(s.faults.len(), 1);
        write(&hub, &key("impl", 7), seat("impl", 7, true, 7)).await;
        let (seats, _) = set.newest(&hub).await.unwrap();
        let s = seats.snapshot(&[]);
        assert!(s.unread.is_empty() && s.faults.is_empty());
    }

    #[tokio::test]
    async fn an_older_streams_high_fold_cannot_supply_labels() {
        let hub = client("state");
        let key = "doc.state.task.demo.1";
        write(
            &hub,
            key,
            json!({"repo":"demo","issue":1,"labels":["urgent"],
            "folded":{"place":90}}),
        )
        .await;
        let (tasks, _) = Set::<Tasks>::default().newest(&hub).await.unwrap();
        let created = tasks.of(&task(1))[0].created;
        let label = |time| At::of(8, Some(Origin::of(time)));
        assert_eq!(
            tasks.labels(&task(1), label(created)),
            Some(vec![String::from("urgent")])
        );
        assert!(!tasks.caught_up(&task(1), label(created + chrono::Duration::seconds(1))));
    }

    #[tokio::test]
    async fn the_lists_of_what_is_open_follow_each_write() {
        let hub = client("state");
        let (one, two) = ("doc.state.task.demo.1", "doc.state.task.demo.2");
        let doc = |issue: u64| json!({"repo":"demo","issue":issue,"pr":{"number":40 + issue}});
        let mut held = doc(1);
        held["slot"] = json!({});
        write(&hub, one, held).await;
        write(&hub, two, doc(2)).await;
        let set = Set::<Tasks>::default();
        let (tasks, _) = set.newest(&hub).await.unwrap();
        assert_eq!(tasks.slots(), &BTreeSet::from([task(1)]));
        assert_eq!(tasks.pull(&task(2)), Some(42));
        write(&hub, one, doc(1)).await;
        // What a message has does not change under it.
        let (now, _) = set.newest(&hub).await.unwrap();
        assert!(now.slots().is_empty());
        assert_eq!(tasks.slots().len(), 1);
        assert_eq!(now.of(&task(1)).len(), 1);

        let pull = "doc.state.pr.demo.40";
        let set = Set::<Pulls>::default();
        write(&hub, pull, json!({"repo":"demo","number":40})).await;
        let (pulls, _) = set.newest(&hub).await.unwrap();
        assert_eq!(pulls.open().count(), 1);
        write(&hub, pull, json!({"repo":"demo","number":40,"closed":true})).await;
        let (pulls, _) = set.newest(&hub).await.unwrap();
        assert_eq!(pulls.open().count(), 0);
    }

    /// One is deleted, one is written and one is new, before, between and after those
    /// that stay.
    #[tokio::test]
    async fn each_change_is_found_among_what_stays() {
        let hub = client("state");
        let key = |n: u64| format!("doc.state.pr.demo.{n}");
        let pull = |n: u64| json!({"repo":"demo","number":n});
        for n in [1, 3, 5, 7, 9] {
            write(&hub, &key(n), pull(n)).await;
        }
        let set = Set::<Pulls>::default();
        set.newest(&hub).await.unwrap();
        for n in [1, 5, 9] {
            let at = hub.doc_get(&key(n)).await.unwrap().unwrap().revision;
            hub.doc_delete(&key(n), at).await.unwrap();
        }
        write(&hub, &key(7), pull(70)).await;
        for n in [0, 4, 8] {
            write(&hub, &key(n), pull(n)).await;
        }
        let (pulls, _) = set.newest(&hub).await.unwrap();
        let open: Vec<_> = pulls.open().map(|open| open.number).collect();
        assert_eq!(open, [0, 3, 4, 70, 8]);
    }

    /// As before the sets: a task's document that names none stops the reading.
    #[tokio::test]
    async fn a_bad_document_is_an_error_until_it_is_mended() {
        let hub = client("state");
        let key = "doc.state.task.demo.1";
        let set = Set::<Tasks>::default();
        let healthy = json!({"repo":"demo","issue":2,"slot":{"stream":"NOTE","seq":7},
            "folded":{"id":"assigned","place":2}});
        write(&hub, "doc.state.task.demo.2", healthy).await;
        write(&hub, key, json!({"repo":"demo"})).await;
        for _ in 0..2 {
            let why = set.newest(&hub).await.err().unwrap().to_string();
            assert!(why.contains(key), "{why}");
        }
        // State's no-event rebuild of the partial task (#5818).
        let withdrawn =
            json!({"repo":"demo","issue":1,"withdrawn":true,"folded":{"id":"event-1","place":1}});
        write(&hub, key, withdrawn).await;
        let (tasks, _) = set.newest(&hub).await.unwrap();
        assert_eq!(tasks.of(&task(1)).len(), 1);
        assert_eq!(tasks.slots(), &BTreeSet::from([task(2)]));
    }

    #[tokio::test]
    async fn open_questions_keep_their_revisions_and_drop_closed_ones() {
        let hub = client("owner");
        let thread = |id: &str, state: &str| json!({"id":id,"kind":"question","state":state,"issue":"demo#7"});
        let key = |id: &str| format!("doc.owner.thread.{id}");
        let rev = hub
            .doc_create(&key("q-0123abcd"), thread("q-0123abcd", "open"))
            .await
            .unwrap();
        hub.doc_create(&key("q-89abcdef"), thread("q-89abcdef", "answered"))
            .await
            .unwrap();
        let set = Set::<Questions>::default();
        let (questions, _) = set.newest(&hub).await.unwrap();
        assert!(!questions.is_empty());
        assert_eq!(questions.revision("q-0123abcd"), Some(rev));
        assert_eq!(questions.revision("q-89abcdef"), None);
        assert_eq!(questions.threads().count(), 1);

        hub.doc_update(&key("q-0123abcd"), thread("q-0123abcd", "answered"), rev)
            .await
            .unwrap();
        let (questions, _) = set.newest(&hub).await.unwrap();
        assert!(questions.is_empty());
        assert_eq!(questions.revision("q-0123abcd"), None);
    }
}
