//! What one message reads of the hub, once for all the tasks that it judges
//! (#4854). Each prefix is read at its first use, so a message that needs none
//! reads none. It stands beside the hub: what must be newest is asked of the hub
//! itself.
//!
//! A refusal by an old reading does no harm, since what changed since comes with a
//! message of its own. Nothing takes new work back, so:
//!
//! - A reading ends, and the next use reads anew, where the pool moved by another
//!   hand, after each request that waits for an answer, and where a seat's
//!   document is seen to differ.
//! - New work goes out only by a reading that began after its task's journal was
//!   loaded, whether or not it takes a place. Else the task is judged again.
use super::*;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::OnceCell;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The tasks' rows, kept from message to message. Only the coordinator writes
/// them, each with a save of the pool, so they are good for one revision of it.
#[derive(Clone, Default)]
pub struct Kept(Arc<Mutex<Rows>>);

#[derive(Default)]
struct Rows {
    /// The pool's revision that they are good for.
    at: Option<Revision>,
    /// Whether every task's row is here.
    whole: bool,
    /// The key of the row that the pool holds.
    pool: String,
    /// By the key of the archive.
    rows: BTreeMap<String, Arc<Row>>,
}

impl Kept {
    /// The pool was read at this revision, with this row. If the copy is of
    /// another, another instance wrote.
    pub(super) fn read(&self, at: Revision, row: &Row) -> Result<()> {
        if lock(&self.0).at == Some(at) {
            return Ok(());
        }
        let row = Row::deserialize(serde_json::to_value(row)?)?;
        self.fill(at, row, None);
        Ok(())
    }

    /// The pool was saved over `before`, with this row as it now reads there.
    pub(super) fn saved(&self, before: Option<Revision>, at: Revision, row: Row) {
        let mut kept = lock(&self.0);
        if before.is_none() || kept.at != before {
            drop(kept);
            return self.fill(at, row, None);
        }
        kept.at = Some(at);
        kept.pool = Row::key(&row.task);
        let key = kept.pool.clone();
        kept.rows.insert(key, Arc::new(row));
    }

    /// Start anew from the pool's row, with every archived row if they are given.
    fn fill(&self, at: Revision, row: Row, archived: Option<Vec<Row>>) {
        let pool = Row::key(&row.task);
        let whole = archived.is_some();
        let archived = archived.into_iter().flatten();
        let mut rows: BTreeMap<_, _> = archived.map(|r| (Row::key(&r.task), Arc::new(r))).collect();
        // It is newer than its archived copy.
        rows.insert(pool.clone(), Arc::new(row));
        *lock(&self.0) = Rows {
            at: Some(at),
            whole,
            pool,
            rows,
        };
    }

    /// Every row, the pool's first, if they are all here for this revision.
    fn all(&self, at: Revision) -> Option<Vec<Arc<Row>>> {
        let kept = lock(&self.0);
        if !kept.whole || kept.at != Some(at) {
            return None;
        }
        let own = kept.rows.get(&kept.pool);
        let others = kept.rows.iter().filter(|(key, _)| **key != kept.pool);
        Some(
            own.into_iter()
                .chain(others.map(|(_, r)| r))
                .cloned()
                .collect(),
        )
    }

    /// Every task's row, and the pool revision that they are of.
    pub(super) async fn rows(
        &self,
        hub: &dyn Hub,
        reads: usize,
    ) -> Result<Option<(Vec<Arc<Row>>, Revision)>> {
        let Some(doc) = hub.doc_get(KEY).await? else {
            return Ok(None);
        };
        let at = doc.revision;
        if let Some(rows) = self.all(at) {
            return Ok(Some((rows, at)));
        }
        let journal: Journal = crate::evidence::decode(hub, doc.value).await?;
        let mut archived = Vec::new();
        for saved in documents(hub, "doc.coordinator.task.", reads).await? {
            archived.push(crate::evidence::decode::<Archive>(hub, saved).await?.row);
        }
        self.fill(at, journal.row, Some(archived));
        let rows = self.all(at).context("pool moved during selection")?;
        Ok(Some((rows, at)))
    }

    /// The row of a task, as the pool read or saved last has it.
    async fn row(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<Row>> {
        let key = Row::key(task);
        let at = {
            let kept = lock(&self.0);
            if let Some(row) = kept.rows.get(&key) {
                return Ok(row.clone());
            }
            if kept.whole {
                return Ok(Arc::new(Row::new(task)));
            }
            kept.at
        };
        let row = Arc::new(Row::look(hub, task).await?);
        let mut kept = lock(&self.0);
        // A save during the read can have replaced it.
        if at.is_some() && kept.at == at && !kept.whole {
            kept.rows.insert(key, row.clone());
        }
        Ok(row)
    }
}

/// The seat documents, and the places that they show.
pub(super) struct Seats {
    pub docs: BTreeMap<String, Value>,
    snapshot: Snapshot,
}

/// An open pull request, as state holds it.
struct Open {
    repo: String,
    number: u64,
    task: Option<Task>,
    folded: Option<u64>,
}

/// The reading of one message.
#[derive(Clone, Default)]
pub(crate) struct Reading {
    kept: Kept,
    state: Arc<Mutex<Current>>,
}

struct Current {
    /// Documents to ask for at once, as in force when the message came. It is
    /// here since a reading lies on the stack of each step that holds one.
    document_reads: usize,
    /// Counts the loads of a journal and the beginnings of a reading.
    step: u64,
    /// The step at which the reading in hand began, once it is used.
    began: Option<u64>,
    /// The pool's revision, as this message read or saved it last.
    pool: Option<Revision>,
    once: Arc<Once>,
}

impl Default for Current {
    fn default() -> Self {
        Self {
            document_reads: crate::Tuning::default().document_reads,
            step: 0,
            began: None,
            pool: None,
            once: Default::default(),
        }
    }
}

impl Current {
    fn end(&mut self) {
        self.began = None;
        self.once = Default::default();
    }
}

#[derive(Default)]
struct Once {
    seats: OnceCell<Arc<Seats>>,
    tasks: OnceCell<Arc<Vec<(Task, Value)>>>,
    pulls: OnceCell<Arc<Vec<Open>>>,
    questions: OnceCell<Arc<Vec<Value>>>,
    texts: Mutex<BTreeMap<Task, Arc<Text>>>,
    usage: OnceCell<Vec<crate::UsageRecord>>,
}

/// The text of an issue and the edit that it stands at, from one read.
pub(crate) struct Text {
    pub body: String,
    pub edit: String,
}

impl Reading {
    pub(crate) fn new(kept: &Kept, tuning: crate::Tuning) -> Self {
        Self {
            kept: kept.clone(),
            state: Arc::new(Mutex::new(Current {
                document_reads: tuning.document_reads,
                ..Current::default()
            })),
        }
    }

    /// Documents to ask for at once.
    pub(super) fn document_reads(&self) -> usize {
        lock(&self.state).document_reads
    }

    /// The reading in hand, which begins with its first use.
    fn once(&self) -> Arc<Once> {
        let mut state = lock(&self.state);
        if state.began.is_none() {
            state.step += 1;
            state.began = Some(state.step);
        }
        state.once.clone()
    }

    /// When the reading in hand began. One that is not in use begins later than
    /// anything yet.
    pub(super) fn began(&self) -> u64 {
        lock(&self.state).began.unwrap_or(u64::MAX)
    }

    /// End the reading. The next use reads anew.
    pub(super) fn end(&self) {
        lock(&self.state).end();
    }

    /// The pool was read at this revision. If this message did not expect it,
    /// another instance wrote, and its places are not in the reading.
    fn pool_at(&self, at: Revision) {
        let mut state = lock(&self.state);
        if state.pool.is_some_and(|expected| expected != at) {
            state.end();
        }
        state.pool = Some(at);
    }

    /// A journal was loaded, with this row in the pool. Gives when.
    pub(super) fn loaded(&self, pool: Option<(Revision, &Row)>) -> Result<u64> {
        if let Some((at, row)) = pool {
            self.pool_at(at);
            self.kept.read(at, row)?;
        }
        let mut state = lock(&self.state);
        state.step += 1;
        Ok(state.step)
    }

    /// This message saved the pool.
    pub(super) fn saved(&self, before: Option<Revision>, at: Revision, row: Row) {
        lock(&self.state).pool = Some(at);
        self.kept.saved(before, at, row);
    }

    /// Every task's row, and the pool revision that they are of.
    pub(super) async fn rows(&self, hub: &dyn Hub) -> Result<Option<(Vec<Arc<Row>>, Revision)>> {
        let read = self.kept.rows(hub, self.document_reads()).await?;
        if let Some((_, at)) = &read {
            self.pool_at(*at);
        }
        Ok(read)
    }

    pub(super) async fn seat_documents(&self, hub: &dyn Hub) -> Result<Arc<Seats>> {
        let once = self.once();
        let read = once.seats.get_or_try_init(|| async {
            let docs = keyed(hub, "doc.bridge.seat.", self.document_reads()).await?;
            let docs: BTreeMap<_, _> = docs.into_iter().collect();
            let mut snapshot = Snapshot::default();
            for (key, doc) in &docs {
                snapshot.take(key, doc);
            }
            anyhow::Ok(Arc::new(Seats { docs, snapshot }))
        });
        Ok(read.await?.clone())
    }

    /// Every seat that the bridges have on record.
    pub(super) async fn seats(&self, hub: &dyn Hub) -> Result<Snapshot> {
        Ok(self.seat_documents(hub).await?.snapshot.clone())
    }

    /// A seat's document was read by itself. If the reading has another, it is old.
    pub(super) fn seen(&self, key: &str, doc: Option<&Value>) {
        let mut state = lock(&self.state);
        let seats = state.once.seats.get();
        if seats.is_some_and(|seats| seats.docs.get(key) != doc) {
            state.end();
        }
    }

    /// Ask, and wait for the answer. Anything can change meanwhile, so the reading
    /// ends, answered or not.
    pub(super) async fn ask(
        &self,
        hub: &dyn Hub,
        request: hgl_ai_kit::Draft,
        until: hgl_ai_kit::Time,
    ) -> Result<Answer> {
        let answer = hub.request(request, until).await;
        self.end();
        Ok(answer?)
    }

    /// Every open question to the owner, as its thread.
    pub(super) async fn questions(&self, hub: &dyn Hub) -> Result<Arc<Vec<Value>>> {
        let once = self.once();
        let read = once.questions.get_or_try_init(|| async {
            let open = crate::question::all(hub, self.document_reads()).await?;
            anyhow::Ok(Arc::new(open))
        });
        Ok(read.await?.clone())
    }

    /// The text of the task's issue, as state holds it.
    pub(crate) async fn text(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<Text>> {
        let once = self.once();
        if let Some(text) = lock(&once.texts).get(task) {
            return Ok(text.clone());
        }
        let text = Arc::new(crate::question::text(hub, task).await?);
        lock(&once.texts).insert(task.clone(), text.clone());
        Ok(text)
    }

    /// The accounts' readings, each spent that a turn ran out on since.
    pub(crate) async fn usage(&self, hub: &dyn Hub) -> Result<Vec<crate::UsageRecord>> {
        let once = self.once();
        let read = once.usage.get_or_try_init(|| async {
            let docs = documents(hub, "doc.usage.account.", self.document_reads()).await?;
            let read = docs.into_iter().map(serde_json::from_value);
            anyhow::Ok(read.collect::<Result<Vec<_>, _>>()?)
        });
        allowance::since_turns(hub, read.await?.clone()).await
    }

    /// The task's row, for a step whose journal is loaded.
    pub(super) async fn row(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<Row>> {
        self.kept.row(hub, task).await
    }

    /// Read the slots and PR links that `state` holds into the snapshot.
    pub(super) async fn slots(
        &self,
        hub: &dyn Hub,
        s: &mut Snapshot,
    ) -> Result<Arc<Vec<(Task, Value)>>> {
        let once = self.once();
        let read = once.tasks.get_or_try_init(|| async {
            let docs = documents(hub, "doc.state.task.", self.document_reads()).await?;
            let task = |doc: Value| anyhow::Ok((Task::deserialize(&doc)?, doc));
            let tasks = docs.into_iter().map(task).collect::<Result<Vec<_>>>()?;
            anyhow::Ok(Arc::new(tasks))
        });
        let tasks = read.await?.clone();
        for (task, doc) in tasks.iter() {
            if doc["slot"].is_object() {
                s.slots.insert(task.clone());
            }
            if let Some(n) = doc["pr"]["number"].as_u64() {
                s.task_prs.insert(task.clone(), n);
            }
        }
        Ok(tasks)
    }

    async fn pulls(&self, hub: &dyn Hub) -> Result<Arc<Vec<Open>>> {
        let once = self.once();
        let read = once.pulls.get_or_try_init(|| async {
            let mut open = Vec::new();
            for pr in documents(hub, "doc.state.pr.", self.document_reads()).await? {
                if pr["closed"] == true || pr.get("landed").is_some() {
                    continue;
                }
                open.push(Open {
                    repo: pr["repo"].as_str().context("missing repo")?.into(),
                    number: pr["number"].as_u64().context("missing PR")?,
                    task: pr.get("task").map(Task::deserialize).transpose()?,
                    folded: pr["folded"]["place"].as_u64(),
                });
            }
            anyhow::Ok(Arc::new(open))
        });
        Ok(read.await?.clone())
    }

    pub(super) async fn restore(
        &self,
        hub: &dyn Hub,
        current: &Task,
        s: &mut Snapshot,
    ) -> Result<()> {
        // A bridge retains its history after landing. Restore the task's
        // end marker and its own writers before counting those bindings.
        let mut ends = BTreeMap::new();
        let tasks: BTreeSet<_> = s
            .workers
            .keys()
            .chain(s.pending.keys())
            .map(|w| &w.task)
            .chain(&s.slots)
            .cloned()
            .collect();
        let others = tasks.into_iter().filter(|task| task != current);
        let mut rows = futures::stream::iter(others)
            .map(|task| async move { self.row(hub, &task).await })
            .buffered(self.document_reads());
        while let Some(row) = rows.next().await {
            let row = row?;
            let task = row.task.clone();
            let mut work = row.work.clone();
            if let Some(history) = s.tasks.remove(&task) {
                work.writers.extend(history.writers);
            }
            s.set_aside(&task, &work.prior, row.reopened());
            work.control = row.control(s);
            ends.insert(task.clone(), row);
            s.tasks.insert(task, work);
        }
        for pr in self.pulls(hub).await?.iter() {
            // State can be behind the end that made this room, and nothing
            // offers the room again once it has caught up.
            if let (Some(task), Some(folded)) = (&pr.task, pr.folded) {
                if !ends.contains_key(task) {
                    ends.insert(task.clone(), self.row(hub, task).await?);
                }
                if ends[task].closing.released(pr.number, folded) {
                    continue;
                }
            }
            s.pulls
                .entry(pr.repo.clone())
                .or_default()
                .insert(pr.number);
            if let Some(task) = &pr.task {
                let links = s.pr_tasks.entry(pr.repo.clone()).or_default();
                links.insert(pr.number, task.clone());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};
    use serde_json::json;

    const KEY_7: &str = "doc.bridge.seat.worker.impl.demo.7";

    fn task(issue: u64) -> Task {
        let repo = "demo".into();
        Task { repo, issue }
    }

    fn binding(number: u64) -> Value {
        json!({"number":number,"host":"host-a","account":"worker-a",
            "model":"vendor/model-1","session":"s"})
    }

    fn seat(voided: &[u64]) -> Value {
        json!({"seat":task(7).worker("impl").seat(),"repo":"demo","issue":7,
            "bindings":[],"voided":voided})
    }

    /// The hub, the bridge with a seat document, and the coordinator with a
    /// reading of it.
    async fn read() -> (
        MemoryHub,
        hgl_ai_kit::clock::ScriptedClock,
        [MemoryClient; 2],
        Reading,
    ) {
        let (hub, clock) = MemoryHub::scripted();
        hub.unit("coordinator", "coordinator", false);
        hub.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true,
            "request":[{"name":"req.bridge.bind","senders":["coordinator"]}]}));
        let bridge = hub.connect("bridge.host-a");
        bridge.doc_create(KEY_7, seat(&[])).await.unwrap();
        let own = hub.connect("coordinator");
        let reading = Reading::default();
        assert_eq!(number(&reading, &own).await, 0);
        (hub, clock, [bridge, own], reading)
    }

    /// The last number of the worker, as the reading shows it.
    async fn number(reading: &Reading, hub: &dyn Hub) -> u64 {
        let s = reading.seats(hub).await.unwrap();
        s.workers[&task(7).worker("impl")].last_number
    }

    async fn void(bridge: &dyn Hub) {
        let at = bridge.doc_get(KEY_7).await.unwrap().unwrap().revision;
        bridge.doc_update(KEY_7, seat(&[1]), at).await.unwrap();
    }

    /// Only this message's own saves of the pool leave the reading as it is.
    #[tokio::test]
    async fn a_pool_that_another_instance_moved_ends_the_reading() {
        let (_hub, _, [bridge, own], reading) = read().await;
        let load = async |reading| {
            let (j, rev) = Journal::load(&own, reading, &task(7), None, 1)
                .await
                .unwrap();
            (j, rev)
        };
        let (j, rev) = load(&reading).await;
        void(&bridge).await;
        let rev = j.save(&own, rev).await.unwrap();
        let (j, _) = load(&reading).await;
        j.save(&own, Some(rev)).await.unwrap();
        load(&reading).await;
        assert_eq!(number(&reading, &own).await, 0, "its own saves");

        let other = Reading::default();
        let (j, rev) = load(&other).await;
        j.save(&own, rev).await.unwrap();
        load(&reading).await;
        assert_eq!(number(&reading, &own).await, 1);
    }

    /// The same where only the list of all rows is read. The copy of the rows is
    /// shared, so another message of this process can have moved it on.
    #[tokio::test]
    async fn a_list_of_the_rows_at_another_revision_ends_the_reading() {
        let (_hub, _, [bridge, own], reading) = read().await;
        let (j, rev) = Journal::load(&own, &reading, &task(7), None, 1)
            .await
            .unwrap();
        let rev = j.save(&own, rev).await.unwrap();
        void(&bridge).await;
        let beside = Reading::new(&reading.kept, crate::Tuning::default());
        let (j, _) = Journal::load(&own, &beside, &task(7), None, 1)
            .await
            .unwrap();
        j.save(&own, Some(rev)).await.unwrap();
        assert_eq!(number(&reading, &own).await, 0);
        reading.rows(&own).await.unwrap().unwrap();
        assert_eq!(number(&reading, &own).await, 1);
    }

    #[tokio::test]
    async fn a_request_ends_the_reading_answered_or_not() {
        for answered in [true, false] {
            let (_hub, clock, [bridge, own], reading) = read().await;
            let mut requests = bridge.requests("bridge").await.unwrap();
            let until = own.clock().now() + chrono::Duration::seconds(30);
            let request = hgl_ai_kit::Draft::new("req.bridge.bind", json!({"host":"host-a"}));
            let ask = reading.ask(&own, request, until);
            let write = async {
                let request = requests.next().await.unwrap().unwrap();
                void(&bridge).await;
                let m = request.message.as_ref().unwrap();
                if answered {
                    let reply = Reply::done().body(&m.env.id);
                    bridge.answer(m, reply).await.unwrap();
                } else {
                    // The hub takes the deadline to a whole second.
                    clock.set(m.env.until.unwrap());
                }
                Ok(())
            };
            let (answer, ()) = tokio::try_join!(ask, write).unwrap();
            assert_eq!(matches!(answer, Answer::Reply(_)), answered);
            assert_eq!(number(&reading, &own).await, 1, "{answered}");
        }
    }

    /// A void that is proved late, with no request that waited for it.
    #[tokio::test]
    async fn a_seat_that_is_seen_to_differ_ends_the_reading() {
        let (_hub, _, [bridge, own], reading) = read().await;
        let worker = task(7).worker("impl");
        let binding = Binding::deserialize(&binding(1)).unwrap();
        let bind = Bind {
            id: "step-1".into(),
            trigger: 1,
            worker: &worker,
            binding: &binding,
            life: None,
            over: false,
        };
        let look = async || {
            let mut deferred = None;
            reconcile((&own, &reading), &bind, "", &mut deferred)
                .await
                .unwrap()
        };
        let began = reading.began();
        assert!(look().await == Evidence::Unknown);
        assert_eq!(reading.began(), began, "the same document");
        void(&bridge).await;
        assert!(look().await == Evidence::Voided);
        assert_eq!(number(&reading, &own).await, 1);
    }

    /// The mention and its edit are from one read, whatever comes between.
    #[tokio::test]
    async fn a_text_is_kept_with_its_edit() {
        const TEXT: &str = "doc.state.thread.demo.7";
        let (hub, _, [_, own], reading) = read().await;
        hub.unit("state", "state", false);
        let state = hub.connect("state");
        let doc = |body: &str, revision| json!({"issue_text":{"body":body,"revision":revision}});
        let at = state.doc_create(TEXT, doc("q-0123abcd", 1)).await.unwrap();
        let before = reading.text(&own, &task(7)).await.unwrap();
        state.doc_update(TEXT, doc("none", 2), at).await.unwrap();
        let after = reading.text(&own, &task(7)).await.unwrap();
        assert_eq!((&after.body, &after.edit), (&before.body, &before.edit));
        reading.end();
        let after = reading.text(&own, &task(7)).await.unwrap();
        assert_eq!(after.body, "none");
        assert_ne!(after.edit, before.edit);
    }
}
