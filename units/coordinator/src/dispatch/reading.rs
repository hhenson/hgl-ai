//! What one message reads of the hub, once for all the tasks that it judges
//! (#4854). Each prefix is read at its first use, so a message that needs none
//! reads none. A later change by another unit comes with an event or a wake of
//! its own, whose message makes its own reading. It stands beside the hub: what
//! must be newest is asked of the hub itself.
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
    pub(super) async fn rows(&self, hub: &dyn Hub) -> Result<Option<(Vec<Arc<Row>>, Revision)>> {
        let Some(doc) = hub.doc_get(KEY).await? else {
            return Ok(None);
        };
        let at = doc.revision;
        if let Some(rows) = self.all(at) {
            return Ok(Some((rows, at)));
        }
        let journal: Journal = crate::evidence::decode(hub, doc.value).await?;
        let mut archived = Vec::new();
        for saved in documents(hub, "doc.coordinator.task.").await? {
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
#[derive(Clone, Default)]
pub(super) struct Seats {
    pub docs: BTreeMap<String, Value>,
    snapshot: Snapshot,
}

impl Seats {
    fn new(docs: BTreeMap<String, Value>) -> Self {
        let mut snapshot = Snapshot::default();
        for (key, doc) in &docs {
            snapshot.take(key, doc);
        }
        Self { docs, snapshot }
    }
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
pub(crate) struct Reading(Arc<Once>);

#[derive(Default)]
struct Once {
    kept: Kept,
    seats: tokio::sync::Mutex<Option<Arc<Seats>>>,
    tasks: OnceCell<Vec<(Task, Value)>>,
    pulls: OnceCell<Vec<Open>>,
    questions: OnceCell<Vec<Value>>,
    texts: Mutex<BTreeMap<Task, Arc<str>>>,
    usage: OnceCell<Vec<crate::UsageRecord>>,
}

impl Reading {
    pub(super) fn new(kept: &Kept) -> Self {
        Self(Arc::new(Once {
            kept: kept.clone(),
            ..Once::default()
        }))
    }

    pub(super) fn kept(&self) -> &Kept {
        &self.0.kept
    }

    pub(super) async fn seat_documents(&self, hub: &dyn Hub) -> Result<Arc<Seats>> {
        let mut seats = self.0.seats.lock().await;
        if let Some(seats) = &*seats {
            return Ok(seats.clone());
        }
        let docs = keyed(hub, "doc.bridge.seat.").await?;
        let read = Arc::new(Seats::new(docs.into_iter().collect()));
        Ok(seats.insert(read).clone())
    }

    /// Every seat that the bridges have on record.
    pub(super) async fn seats(&self, hub: &dyn Hub) -> Result<Snapshot> {
        Ok(self.seat_documents(hub).await?.snapshot.clone())
    }

    /// Read the document of this worker's seat again, whose bridge was asked to
    /// change it. A pick after a void must see the number that is gone.
    async fn seat_again(&self, hub: &dyn Hub, w: &Worker) -> Result<()> {
        let mut seats = self.0.seats.lock().await;
        let Some(read) = &mut *seats else {
            return Ok(());
        };
        let key = closing::doc_key(&w.seat())?;
        let doc = hub.doc_get(&key).await?.filter(|d| !d.is_deleted());
        let mut docs = std::mem::take(&mut Arc::make_mut(read).docs);
        match doc {
            Some(doc) => docs.insert(key, doc.value),
            None => docs.remove(&key),
        };
        *read = Arc::new(Seats::new(docs));
        Ok(())
    }

    /// Ask the bridge to bind this worker, or to void its bind. Whether it
    /// answers or not, its seat is read again.
    pub(super) async fn ask_bridge(
        &self,
        hub: &dyn Hub,
        w: &Worker,
        request: hgl_ai_kit::Draft,
        until: hgl_ai_kit::Time,
    ) -> Result<Answer> {
        let answer = hub.request(request, until).await;
        let again = self.seat_again(hub, w).await;
        let answer = answer?;
        again?;
        Ok(answer)
    }

    /// Every open question to the owner, as its thread.
    pub(super) async fn questions(&self, hub: &dyn Hub) -> Result<&[Value]> {
        let read = self
            .0
            .questions
            .get_or_try_init(|| crate::question::all(hub));
        Ok(read.await?)
    }

    /// The text of the task's issue, as state holds it.
    pub(crate) async fn text(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<str>> {
        if let Some(text) = lock(&self.0.texts).get(task) {
            return Ok(text.clone());
        }
        let text: Arc<str> = crate::question::text(hub, task).await?.into();
        lock(&self.0.texts).insert(task.clone(), text.clone());
        Ok(text)
    }

    /// The accounts' readings, each spent that a turn ran out on since.
    pub(crate) async fn usage(&self, hub: &dyn Hub) -> Result<Vec<crate::UsageRecord>> {
        let read = self.0.usage.get_or_try_init(|| async {
            let docs = documents(hub, "doc.usage.account.").await?;
            let read = docs.into_iter().map(serde_json::from_value);
            anyhow::Ok(read.collect::<Result<Vec<_>, _>>()?)
        });
        allowance::since_turns(hub, read.await?.clone()).await
    }

    /// The task's row, for a step whose journal is loaded.
    pub(super) async fn row(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<Row>> {
        self.0.kept.row(hub, task).await
    }

    /// Read the slots and PR links that `state` holds into the snapshot.
    pub(super) async fn slots(&self, hub: &dyn Hub, s: &mut Snapshot) -> Result<&[(Task, Value)]> {
        let read = self.0.tasks.get_or_try_init(|| async {
            let docs = documents(hub, "doc.state.task.").await?;
            let task = |doc: Value| anyhow::Ok((Task::deserialize(&doc)?, doc));
            docs.into_iter().map(task).collect::<Result<Vec<_>>>()
        });
        let tasks = read.await?;
        for (task, doc) in tasks {
            if doc["slot"].is_object() {
                s.slots.insert(task.clone());
            }
            if let Some(n) = doc["pr"]["number"].as_u64() {
                s.task_prs.insert(task.clone(), n);
            }
        }
        Ok(tasks)
    }

    async fn pulls(&self, hub: &dyn Hub) -> Result<&[Open]> {
        let read = self.0.pulls.get_or_try_init(|| async {
            let mut open = Vec::new();
            for pr in documents(hub, "doc.state.pr.").await? {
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
            anyhow::Ok(open)
        });
        Ok(read.await?)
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
            .buffered(AHEAD);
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
        for pr in self.pulls(hub).await? {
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
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    fn seat(issue: u64, void: bool) -> Value {
        let mut binding = json!({"number":1,"host":"host-a","account":"worker-a",
            "model":"vendor/model-1","session":"s"});
        if void {
            binding["void"] = json!(true);
        }
        let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":issue});
        json!({"seat":worker,"repo":"demo","issue":issue,"bindings":[binding]})
    }

    /// The bridge voids the bind of 7, and answers or not. A pick after that has
    /// to see it, while what this message read of 8 stays as it was.
    #[tokio::test]
    async fn a_seat_is_read_again_once_its_bridge_was_asked() {
        for answered in [true, false] {
            let (hub, clock) = MemoryHub::scripted();
            hub.unit("coordinator", "coordinator", false);
            hub.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true,
                "request":[{"name":"req.bridge.bind","senders":["coordinator"]}]}));
            let bridge = hub.connect("bridge.host-a");
            let own = hub.connect("coordinator");
            let worker = |issue| {
                let repo = "demo".into();
                Task { repo, issue }.worker("impl")
            };
            let key = |issue| format!("doc.bridge.seat.worker.impl.demo.{issue}");
            let mut at = Vec::new();
            for issue in [7, 8] {
                let doc = seat(issue, false);
                at.push(bridge.doc_create(&key(issue), doc).await.unwrap());
            }
            let reading = Reading::default();
            let bound = |s: &Snapshot, issue| s.workers[&worker(issue)].current.is_some();
            let before = reading.seats(&own).await.unwrap();
            assert!(bound(&before, 7) && bound(&before, 8));

            let mut requests = bridge.requests("bridge").await.unwrap();
            let until = own.clock().now() + chrono::Duration::seconds(30);
            let request = hgl_ai_kit::Draft::new("req.bridge.bind", json!({"host":"host-a"}));
            let asked = worker(7);
            let ask = reading.ask_bridge(&own, &asked, request, until);
            let write = async {
                let request = requests.next().await.unwrap().unwrap();
                for (issue, at) in [7, 8].into_iter().zip(at) {
                    let doc = seat(issue, true);
                    bridge.doc_update(&key(issue), doc, at).await.unwrap();
                }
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
            let after = reading.seats(&own).await.unwrap();
            assert!(!bound(&after, 7), "{answered}");
            assert!(bound(&after, 8), "{answered}");
        }
    }
}
