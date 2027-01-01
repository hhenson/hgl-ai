//! The texts that a search reads, in memory (design/v3/9-chat.md, "Search"): every thread
//! whole and the lines of the day. They are read at the start, beside the service, and a search waits
//! for that. A thread that the unit
//! writes is read again before the next search ([`Noted`]), also one that another instance of
//! the unit wrote ([`Index::refresh`]), and the days, which unit state writes, are followed by a
//! watch.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures::StreamExt;
use hgl_ai_kit::{Check, Doc, HeldDocs, Hub, HubError, Time, hub};
use serde_json::{Value, json};

use crate::{
    acts::Acts,
    kept::{self, Records},
    model::{Thread, check_id, day_title, derived, message_id},
    over::{Layer, Over},
    schema,
    settings::Live,
    store::{self, Error},
    text::fold,
};

const DAY: &str = "doc.state.day.";

/// A thread, and its texts as they are compared.
pub struct Entry {
    /// Whole, and each message has an id.
    pub thread: Thread,
    /// Each time at which something was said, decided or changed in it, and the version of
    /// the index that had it first: a search that goes on sees the thread at the place
    /// where the search began.
    pub moments: BTreeMap<String, u64>,
    /// What has no place of its own: the title, the question, the answer.
    pub head: String,
    /// Each message, and each decision's line.
    pub said: Vec<String>,
    pub decided: Vec<String>,
}

impl Entry {
    fn new(mut thread: Thread, version: u64, before: Option<Entry>) -> Self {
        for (n, m) in (thread.older..).zip(&mut thread.messages) {
            // Its number never changes, so nor does the id made from it.
            m.id.get_or_insert_with(|| message_id(&thread.id, n));
        }
        let t = &thread;
        let mut moments = before.map(|e| e.moments).unwrap_or_default();
        let at = t.messages.iter().map(|m| &m.at);
        let at = at.chain(t.decisions.iter().map(|d| &d.at));
        let at = at.chain(t.changes.iter().map(|c| &c.at));
        for at in at.chain([&t.created_at]) {
            moments.entry(at.clone()).or_insert(version);
        }
        let mut head = vec![&t.title, &t.id, &t.context, &t.question];
        head.extend(&t.issue);
        for o in &t.options {
            head.extend([&o.line, &o.consequence]);
        }
        head.extend([&t.reason, &t.example]);
        let answer = t.answer.as_ref().map(|a| t.answer_content(a, usize::MAX));
        head.extend(&answer);
        // A phrase does not go from one to the next.
        let head: Vec<_> = head.into_iter().map(|s| fold(s)).collect();
        Self {
            head: head.join("\n"),
            said: t.messages.iter().map(|m| fold(&m.body)).collect(),
            decided: t.decisions.iter().map(|d| fold(&d.line)).collect(),
            moments,
            thread,
        }
    }
}

/// One line of a day.
pub struct Line {
    pub at: String,
    /// The same one always, for the order of lines of one time.
    pub id: String,
    pub repo: Option<String>,
    /// As the result has it, with its day.
    pub value: Value,
    pub text: String,
}

fn lines(day: &str, doc: &Value) -> Vec<Line> {
    let all = doc["lines"].as_array().into_iter().flatten();
    all.map(|line| {
        let mut value = line.clone();
        value["day"] = json!(day);
        let word = |field: &str| line[field].as_str();
        let repo = word("repo");
        let number = |field: &str| Some(format!("{}#{}", repo?, line[field].as_u64()?));
        let words = ["kind", "text", "repo", "unit", "version", "key"].map(word);
        let words = words.into_iter().flatten().map(str::to_owned);
        let words: Vec<_> = words
            .chain(number("issue"))
            .chain(number("pr"))
            .map(|s| fold(&s))
            .collect();
        Line {
            at: word("at").unwrap_or_default().to_owned(),
            id: format!("l{}", &derived("line", &line.to_string())[..16]),
            repo: repo.map(str::to_owned),
            value,
            text: words.join("\n"),
        }
    })
    .collect()
}

impl Held {
    /// The thread that has the decision `id`.
    pub fn decided_in(&self, id: &str) -> Option<String> {
        let mut threads = self.threads.values().map(|e| &e.thread);
        let there = threads.find(|t| t.decision(id).is_some());
        there.map(|t| t.id.clone())
    }
}

/// [`store::show_checked`] with the record of `seen`.
async fn held_thread(
    hub: &dyn Hub,
    seen: &HeldDocs,
    id: &str,
) -> store::Result<Option<(Thread, Option<String>)>> {
    let Some(doc) = seen.get(&format!("{}{id}", store::THREAD)) else {
        return Ok(None);
    };
    match kept::now(hub, doc).await? {
        Some(doc) => store::checked(hub, doc, id).await.map(Some),
        None => Ok(None),
    }
}

/// What is held.
#[derive(Default)]
pub struct Held {
    pub version: u64,
    pub threads: BTreeMap<String, Entry>,
    pub days: BTreeMap<String, Vec<Line>>,
    /// Written since they were read.
    touched: BTreeSet<String>,
    /// The one of them that is read now. It is still here where that was given up in the middle.
    reading: Option<String>,
    /// The records as they were at the last [`Index::refresh`].
    seen: HeldDocs,
    /// The threads and days that cannot be read, with why.
    unread: BTreeMap<String, String>,
    /// Why the days are not followed.
    lost: Option<String>,
    /// The slowest search since the last check.
    slowest: Option<Duration>,
}

pub struct Index {
    /// Of this start of the unit: a search does not go on in the next.
    pub boot: String,
    held: Mutex<Held>,
    records: Arc<Records>,
    /// One reads the threads at a time, so that who comes back from it has all of them.
    one: tokio::sync::Mutex<()>,
    /// Whether the days were looked for since the start, found or not.
    looked: tokio::sync::watch::Sender<bool>,
    /// Whether every thread was read since the start, and why not yet where the last try failed.
    whole: tokio::sync::watch::Sender<bool>,
    late: tokio::sync::watch::Sender<Option<String>>,
    /// A search waits for that.
    wanted: tokio::sync::Notify,
    /// The cards of the same threads, which are read for themselves.
    pub(crate) acts: Acts,
    /// The days read so far, for a test to wait on.
    days: tokio::sync::watch::Sender<u64>,
}

impl Index {
    pub fn new(now: Time) -> Self {
        static STARTS: AtomicU64 = AtomicU64::new(0);
        let n = STARTS.fetch_add(1, Ordering::Relaxed);
        let start = format!("{}.{}.{n}", now.timestamp_micros(), std::process::id());
        let records = Arc::<Records>::default();
        Self {
            boot: derived("start", &start)[..8].to_owned(),
            held: Mutex::default(),
            acts: Acts::new(records.clone()),
            records,
            one: tokio::sync::Mutex::default(),
            looked: tokio::sync::watch::Sender::new(false),
            whole: tokio::sync::watch::Sender::new(false),
            late: tokio::sync::watch::Sender::default(),
            wanted: tokio::sync::Notify::new(),
            days: tokio::sync::watch::Sender::new(0),
        }
    }

    pub fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read every thread. One that cannot be read is named and left out.
    pub async fn load(&self, hub: &dyn Hub) -> store::Result<()> {
        let names = hub.doc_keys(store::THREAD).await?;
        let ids = names.iter().filter_map(|n| n.strip_prefix(store::THREAD));
        self.held().touched.extend(ids.map(String::from));
        self.catch_up(hub).await
    }

    /// The records as they are now, and which of them were written since the last look.
    async fn look(&self, hub: &dyn Hub) -> store::Result<HeldDocs> {
        let mut seen = self.held().seen.clone();
        let news = self.records.threads.news(hub, &mut seen).await?;
        let mut held = self.held();
        held.touched.extend(news);
        held.seen = seen.clone();
        Ok(seen)
    }

    /// Read again each thread that was written since, by whichever instance of the unit. Where this
    /// fails or is given up, the next goes on with those that are left. It writes nothing.
    pub async fn refresh(&self, hub: &dyn Hub) -> store::Result<()> {
        let _one = self.one.lock().await;
        let seen = self.look(hub).await?;
        self.read_touched(hub, Some(&seen)).await
    }

    /// The first read of every thread. Each that lacks its projects gets them before.
    async fn first(&self, hub: &dyn Hub) -> store::Result<()> {
        let seen = {
            let _one = self.one.lock().await;
            self.look(hub).await?
        };
        store::find_projects(hub, &seen).await?;
        // With what that wrote.
        self.refresh(hub).await
    }

    /// Read every thread after the start, again and again until it is done: after a while, or at once
    /// where a search waits for it. This task alone writes for it.
    pub async fn read_threads(&self, hub: &dyn Hub, live: &Live) {
        while let Err(e) = self.first(hub).await {
            tracing::warn!("not every thread is read yet: {e}");
            self.late.send_replace(Some(e.to_string()));
            let clock = hub.clock();
            let wait = live.effective(hub).await.days_again();
            tokio::select! {
                () = clock.until(clock.now() + wait) => {}
                () = self.wanted.notified() => {}
            }
        }
        self.late.send_replace(None);
        self.whole.send_replace(true);
    }

    /// Whether every thread was read since the start.
    pub(crate) fn is_whole(&self) -> bool {
        *self.whole.borrow()
    }

    /// Why the last try to read every thread failed, until one is done.
    pub(crate) fn late(&self) -> Option<String> {
        self.late.borrow().clone()
    }

    /// Wait until a try to read every thread has failed.
    pub async fn failed(&self) {
        let mut late = self.late.subscribe();
        // The sender is this index's own.
        let _ = late.wait_for(Option::is_some).await;
    }

    /// Bring all that a search reads up to date. After a start this waits for the first read of it,
    /// which [`Self::read_threads`] does.
    pub async fn ready(&self, hub: &dyn Hub) -> store::Result<()> {
        if !self.is_whole() {
            self.wanted.notify_one();
        }
        for done in [&self.looked, &self.whole] {
            // The sender is this index's own.
            let _ = done.subscribe().wait_for(|done| *done).await;
        }
        self.refresh(hub).await
    }

    /// Read again the threads that this instance has written since. One that the hub does not give is
    /// read the next time.
    pub async fn catch_up(&self, hub: &dyn Hub) -> store::Result<()> {
        let _one = self.one.lock().await;
        self.read_touched(hub, None).await
    }

    /// Read each thread that was written since: its record from `seen`, all records as they are
    /// now, or else from the hub.
    async fn read_touched(&self, hub: &dyn Hub, seen: Option<&HeldDocs>) -> store::Result<()> {
        loop {
            // Taken out before it is read: a write meanwhile puts it back.
            let id = {
                let mut held = self.held();
                let left = held.reading.take();
                held.touched.extend(left);
                let Some(id) = held.touched.pop_first() else {
                    return Ok(());
                };
                held.reading = Some(id.clone());
                id
            };
            let read = match seen {
                None => store::show_checked(hub, &id).await,
                Some(seen) => held_thread(hub, seen, &id).await,
            };
            let mut held = self.held();
            held.unread.remove(&id);
            held.version += 1;
            let version = held.version;
            match read {
                Ok(Some((t, flaw))) => {
                    // It is searched all the same.
                    if let Some(why) = flaw {
                        held.unread.insert(id.clone(), why);
                    }
                    let before = held.threads.remove(&id);
                    held.threads.insert(id, Entry::new(t, version, before));
                }
                Ok(None) => {
                    held.threads.remove(&id);
                }
                Err(Error::Hub(HubError::Invalid(why))) => {
                    tracing::warn!(thread = id, %why, "a thread is not searched");
                    held.threads.remove(&id);
                    held.unread.insert(id, why);
                }
                Err(Error::Refused(_)) => {
                    held.threads.remove(&id);
                    let why = store::no_key(&id);
                    held.unread.insert(id, why);
                }
                // It stays the one that is read.
                Err(e) => return Err(e),
            }
            held.reading = None;
        }
    }

    fn day(&self, doc: Doc) {
        let day = doc.name.strip_prefix(DAY).unwrap_or(&doc.name).to_owned();
        let mut held = self.held();
        held.unread.remove(&day);
        held.days.remove(&day);
        if !doc.is_deleted() {
            if schema::accepts("doc.state.day.v1", &doc.value) && doc.value["day"] == day {
                let lines = lines(&day, &doc.value);
                held.days.insert(day, lines);
            } else {
                held.unread.insert(day, "not a doc.state.day.v1".into());
            }
        }
        drop(held);
        self.days.send_modify(|n| *n += 1);
    }

    /// Read every day. With none on the hub there are no lines.
    pub async fn read_days(&self, hub: &dyn Hub) -> hub::Result<()> {
        let names = hub.doc_keys(DAY).await?;
        let mut there = BTreeSet::new();
        for name in names {
            if let Some(doc) = hub.doc_get(&name).await? {
                there.extend(name.strip_prefix(DAY).map(String::from));
                self.day(doc);
            }
        }
        // Gone while no watch was open.
        self.held().days.retain(|day, _| there.contains(day));
        Ok(())
    }

    async fn watch_days(&self, hub: &dyn Hub) -> hub::Result<()> {
        let read = self.read_days(hub).await;
        self.looked.send_replace(true);
        read?;
        let mut watch = hub.doc_watch_all(DAY).await?;
        self.held().lost = None;
        while let Some(doc) = watch.next().await {
            self.day(doc?);
        }
        Ok(())
    }

    /// Follow the days for good. A watch that ends is begun again.
    pub async fn follow_days(&self, hub: &dyn Hub, live: &Live) {
        loop {
            let why = match self.watch_days(hub).await {
                Ok(()) => "the watch ended".into(),
                Err(e) => e.to_string(),
            };
            tracing::warn!(%why, "the lines of the day are not followed");
            self.held().lost = Some(why);
            let clock = hub.clock();
            let wait = live.effective(hub).await.days_again();
            clock.until(clock.now() + wait).await;
        }
    }

    /// Wait until `n` documents of days were read since the start.
    pub async fn days_read(&self, n: u64) {
        let mut days = self.days.subscribe();
        // The sender is this index's own.
        let _ = days.wait_for(|read| *read >= n).await;
    }

    pub fn took(&self, time: Duration) {
        let mut held = self.held();
        held.slowest = held.slowest.max(Some(time));
    }

    /// The slowest search since the last check, and the texts that are held.
    pub fn checks(&self, slow: Duration) -> [Check; 2] {
        let mut held = self.held();
        let time = match held.slowest.take() {
            None => Check::ok("search", "no search since the last check"),
            Some(time) => {
                let said = format!(
                    "the slowest search since the last check took {} ms (a warning from {} ms)",
                    time.as_millis(),
                    slow.as_millis()
                );
                match time < slow {
                    true => Check::ok("search", said),
                    false => Check::warn(
                        "search",
                        said,
                        "report a search that stays slow, or raise owner.find_slow_ms in the rules",
                    ),
                }
            }
        };
        let lines: usize = held.days.values().map(Vec::len).sum();
        let mut said = format!(
            "{} threads and {lines} lines of {} days are searched",
            held.threads.len(),
            held.days.len()
        );
        let mut wrong = Vec::new();
        if !self.is_whole() {
            let left = held.touched.len() + usize::from(held.reading.is_some());
            match self.late() {
                None => said.push_str("; the threads are still being read after the start"),
                Some(why) => {
                    wrong.push(format!("not every thread is read yet, {left} left: {why}"))
                }
            }
        }
        // A thread before a day: it stops the landings.
        let first = held.unread.iter();
        if let Some((name, why)) = first.min_by_key(|(name, _)| day_title(name).is_some()) {
            let n = held.unread.len();
            wrong.push(format!("{n} cannot be read, first {name}: {why}"));
        }
        if let Some(why) = &held.lost {
            wrong.push(format!("the lines of the day are not followed: {why}"));
        }
        let texts = match wrong.is_empty() {
            true => Check::ok("texts", said),
            false => {
                said.push_str(&format!("; {}", wrong.join("; ")));
                let fix = "the days and the threads after a start are read again by themselves, and \
                           unit state corrects a day; for a thread the detail says what to do";
                Check::warn("texts", said, fix)
            }
        };
        [time, texts]
    }
}

/// The hub as the unit writes to it: each thread that a write is of is read again before
/// the next search. It is noted before the write, whose outcome can stay unknown. The cards
/// are counted again at once, so for them it is noted after the write.
pub struct Noted<'a> {
    hub: &'a dyn Hub,
    index: &'a Arc<Index>,
}

/// `doc.owner.<kind>.<thread>`, and more tokens for what is kept beside a record.
fn thread_of(name: &str) -> Option<&str> {
    let key = name.strip_prefix("doc.owner.")?;
    key.split('.').nth(1).filter(|id| check_id(id).is_ok())
}

impl<'a> Noted<'a> {
    pub fn over(hub: &'a dyn Hub, index: &'a Arc<Index>) -> Over<Self> {
        Over(Self { hub, index })
    }
}

#[async_trait]
impl Layer for Noted<'_> {
    fn hub(&self) -> &dyn Hub {
        self.hub
    }

    async fn keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        self.index.records.keys(self.hub, prefix).await
    }

    async fn before(&self, _what: &str, name: &str, _value: &Value) -> usize {
        if let Some(id) = thread_of(name) {
            self.index.held().touched.insert(id.to_owned());
        }
        0
    }

    fn after(&self, _write: usize, name: &str, _done: bool) {
        if let Some(id) = thread_of(name) {
            self.index.acts.touch(id);
        }
    }
}
