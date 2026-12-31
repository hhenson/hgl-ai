//! The texts that a search reads, in memory (design/v3/9-chat.md, "Search"): every thread
//! whole and the lines of the day. They are read at the start. A thread that the unit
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
use hgl_ai_kit::{
    Answer, Check, Clock, Deliveries, Doc, Draft, EventStep, Held as HeldSet, HeldDocs, Hub,
    HubError, Message, Place, Revision, Seat, SendReceipt, Time, hub,
};
use serde_json::{Value, json};

use crate::{
    acts::Acts,
    kept::Records,
    model::{Thread, check_id, day_title, derived, message_id},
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

/// What is held.
#[derive(Default)]
pub struct Held {
    pub version: u64,
    pub threads: BTreeMap<String, Entry>,
    pub days: BTreeMap<String, Vec<Line>>,
    /// Written since they were read.
    touched: BTreeSet<String>,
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

    /// Read again each thread whose record was written since, by whichever instance of the unit,
    /// and what [`Self::catch_up`] reads.
    pub async fn refresh(&self, hub: &dyn Hub) -> store::Result<()> {
        let mut seen = self.held().seen.clone();
        let news = self.records.threads.news(hub, &mut seen).await?;
        {
            let mut held = self.held();
            held.touched.extend(news);
            held.seen = seen;
        }
        self.catch_up(hub).await
    }

    /// Read again the threads that this instance has written since. One that the hub does not give is
    /// read the next time.
    pub async fn catch_up(&self, hub: &dyn Hub) -> store::Result<()> {
        loop {
            // Taken out before it is read: a write meanwhile puts it back.
            let Some(id) = self.held().touched.pop_first() else {
                return Ok(());
            };
            let read = store::show_checked(hub, &id).await;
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
                Err(e) => {
                    held.touched.insert(id);
                    return Err(e);
                }
            }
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
        self.read_days(hub).await?;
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
            clock.until(clock.now() + live.refresh().days_again()).await;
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
                        "report a search that stays slow, or raise find_slow_ms in [owner.tuning]",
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
                let fix = "the days come back by themselves, and unit state corrects one; for a \
                           thread the detail says what to do";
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
    pub hub: &'a dyn Hub,
    pub index: &'a Arc<Index>,
}

/// `doc.owner.<kind>.<thread>`, and more tokens for what is kept beside a record.
fn thread_of(name: &str) -> Option<&str> {
    name.split('.').nth(3).filter(|id| check_id(id).is_ok())
}

impl Noted<'_> {
    fn note(&self, name: &str) {
        if let Some(id) = thread_of(name) {
            self.index.held().touched.insert(id.to_owned());
        }
    }

    fn wrote(&self, name: &str) {
        if let Some(id) = thread_of(name) {
            self.index.acts.touch(id);
        }
    }
}

#[async_trait]
impl Hub for Noted<'_> {
    fn identity(&self) -> &str {
        self.hub.identity()
    }

    fn host(&self) -> Option<&str> {
        self.hub.host()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }

    async fn publish(&self, event: Draft) -> hub::Result<SendReceipt> {
        self.hub.publish(event).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> hub::Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> hub::Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }

    async fn request(&self, request: Draft, until: Time) -> hub::Result<Answer> {
        self.hub.request(request, until).await
    }

    async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
        self.hub.requests(unit).await
    }

    async fn pass(&self, request: &Message, host: &str) -> hub::Result<SendReceipt> {
        self.hub.pass(request, host).await
    }

    async fn answer(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.hub.answer(request, body).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }

    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.hub.fetch(id).await
    }

    async fn events_tail(&self) -> hub::Result<Place> {
        self.hub.events_tail().await
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> hub::Result<EventStep> {
        self.hub.event_next(filters, after, through).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.hub.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        self.hub.doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
        self.note(name);
        let done = self.hub.doc_create(name, value).await;
        self.wrote(name);
        done
    }

    async fn doc_update(
        &self,
        name: &str,
        value: Value,
        revision: Revision,
    ) -> hub::Result<Revision> {
        self.note(name);
        let done = self.hub.doc_update(name, value, revision).await;
        self.wrote(name);
        done
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> hub::Result<()> {
        self.note(name);
        let done = self.hub.doc_delete(name, revision).await;
        self.wrote(name);
        done
    }

    async fn doc_watch(&self, name: &str) -> hub::Result<hgl_ai_kit::Revisions> {
        self.hub.doc_watch(name).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> hub::Result<hgl_ai_kit::Revisions> {
        self.hub.doc_watch_all(prefix).await
    }

    async fn doc_hold(&self, prefix: &str) -> hub::Result<HeldSet> {
        self.hub.doc_hold(prefix).await
    }

    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
}
