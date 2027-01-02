//! What one message reads of the hub, once for all the tasks that it judges
//! (#4854). Each prefix is asked for at its first use, so a message that needs none
//! asks for none. The documents are held from message to message (`held.rs`), and
//! each use gets all that the hub had when it asked. The rest stands beside the hub:
//! what must be newest is asked of the hub itself.
//!
//! A refusal by an old reading does no harm, since what changed since comes with a
//! message of its own. Nothing takes new work back, so:
//!
//! - A reading ends, and the next use reads anew, where the pool moved by another
//!   hand, after each request that waits for an answer, and where a seat's
//!   document is seen to differ.
//! - New work goes out only by a reading that began after its task's journal was
//!   loaded, whether or not it takes a place. Else the task is judged again.
use super::claims::{Claimed, Claims, Offers};
use super::held::{Pulls, Questions, Seats, Sets, Tasks};
use super::*;
use crate::review_policy::PolicyDoc;
use hgl_ai_kit::HeldDocs;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::OnceCell;

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The rules at one revision, read once per reading and parsed once per revision.
pub(crate) struct RulesAt {
    pub revision: Revision,
    pub doc: Arc<Doc>,
    pub rules: Arc<Rules>,
}

/// What is kept from message to message.
#[derive(Clone, Default)]
pub struct Kept {
    pub(super) statuses: Arc<tokio::sync::Mutex<super::status::Statuses>>,
    /// What ended, and was not yet offered to what waits.
    pub(super) ends: Arc<tokio::sync::Mutex<super::ends::Ends>>,
    judged: Arc<Mutex<Judged>>,
    rows: Arc<Mutex<Rows>>,
    /// The last parsed rules document, kept across readings by revision.
    rules: Arc<Mutex<Option<Arc<RulesAt>>>>,
    /// Ids seen on record, grouped by task.
    pub(super) records: Arc<Mutex<super::record::Records>>,
    /// What the reviews of the tasks in hand claim.
    claims: Arc<Mutex<Claims>>,
    /// The reviews that are out, with what each was last routed by.
    pub(super) still: Arc<Mutex<BTreeMap<Task, super::still::Inputs>>>,
    /// Saves that the waiters index did not select.
    misses: Arc<Mutex<BTreeSet<Task>>>,
    /// The documents of the other units.
    pub(super) sets: Arc<Sets>,
    /// The EVT that the row of each task is known to have on record,
    /// if there is a row.
    noted: Arc<Mutex<BTreeMap<Task, Origin>>>,
}

/// How often a task was judged, for the tests. A read of the hub does not show it: most
/// of it goes by what is held in memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Judged {
    /// Reviews whose step was worked out to see whether they are due.
    pub planned: usize,
    /// Tasks that were routed.
    pub routed: usize,
    /// Picks of an account for a task in the queue.
    pub picked: usize,
    /// Reviews of other tasks in hand that were worked out for the places that a pick, or
    /// a review that is routed, has to leave them.
    pub claimed: usize,
}

/// The tasks' rows. Only the coordinator writes them, each with a save of the
/// pool, so they are good for one revision of it.
#[derive(Default)]
struct Rows {
    /// The pool's revision that they are good for.
    at: Option<Revision>,
    /// Whether every open task has a row here.
    whole: bool,
    /// Whether they were asked for since the copy began.
    asked: bool,
    /// The key of the row that the pool holds.
    pool: String,
    /// By the key of the archive.
    rows: BTreeMap<String, Arc<Row>>,
    /// The keys of those whose task has not ended.
    open: BTreeSet<String>,
    /// The open tasks by what they wait for.
    waiters: super::touch::Waiters,
}

impl Rows {
    fn put(&mut self, key: String, row: Arc<Row>) {
        let was = self
            .rows
            .get(&key)
            .filter(|_| self.open.contains(&key))
            .map(|row| row.waits())
            .unwrap_or_default();
        let now = if row.work.ended {
            BTreeSet::new()
        } else {
            row.waits()
        };
        self.waiters.put(&row.task, &was, &now);
        if row.work.ended {
            self.open.remove(&key);
        } else {
            self.open.insert(key.clone());
        }
        self.rows.insert(key, row);
    }
}

impl Kept {
    /// What was judged since the last call.
    pub fn take_judged(&self) -> Judged {
        std::mem::take(&mut lock(&self.judged))
    }

    pub(super) fn judges(&self, count: impl FnOnce(&mut Judged)) {
        count(&mut lock(&self.judged));
    }

    fn selected(&self, keys: &BTreeSet<super::touch::Key>) -> BTreeSet<Task> {
        lock(&self.rows).waiters.of(keys)
    }

    pub(super) fn touch_miss(&self, task: Task) {
        lock(&self.misses).insert(task);
    }

    /// The saves that the waiters index would have left out.
    pub fn touch_check(&self) -> Check {
        let misses = lock(&self.misses);
        if misses.is_empty() {
            return Check::ok("touch-misses", "none");
        }
        let tasks = misses
            .iter()
            .map(|task| format!("{}#{}", task.repo, task.issue))
            .collect::<Vec<_>>()
            .join(", ");
        Check::warn(
            "touch-misses",
            format!("saved but not selected: {tasks}"),
            "check the row's wait keys and the event's touched keys",
        )
    }

    /// Whether this process has seen to it that the task's row knows of this EVT.
    pub(super) fn noted(&self, task: &Task, evt: &Origin) -> bool {
        let noted = lock(&self.noted);
        noted.get(task).is_some_and(|known| known.same_evt(evt))
    }

    pub(super) fn note(&self, task: Task, evt: Origin) {
        lock(&self.noted).insert(task, evt);
    }

    /// The pool was read at this revision, with this row. If the copy is of
    /// another, another instance wrote. A copy that is not whole is filled here, so
    /// the first load reads open archives, or all archives for a legacy pool.
    async fn read(
        &self,
        hub: &dyn Hub,
        reads: usize,
        at: Revision,
        journal: &Journal,
    ) -> Result<()> {
        let row = &*journal.row;
        let before = {
            let kept = lock(&self.rows);
            if kept.at == Some(at) && (kept.whole || kept.asked) {
                return Ok(());
            }
            kept.at
        };
        let saved = row.saved;
        let mut row = Box::<Row>::deserialize(serde_json::to_value(row)?)?;
        row.saved = saved;
        // A row that cannot be read stops the steps that need every row (`rows`),
        // and not each message.
        let archived = Box::pin(archived(hub, reads, journal.open_archives.as_ref()))
            .await
            .ok();
        if lock(&self.rows).at == before {
            self.fill(at, row, archived);
            lock(&self.rows).asked = true;
        }
        Ok(())
    }

    /// The rules document, parsed once per revision across readings.
    async fn rules(&self, hub: &dyn Hub) -> Result<Option<Arc<RulesAt>>> {
        let Some(doc) = hub.doc_get(RULES).await? else {
            return Ok(None);
        };
        Ok(Some(self.parse_rules(doc)?))
    }

    fn parse_rules(&self, doc: Doc) -> Result<Arc<RulesAt>> {
        if let Some(known) = lock(&self.rules).clone()
            && known.revision == doc.revision
            && known.doc.created == doc.created
        {
            return Ok(known);
        }
        let doc = Arc::new(doc);
        let rules = Arc::new(rules_from(doc.clone())?);
        let read = Arc::new(RulesAt {
            revision: doc.revision,
            doc,
            rules,
        });
        *lock(&self.rules) = Some(read.clone());
        Ok(read)
    }

    /// The pool was saved over `before`, with this row as it now reads there.
    pub(super) fn saved(&self, before: Option<Revision>, at: Revision, row: Box<Row>) {
        if row.work.ended {
            self.drop_task(&row.task);
        }
        let mut kept = lock(&self.rows);
        if before.is_none() || kept.at != before {
            drop(kept);
            return self.fill(at, row, None);
        }
        kept.at = Some(at);
        kept.pool = Row::key(&row.task);
        let key = kept.pool.clone();
        kept.put(key, row.into());
    }

    /// Start anew from the pool row and the open archives, if available.
    fn fill(&self, at: Revision, row: Box<Row>, archived: Option<Vec<Arc<Row>>>) {
        let pool = Row::key(&row.task);
        let whole = archived.is_some();
        let mut kept = Rows {
            at: Some(at),
            whole,
            pool: pool.clone(),
            ..Rows::default()
        };
        for row in archived.into_iter().flatten() {
            kept.put(Row::key(&row.task), row);
        }
        // It is newer than its archived copy.
        kept.put(pool, row.into());
        *lock(&self.rows) = kept;
    }

    /// The row of each task that has not ended, the pool's first, if all open rows are
    /// here for this revision.
    fn open(&self, at: Revision) -> Option<Vec<Arc<Row>>> {
        let kept = lock(&self.rows);
        if !kept.whole || kept.at != Some(at) {
            return None;
        }
        let own = kept.open.get(&kept.pool);
        let others = kept.open.iter().filter(|key| **key != kept.pool);
        let keys = own.into_iter().chain(others);
        Some(keys.map(|key| kept.rows[key].clone()).collect())
    }

    async fn refresh_rows(&self, hub: &dyn Hub, reads: usize) -> Result<Option<Revision>> {
        let Some(doc) = hub.doc_get(KEY).await? else {
            return Ok(None);
        };
        let at = doc.revision;
        {
            let kept = lock(&self.rows);
            if kept.whole && kept.at == Some(at) {
                return Ok(Some(at));
            }
        }
        let journal: Journal = crate::evidence::decode(hub, doc.value).await?;
        let archived = archived(hub, reads, journal.open_archives.as_ref()).await?;
        self.fill(at, journal.row.saved(doc.created), Some(archived));
        Ok(Some(at))
    }

    /// The row of each task that has not ended, and the pool revision that they are
    /// of.
    pub(super) async fn rows(
        &self,
        hub: &dyn Hub,
        reads: usize,
    ) -> Result<Option<(Vec<Arc<Row>>, Revision)>> {
        let Some(at) = self.refresh_rows(hub, reads).await? else {
            return Ok(None);
        };
        let rows = self.open(at).context("pool moved during selection")?;
        Ok(Some((rows, at)))
    }

    /// The open tasks waiting on `keys`, and the pool revision that they are of.
    pub(super) async fn waiters(
        &self,
        hub: &dyn Hub,
        reads: usize,
        keys: &BTreeSet<super::touch::Key>,
    ) -> Result<Option<(BTreeSet<Task>, Revision)>> {
        let Some(at) = self.refresh_rows(hub, reads).await? else {
            return Ok(None);
        };
        let kept = lock(&self.rows);
        ensure!(
            kept.whole && kept.at == Some(at),
            "pool moved during selection"
        );
        Ok(Some((kept.waiters.of(keys), at)))
    }

    /// The row of a task, as the pool read or saved last has it.
    async fn row(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<Row>> {
        let key = Row::key(task);
        let at = {
            let kept = lock(&self.rows);
            if let Some(row) = kept.rows.get(&key) {
                return Ok(row.clone());
            }

            kept.at
        };
        let row: Arc<Row> = Row::look(hub, task).await?.into();
        let mut kept = lock(&self.rows);
        // A save during the read can have replaced it.
        if at.is_some() && kept.at == at {
            // A lookup of a task with no archive returns a synthetic row.
            // Only a pool save can make it a member.
            kept.rows.insert(key, row.clone());
        }
        Ok(row)
    }
}

/// A missing index means a legacy pool. Never treat a failed listing as empty.
async fn archived(
    hub: &dyn Hub,
    reads: usize,
    open: Option<&BTreeSet<Task>>,
) -> Result<Vec<Arc<Row>>> {
    let docs = match open {
        // The prefix also holds every task that ended, so only these are read.
        Some(tasks) => documents(hub, tasks.iter().map(Row::key).collect(), reads).await?,
        None => hub.doc_list("doc.coordinator.task.", reads).await?,
    };
    let mut rows = Vec::new();
    for doc in docs {
        let archive: Archive = crate::evidence::decode(hub, doc.value).await?;
        ensure!(
            Row::key(&archive.row.task) == doc.name,
            "wrong archived task"
        );
        rows.push(archive.row.saved(doc.created).into());
    }
    Ok(rows)
}

/// The seat documents, and the places that they show.
pub(super) struct Seated {
    docs: HeldDocs,
    seats: Arc<Seats>,
}

impl Seated {
    /// The documents of this task by their keys, in order.
    pub fn of(&self, task: &Task) -> impl Iterator<Item = (&String, &Value)> {
        let keys = self.seats.keys(task);
        keys.filter_map(move |key| Some((key, &self.docs.get(key)?.value)))
    }

    /// The same documents, each as it is held until it changes.
    pub fn held(&self, task: &Task) -> Vec<Arc<Doc>> {
        let keys = self.seats.keys(task);
        keys.filter_map(|key| self.docs.get(key).cloned()).collect()
    }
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
    /// Seconds before a retry wait record wakes its task for another look.
    wait_look_seconds: usize,
    /// Counts the loads of a journal and the beginnings of a reading.
    step: u64,
    /// The step at which the reading in hand began, once it is used.
    began: Option<u64>,
    /// The pool's revision, as this message read or saved it last.
    pool: Option<Revision>,
    /// Last rules document seen in this message, preserved across `end()` so
    /// wait-record writes after a bind do not re-read `doc.rules.rules`.
    last_rules: Option<Arc<RulesAt>>,
    once: Arc<Once>,
}

impl Default for Current {
    fn default() -> Self {
        let tuning = crate::Tuning::default();
        Self {
            document_reads: tuning.document_reads,
            wait_look_seconds: tuning.wait_look_seconds,
            step: 0,
            began: None,
            pool: None,
            last_rules: None,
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
    seats: OnceCell<Arc<Seated>>,
    tasks: OnceCell<Arc<Tasks>>,
    pulls: OnceCell<Arc<Pulls>>,
    questions: OnceCell<Arc<Questions>>,
    rules: Mutex<Option<Option<Arc<RulesAt>>>>,
    texts: Mutex<BTreeMap<Task, Arc<Text>>>,
    usage: OnceCell<Vec<crate::UsageRecord>>,
    served: OnceCell<BTreeMap<String, allowance::Offered>>,
    /// The policy of the newest rules that a pick went by.
    review_policy: Mutex<Option<Arc<PolicyDoc>>>,
    /// Cached snapshot of the four retry lists, invalidated when any list is written.
    retries: Mutex<Option<Arc<again::RetryLists>>>,
    /// Tasks whose wait record was already cleared in this reading.
    cleared_waits: Mutex<BTreeSet<Task>>,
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
                wait_look_seconds: tuning.wait_look_seconds,
                ..Current::default()
            })),
        }
    }

    /// Documents to ask for at once.
    pub(super) fn document_reads(&self) -> usize {
        lock(&self.state).document_reads
    }

    /// Seconds before a retry wait record wakes its task for another look.
    pub(crate) fn wait_look_seconds(&self) -> usize {
        lock(&self.state).wait_look_seconds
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
    pub(super) async fn loaded(
        &self,
        hub: &dyn Hub,
        pool: Option<(Revision, &mut Journal)>,
    ) -> Result<u64> {
        if let Some((at, journal)) = pool {
            self.pool_at(at);
            let reads = self.document_reads();
            self.kept.read(hub, reads, at, journal).await?;
            if journal.open_archives.is_none() {
                let kept = lock(&self.kept.rows);
                if kept.at == Some(at) && kept.whole {
                    journal.open_archives = Some(
                        kept.open
                            .iter()
                            .filter(|key| **key != kept.pool)
                            .map(|key| kept.rows[key].task.clone())
                            .collect(),
                    );
                }
            }
        }
        let mut state = lock(&self.state);
        state.step += 1;
        Ok(state.step)
    }

    /// Reservations for a read-only decision from the rows in hand.
    pub(super) async fn reservations(&self, hub: &dyn Hub) -> Result<Option<Journal>> {
        let doc = hub.doc_get(KEY).await?.context("missing task pool")?;
        if lock(&self.state).pool != Some(doc.revision) {
            // Let Journal::load refresh the reading and the rows together.
            return Ok(None);
        }
        let mut journal: Journal = crate::evidence::decode(hub, doc.value).await?;
        journal.reading = self.clone();
        Ok(Some(journal))
    }

    /// This message saved the pool.
    pub(super) fn saved(&self, before: Option<Revision>, at: Revision, row: Box<Row>) {
        lock(&self.state).pool = Some(at);
        self.kept.saved(before, at, row);
    }

    pub(super) fn selected(&self, keys: &BTreeSet<super::touch::Key>) -> BTreeSet<Task> {
        self.kept.selected(keys)
    }

    /// The open tasks waiting on `keys`, and the pool revision that they are of.
    pub(super) async fn waiters(
        &self,
        hub: &dyn Hub,
        keys: &BTreeSet<super::touch::Key>,
    ) -> Result<Option<(BTreeSet<Task>, Revision)>> {
        let read = self.kept.waiters(hub, self.document_reads(), keys).await?;
        if let Some((_, at)) = &read {
            self.pool_at(*at);
        }
        Ok(read)
    }

    /// The row of each task that has not ended, and the pool revision that they are
    /// of.
    pub(super) async fn rows(&self, hub: &dyn Hub) -> Result<Option<(Vec<Arc<Row>>, Revision)>> {
        let read = self.kept.rows(hub, self.document_reads()).await?;
        if let Some((_, at)) = &read {
            self.pool_at(*at);
        }
        Ok(read)
    }

    pub(super) async fn seat_documents(&self, hub: &dyn Hub) -> Result<Arc<Seated>> {
        let once = self.once();
        let read = once.seats.get_or_try_init(|| async {
            let (seats, docs) = self.kept.sets.seats.newest(hub).await?;
            anyhow::Ok(Arc::new(Seated { docs, seats }))
        });
        Ok(read.await?.clone())
    }

    /// The seats that the bridges have on record: of each task with a worker that is
    /// not cleared, and of the named ones. A cleared worker of another task takes no
    /// place, and is left out.
    pub(super) async fn seats(&self, hub: &dyn Hub, named: &[&Task]) -> Result<Snapshot> {
        let mut s = self.seat_documents(hub).await?.seats.snapshot(named);
        let once = self.once();
        let read = once.served.get_or_try_init(|| async {
            let (served, _) = self.kept.sets.served.newest(hub).await?;
            anyhow::Ok(served.seats())
        });
        s.serves.clone_from(read.await?);
        Ok(s)
    }

    /// The tasks that the bridges show with a worker that is not cleared.
    pub(crate) async fn with_worker(&self, hub: &dyn Hub) -> Result<BTreeSet<Task>> {
        Ok(self.seat_documents(hub).await?.seats.with_worker())
    }

    /// A seat's document was read by itself. If the reading has another, it is old.
    pub(super) fn seen(&self, key: &str, doc: Option<&Value>) {
        let mut state = lock(&self.state);
        let seats = state.once.seats.get();
        if seats.is_some_and(|seats| seats.docs.get(key).map(|d| &d.value) != doc) {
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

    /// Every open question to the owner.
    pub(crate) async fn questions(&self, hub: &dyn Hub) -> Result<Arc<Questions>> {
        let once = self.once();
        let read = once.questions.get_or_try_init(|| async {
            let (open, _) = self.kept.sets.questions.newest(hub).await?;
            anyhow::Ok(open)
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
            let (usage, _) = self.kept.sets.usage.newest(hub).await?;
            anyhow::Ok(usage.records())
        });
        allowance::since_turns(hub, read.await?.clone()).await
    }

    /// The task's row, for a step whose journal is loaded.
    pub(super) async fn row(&self, hub: &dyn Hub, task: &Task) -> Result<Arc<Row>> {
        self.kept.row(hub, task).await
    }

    pub(super) async fn task_docs(&self, hub: &dyn Hub) -> Result<Arc<Tasks>> {
        let once = self.once();
        let read = once.tasks.get_or_try_init(|| async {
            let (tasks, _) = self.kept.sets.tasks.newest(hub).await?;
            anyhow::Ok(tasks)
        });
        Ok(read.await?.clone())
    }

    /// Read the slots that `state` holds into the snapshot, and the PR links of the
    /// tasks that can count in it.
    pub(super) async fn slots(&self, hub: &dyn Hub, s: &mut Snapshot) -> Result<Arc<Tasks>> {
        let tasks = self.task_docs(hub).await?;
        s.slots.extend(tasks.slots().iter().cloned());
        let workers = s.workers.keys().chain(s.pending.keys());
        let counted: BTreeSet<_> = workers.map(|w| &w.task).chain(&s.slots).collect();
        for task in counted {
            if let Some(n) = tasks.pull(task) {
                s.task_prs.insert(task.clone(), n);
            }
        }
        Ok(tasks)
    }

    async fn pulls(&self, hub: &dyn Hub) -> Result<Arc<Pulls>> {
        let once = self.once();
        let read = once.pulls.get_or_try_init(|| async {
            let (pulls, _) = self.kept.sets.pulls.newest(hub).await?;
            anyhow::Ok(pulls)
        });
        Ok(read.await?.clone())
    }

    /// How this task stands, with its places in the snapshot. A note that waits
    /// behind a hold starts no turn. The bridge writes a turn in the seat's document
    /// before the end of its note, so that document is read again after the note.
    pub(super) async fn stand(
        &self,
        hub: &dyn Hub,
        row: &Row,
        s: &Snapshot,
        rules: &Rules,
    ) -> Result<Stand> {
        let worker = row.task.worker("impl");
        // A control seat's work shows in no worker's document.
        let Some(bound) = s.bindings(&worker).last() else {
            return Ok(Stand::Works);
        };
        if s.at_work(&row.task) {
            return Ok(Stand::Works);
        }
        if row.waits_for_review() {
            return Ok(Stand::Asked);
        }
        let login = bound.account.as_deref();
        if rules.dispatch_hold.covers(&worker, &bound.host, login) {
            return Ok(Stand::Parked);
        }
        let key = closing::doc_key(&worker.seat())?;
        let seats = self.seat_documents(hub).await?;
        let doc = seats.docs.get(&key).map_or(&Value::Null, |d| &d.value);
        if row.open_note(hub, doc).await?.is_some() {
            return Ok(Stand::Works);
        }
        let mut now = Snapshot::default();
        if let Some(doc) = hub.doc_get(&key).await? {
            now.take(&key, &doc.value);
        }
        now.set_aside(&row.task, &row.work.prior, row.reopened());
        Ok(if now.at_work(&row.task) {
            Stand::Works
        } else {
            Stand::Parked
        })
    }

    /// The review policy of this revision of the rules, and whether it is read only now.
    async fn policy(&self, hub: &dyn Hub, rules: &Doc) -> Result<(Arc<PolicyDoc>, bool)> {
        let once = self.once();
        let known = lock(&once.review_policy).clone();
        if let Some(known) = known.filter(|p| p.revision() == rules.revision.0) {
            return Ok((known, false));
        }
        let read = Arc::new(PolicyDoc::verified(hub, rules).await?);
        *lock(&once.review_policy) = Some(read.clone());
        Ok((read, true))
    }

    /// The rules for this reading if published, read once per reading and parsed
    /// once per revision. Does not advance `began`, which tracks when the seats
    /// and questions snapshot was read relative to `Journal::load`.
    pub(crate) async fn rules_opt(&self, hub: &dyn Hub) -> Result<Option<Arc<RulesAt>>> {
        let once = lock(&self.state).once.clone();
        if let Some(read) = lock(&once.rules).clone() {
            return Ok(read);
        }
        let read = self.kept.rules(hub).await?;
        if let Some(rules) = &read {
            lock(&self.state).last_rules = Some(rules.clone());
        }
        *lock(&once.rules) = Some(read.clone());
        Ok(read)
    }

    /// Rules for deriving wait limits without forcing an extra hub read after
    /// `end()` in the same message.
    pub(crate) async fn rules_for_wait(&self, hub: &dyn Hub) -> Option<Arc<RulesAt>> {
        if let Some(rules) = lock(&self.state).last_rules.clone() {
            return Some(rules);
        }
        self.rules_opt(hub).await.ok().flatten()
    }

    /// Earliest future retry entry for `task`, reading the four retry lists at
    /// most once per reading (until invalidated).
    pub(crate) async fn retry_for(
        &self,
        hub: &dyn Hub,
        task: &Task,
        now: Time,
    ) -> Result<Option<again::Retry>> {
        let once = lock(&self.state).once.clone();
        let cached = lock(&once.retries).clone();
        let lists = match cached {
            Some(lists) => lists,
            None => {
                let lists = Arc::new(again::RetryLists::read(hub).await?);
                *lock(&once.retries) = Some(lists.clone());
                lists
            }
        };
        Ok(lists.for_task(task, now))
    }

    /// Drop the cached retry lists after writing to one of them.
    pub(crate) fn invalidate_retries(&self) {
        let once = lock(&self.state).once.clone();
        *lock(&once.retries) = None;
    }

    pub(crate) fn wait_cleared(&self, task: &Task) -> bool {
        let once = lock(&self.state).once.clone();
        lock(&once.cleared_waits).contains(task)
    }

    pub(crate) fn mark_wait_cleared(&self, task: &Task) {
        let once = lock(&self.state).once.clone();
        lock(&once.cleared_waits).insert(task.clone());
    }

    pub(crate) fn unmark_wait_cleared(&self, task: &Task) {
        let once = lock(&self.state).once.clone();
        lock(&once.cleared_waits).remove(task);
    }

    /// A newer rules document was read directly (such as by `inputs::check`).
    /// Keep it for the rest of this reading, or clear the cached copy if it
    /// cannot be parsed so the next caller reads and reports it.
    pub(super) fn seen_rules(&self, doc: Doc) {
        let once = lock(&self.state).once.clone();
        let next = self.kept.parse_rules(doc).ok().map(Some);
        if let Some(Some(rules)) = &next {
            lock(&self.state).last_rules = Some(rules.clone());
        }
        *lock(&once.rules) = next;
    }

    /// The rules for this reading, read once per reading and parsed once per revision.
    pub(crate) async fn rules(&self, hub: &dyn Hub) -> Result<Arc<RulesAt>> {
        self.rules_opt(hub).await?.context("no rules document")
    }

    /// The rules for a pick, with the review policy of the same revision at hand
    /// for the claims. A write while that is read can have changed a claim, so
    /// the reading ends and both are read again.
    pub(super) async fn pick_rules(&self, hub: &dyn Hub) -> Result<Arc<RulesAt>> {
        loop {
            let read = self.rules(hub).await?;
            if read.rules.review.is_none() {
                return Ok(read);
            }
            let (_, new) = self.policy(hub, &read.doc).await?;
            if !new {
                return Ok(read);
            }
            let now = self.kept.rules(hub).await?.context("no rules document")?;
            if now.revision == read.revision && now.doc.created == read.doc.created {
                return Ok(read);
            }
            self.end();
        }
    }

    pub(super) async fn restore(
        &self,
        hub: &dyn Hub,
        current: &Task,
        s: &mut Snapshot,
        rules: &Rules,
        review: Option<(&crate::LandingSettings, crate::Tuning)>,
    ) -> Result<()> {
        self.restore_with_policy(hub, current, s, rules, review, None)
            .await
    }

    pub(super) async fn restore_with_policy(
        &self,
        hub: &dyn Hub,
        current: &Task,
        s: &mut Snapshot,
        rules: &Rules,
        review: Option<(&crate::LandingSettings, crate::Tuning)>,
        policy: Option<&routing::inputs::PolicyAt<'_>>,
    ) -> Result<()> {
        // A bridge can clear a worker long after its task landed. Restore the
        // task's end marker and its own writers before counting its bindings.
        let mut ends = BTreeMap::new();
        let tasks: BTreeSet<_> = s
            .workers
            .keys()
            .chain(s.pending.keys())
            .map(|w| &w.task)
            .chain(&s.slots)
            .cloned()
            .collect();
        let docs = if review.is_some() && rules.uses_labels() {
            let docs = self.task_docs(hub).await?;
            let row = self.row(hub, current).await?;
            if let Some(labels) = docs.labels(current, row.label_place(hub).await?) {
                s.labels.insert(current.clone(), labels);
            }
            Some(docs)
        } else {
            None
        };
        let others = tasks.into_iter().filter(|task| task != current);
        let mut rows = futures::stream::iter(others)
            .map(|task| async move { self.row(hub, &task).await })
            .buffered(self.document_reads());
        while let Some(row) = rows.next().await {
            let row = row?;
            let task = row.task.clone();
            if let Some(docs) = &docs
                && let Some(labels) = docs.labels(&task, row.label_place(hub).await?)
            {
                s.labels.insert(task.clone(), labels);
            }
            let mut work = row.work.clone();
            if let Some(history) = s.tasks.remove(&task) {
                work.writers.extend(history.writers);
            }
            s.set_aside(&task, &work.prior, row.reopened());
            work.control = row.control(s);
            ends.insert(task.clone(), row);
            s.tasks.insert(task, work);
        }
        for task in s.in_hand().into_iter().filter(|task| task != current) {
            let stand = self.stand(hub, &ends[&task], s, rules).await?;
            s.stands.insert(task, stand);
        }
        if let Some((landing, tuning)) = review.filter(|_| rules.review.is_some()) {
            let mut own = None;
            let mut mains = BTreeMap::new();
            // Nobody waits for them meanwhile: another pick works out its own.
            let mut claims = std::mem::take(&mut *lock(&self.kept.claims));
            claims.by(rules, landing, tuning);
            for task in s.in_hand().into_iter().filter(|task| task != current) {
                let row = &ends[&task];
                let known = claims.of.remove(&task);
                let known = known.filter(|known| Arc::ptr_eq(&known.row, row));
                let mut judged = known.is_none();
                let known = known.unwrap_or_else(|| Claimed::new(row, rules, landing));
                let known = claims.of.entry(task.clone()).or_insert(known);
                let Some(candidate) = &known.candidate else {
                    if judged {
                        self.kept.judges(|j| j.claimed += 1);
                    }
                    continue;
                };
                // Claims and the pick must use the same policy, even across
                // a rules edit in a pass that shares this reading.
                let doc = match (policy, &rules.doc) {
                    (Some(at), _) => Some(at.get(hub).await?),
                    (None, Some(rules)) => {
                        if own.is_none() {
                            own = Some(self.policy(hub, rules).await?.0);
                        }
                        own.as_deref()
                    }
                    (None, None) => None,
                };
                let Some(doc) = doc else {
                    s.review_offers.insert(task, BTreeMap::new());
                    continue;
                };
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    mains.entry(task.repo.clone())
                {
                    entry.insert(hub.doc_get(&routing::main_key(&task.repo)?).await?);
                }
                let main = mains[&task.repo]
                    .as_ref()
                    .and_then(|d| d.value["main"].as_str());
                let same = |o: &&Offers| o.hold(doc, main, s, &task);
                let offers = if let Some(kept) = known.offers.as_ref().filter(same) {
                    kept.offers.clone()
                } else {
                    judged = true;
                    // It gets no more of the snapshot than what it is kept by.
                    let own = s.alone(&task);
                    let by = (rules, landing, tuning);
                    let offers =
                        routing::review_claim_offers(row, candidate.clone(), &own, by, doc, main);
                    known.offers = Offers::new(doc, main, own, &offers);
                    offers
                };
                if judged {
                    self.kept.judges(|j| j.claimed += 1);
                }
                s.review_offers.insert(task, offers);
            }
            claims
                .of
                .retain(|task, _| task == current || ends.contains_key(task));
            // By rules with no revision nothing is kept.
            if rules.doc.is_some() {
                *lock(&self.kept.claims) = claims;
            }
        }
        let task_links: BTreeMap<_, _> = s
            .task_prs
            .iter()
            .map(|(task, &pr)| ((task.repo.as_str(), pr), task))
            .collect();
        let mut today = None;
        for pr in self.pulls(hub).await?.open() {
            // State can be behind the end that made this room. Its link can
            // be on the task document alone while the PR still looks open.
            let task = pr
                .task
                .as_ref()
                .or_else(|| task_links.get(&(pr.repo.as_str(), pr.number)).copied());
            if let (Some(task), Some(folded)) = (task, pr.folded) {
                if !ends.contains_key(task) {
                    ends.insert(task.clone(), self.row(hub, task).await?);
                }
                let evt = match today {
                    Some(evt) => evt,
                    None => *today.insert(Origin::today(hub).await?),
                };
                if ends[task].closing.released(pr.number, folded, &evt) {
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
    use hgl_ai_kit::hub::Result as HubResult;
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};
    use hgl_ai_kit::{Draft, SendReceipt};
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
        let s = reading.seats(hub, &[]).await.unwrap();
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

    /// The first load of the pool brings the rows that are out of it. The list leaves
    /// out those of the tasks that ended, which a look by task still finds.
    #[tokio::test]
    async fn the_list_of_the_rows_is_of_the_open_tasks_and_is_read_at_the_first_load() {
        let (_hub, _, [_, own], reading) = read().await;
        let load = async || {
            let loaded = Journal::load(&own, &reading, &task(7), None, 1).await;
            loaded.unwrap()
        };
        let archive = async |issue: u64, ended: bool| {
            let mut row = Row::new(&task(issue));
            row.work.ended = ended;
            let doc = json!({"revision":1,"row":row});
            own.doc_create(&Row::key(&task(issue)), doc).await.unwrap();
        };
        let issues = async || {
            let (rows, _) = reading.rows(&own).await.unwrap().unwrap();
            rows.iter().map(|r| r.task.issue).collect::<Vec<_>>()
        };
        archive(8, true).await;
        archive(9, false).await;
        let (j, rev) = load().await;
        j.save(&own, rev).await.unwrap();
        let (mut j, rev) = load().await;
        // The pool has not moved, so only another listing would show this one.
        archive(10, false).await;
        assert_eq!(issues().await, [7, 9]);
        assert!(reading.row(&own, &task(8)).await.unwrap().work.ended);
        j.row.work.ended = true;
        j.save(&own, rev).await.unwrap();
        assert_eq!(issues().await, [9]);

        // A new instance uses the saved membership. Looking up an ended
        // or missing task cannot put either in the list.
        let cold = Reading::default();
        let open = async || {
            let (rows, _) = cold.rows(&own).await.unwrap().unwrap();
            rows.iter().map(|r| r.task.issue).collect::<Vec<_>>()
        };
        assert_eq!(open().await, [9]);
        assert!(cold.row(&own, &task(8)).await.unwrap().work.ended);
        cold.row(&own, &task(11)).await.unwrap();
        assert_eq!(open().await, [9]);

        // Rotate the ended pool row out and reopen the archived task.
        let (mut j, rev) = Journal::load(&own, &cold, &task(8), None, 1).await.unwrap();
        assert!(j.row.work.ended);
        j.row.work.ended = false;
        j.save(&own, rev).await.unwrap();
        assert_eq!(issues().await, [8, 9]);
        assert!(reading.row(&own, &task(7)).await.unwrap().work.ended);
    }

    /// A hub with batch reads, optionally allowing `doc_get` too.
    struct Batch {
        hub: MemoryClient,
        lists: Mutex<Vec<String>>,
        gets: Option<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl Hub for Batch {
        fn identity(&self) -> &str {
            self.hub.identity()
        }
        fn host(&self) -> Option<&str> {
            self.hub.host()
        }
        fn clock(&self) -> Arc<dyn hgl_ai_kit::Clock> {
            self.hub.clock()
        }
        async fn doc_list(&self, prefix: &str, reads: usize) -> HubResult<Vec<Doc>> {
            lock(&self.lists).push(prefix.to_owned());
            self.hub.doc_list(prefix, reads).await
        }
        async fn publish(&self, _: Draft) -> HubResult<SendReceipt> {
            unreachable!()
        }
        async fn send_note(&self, _: &str, _: Draft) -> HubResult<SendReceipt> {
            unreachable!()
        }
        async fn send_note_to(&self, _: &hgl_ai_kit::Seat, _: Draft) -> HubResult<SendReceipt> {
            unreachable!()
        }
        async fn request(&self, _: Draft, _: hgl_ai_kit::Time) -> HubResult<Answer> {
            unreachable!()
        }
        async fn requests(&self, _: &str) -> HubResult<hgl_ai_kit::Deliveries> {
            unreachable!()
        }
        async fn pass(&self, _: &Message, _: &str) -> HubResult<SendReceipt> {
            unreachable!()
        }
        async fn answer(&self, _: &Message, _: Value) -> HubResult<()> {
            unreachable!()
        }
        async fn consume(&self, _: &str, _: &[String]) -> HubResult<hgl_ai_kit::Deliveries> {
            unreachable!()
        }
        async fn fetch(&self, _: &str) -> HubResult<Option<Message>> {
            unreachable!()
        }
        async fn settled(&self, _: &str, _: &str, _: &hgl_ai_kit::Place) -> HubResult<bool> {
            unreachable!()
        }
        async fn doc_get(&self, name: &str) -> HubResult<Option<Doc>> {
            let Some(gets) = &self.gets else {
                unreachable!()
            };
            lock(gets).push(name.to_owned());
            self.hub.doc_get(name).await
        }
        async fn doc_get_at(&self, _: &str, _: Revision) -> HubResult<Option<Doc>> {
            unreachable!()
        }
        async fn doc_create(&self, _: &str, _: Value) -> HubResult<Revision> {
            unreachable!()
        }
        async fn doc_update(&self, _: &str, _: Value, _: Revision) -> HubResult<Revision> {
            unreachable!()
        }
        async fn doc_watch(&self, _: &str) -> HubResult<hgl_ai_kit::Revisions> {
            unreachable!()
        }
        async fn doc_keys(&self, _: &str) -> HubResult<Vec<String>> {
            unreachable!()
        }
    }

    /// A listing for a legacy pool gives every row, or none if one is not as its key says.
    /// It is one list, with no document read apart.
    #[tokio::test]
    async fn a_listing_with_a_row_under_another_key_is_refused() {
        let (_hub, _, [_, own], _) = read().await;
        let batch = Batch {
            hub: own.clone(),
            lists: Mutex::default(),
            gets: None,
        };
        let archive = async |at: u64, of: u64| {
            let doc = json!({"revision":1,"row":Row::new(&task(of))});
            own.doc_create(&Row::key(&task(at)), doc).await.unwrap();
        };
        archive(8, 8).await;
        archive(9, 9).await;
        let rows = archived(&batch, 2, None).await.unwrap();
        let issues: Vec<_> = rows.iter().map(|r| r.task.issue).collect();
        assert_eq!(issues, [8, 9]);
        archive(10, 11).await;
        let refused = archived(&batch, 2, None).await.err().unwrap();
        assert_eq!(refused.to_string(), "wrong archived task");
        assert_eq!(*lock(&batch.lists), ["doc.coordinator.task."; 2]);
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
            trigger_in: None,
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

    /// Rules are read once per reading and parsed once per revision across readings.
    #[tokio::test]
    async fn rules_are_read_once_per_reading_and_parsed_once_per_revision() {
        let (hub, _, [_, own], reading) = read().await;
        hub.unit("rules", "rules", false);
        let writer = hub.connect("rules");
        let rev1 = writer
            .doc_create(RULES, json!({"tasks_in_hand": 2}))
            .await
            .unwrap();
        let counting = Batch {
            hub: own,
            lists: Mutex::default(),
            gets: Some(Mutex::default()),
        };
        let reads = || lock(counting.gets.as_ref().unwrap()).len();

        let first = reading.rules(&counting).await.unwrap();
        let second = reading.rules(&counting).await.unwrap();
        assert_eq!(reads(), 1);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.revision, rev1);
        assert_eq!(first.rules.tasks_in_hand, Some(2));

        // Ending the reading reads the hub again, but reuses the parsed Rules at the same revision.
        reading.end();
        let same = reading.rules(&counting).await.unwrap();
        assert_eq!(reads(), 2);
        assert!(Arc::ptr_eq(&first, &same));
        assert!(Arc::ptr_eq(&first.rules, &same.rules));

        // A write during a reading stays hidden until the reading ends, then parses anew.
        let rev2 = writer
            .doc_update(RULES, json!({"tasks_in_hand": 4}), rev1)
            .await
            .unwrap();
        let still = reading.rules(&counting).await.unwrap();
        assert_eq!(reads(), 2);
        assert_eq!(still.revision, rev1);

        reading.end();
        let next = reading.rules(&counting).await.unwrap();
        assert_eq!(reads(), 3);
        assert_eq!(next.revision, rev2);
        assert_eq!(next.rules.tasks_in_hand, Some(4));
        assert!(!Arc::ptr_eq(&first.rules, &next.rules));
    }

    /// Caching a synthetic or non-whole archived row via `row()` must not prevent
    /// `Rows::put` from indexing its keys in `waiters` once `saved()` makes it open.
    #[tokio::test]
    async fn unindexed_row_lookup_is_indexed_in_waiters_once_saved() {
        use super::super::touch::Key;

        let (_hub, _, [_, own], reading) = read().await;
        // Seed the pool with task 7 so `kept.at` is `Some(_)`, without making `kept.whole` true.
        let (j, rev) = Journal::load(&own, &reading, &task(7), None, 1)
            .await
            .unwrap();
        j.save(&own, rev).await.unwrap();

        // 1. Missing task: `row()` caches a synthetic `Row::new` (`ended == false`) without
        // inserting it into `open` or `waiters`.
        let missing = task(11);
        assert!(!reading.row(&own, &missing).await.unwrap().work.ended);
        assert!(
            !reading
                .selected(&BTreeSet::from([Key::Fold(missing.clone())]))
                .contains(&missing)
        );
        assert!(
            !reading
                .selected(&BTreeSet::from([Key::any_rule()]))
                .contains(&missing)
        );

        let (mut j, rev) = Journal::load(&own, &reading, &missing, None, 1)
            .await
            .unwrap();
        assert_eq!(rev, Some(Revision(1)));
        j.row.wants_room = true;
        let rev = j.save(&own, rev).await.unwrap();
        for key in [Key::any_rule(), Key::Fold(missing.clone()), Key::Hand] {
            assert!(
                reading
                    .selected(&BTreeSet::from([key.clone()]))
                    .contains(&missing),
                "synthetic task missing from waiters for {key:?}"
            );
        }

        // 2. Non-whole archive lookup: archive task 12 after `kept` has `whole == false`,
        // look it up via `row()`, then save it into the pool.
        let archived_task = task(12);
        let mut archived_row = Row::new(&archived_task);
        archived_row.wants_room = true;
        own.doc_create(
            &Row::key(&archived_task),
            json!({"revision": 1, "row": archived_row}),
        )
        .await
        .unwrap();
        // Reset `kept` to a non-whole state at the current pool revision by saving task 11 anew.
        let fresh = Reading::default();
        fresh.saved(None, rev, Box::new(Row::new(&missing)));
        assert!(fresh.row(&own, &archived_task).await.unwrap().wants_room);
        assert!(
            !fresh
                .selected(&BTreeSet::from([Key::Hand]))
                .contains(&archived_task)
        );
        let mut saved_row = Row::new(&archived_task);
        saved_row.wants_room = true;
        fresh.saved(Some(rev), Revision(rev.0 + 1), Box::new(saved_row));
        for key in [Key::any_rule(), Key::Fold(archived_task.clone()), Key::Hand] {
            assert!(
                fresh
                    .selected(&BTreeSet::from([key.clone()]))
                    .contains(&archived_task),
                "non-whole archived task missing from waiters for {key:?}"
            );
        }
    }
}
