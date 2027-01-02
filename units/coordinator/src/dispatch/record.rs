//! Ids seen on record, kept in memory so that a route that checks an earlier
//! decision or note asks the hub once (#8563). Each entry holds a digest of
//! `kind`, `about` and `body`; a miss asks the hub as before, and the end of a
//! task drops its entries.
use super::reading::lock;
use super::*;
use hgl_ai_kit::{About, Draft, SendReceipt};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug)]
struct Entry {
    seq: u64,
    sender: String,
    v: u32,
    recipient: Option<Seat>,
    /// SHA-256 digest of `kind`, `about` and `body`.
    digest: [u8; 32],
}

impl Entry {
    fn of(m: &Message) -> Result<Self> {
        Ok(Self {
            seq: m.place.seq,
            sender: m.env.sender.clone(),
            v: m.env.v,
            recipient: m.env.recipient(),
            digest: digest(&m.env.kind, &m.env.about, &m.body)?,
        })
    }

    fn matches(&self, sender: &str, v: u32, to: Option<&Seat>, want: &[u8; 32]) -> bool {
        self.sender == sender
            && self.v == v
            && to.is_none_or(|seat| self.recipient.as_ref() == Some(seat))
            && self.digest == *want
    }
}

fn digest(kind: &str, about: &Option<About>, body: &Value) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    let part = |h: &mut Sha256, bytes: &[u8]| {
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(bytes);
    };
    part(&mut h, kind.as_bytes());
    part(&mut h, &serde_json::to_vec(about)?);
    part(&mut h, &serde_json::to_vec(body)?);
    Ok(h.finalize().into())
}

fn task_of(about: &Option<About>) -> Option<Task> {
    let about = about.as_ref()?;
    Some(Task {
        repo: about.repo.clone()?,
        issue: about.issue?,
    })
}

/// Ids seen on record, grouped by task so the end of a task drops its entries.
#[derive(Default)]
pub(super) struct Records {
    by_id: BTreeMap<String, Entry>,
    by_task: BTreeMap<Task, Vec<String>>,
}

impl Records {
    fn insert(&mut self, id: String, task: Task, entry: Entry) {
        if self.by_id.insert(id.clone(), entry).is_none() {
            self.by_task.entry(task).or_default().push(id);
        }
    }

    fn drop_task(&mut self, task: &Task) {
        if let Some(ids) = self.by_task.remove(task) {
            for id in ids {
                self.by_id.remove(&id);
            }
        }
    }
}

/// Outcome of checking whether a draft's id is on record.
pub(super) enum Record {
    /// On record with the same content, at this place.
    Same(u64),
    /// On record under this id with other content, sender, version or recipient.
    Other,
    /// Not on record yet.
    Absent,
}

impl Kept {
    /// Place of `draft` if its id is already on record with the same content.
    /// Fails if another message is on record under that id.
    pub(super) async fn on_record(&self, hub: &dyn Hub, draft: &Draft) -> Result<Option<u64>> {
        self.on_record_as(hub, draft, None, "review routing id already used")
            .await
    }

    /// The same for a note to `to` (or an event when `to` is `None`).
    pub(super) async fn on_record_to(
        &self,
        hub: &dyn Hub,
        draft: &Draft,
        to: Option<&Seat>,
    ) -> Result<Option<u64>> {
        self.on_record_as(hub, draft, to, "review routing id already used")
            .await
    }

    /// The same, with the caller's error text on a conflicting id.
    pub(super) async fn on_record_as(
        &self,
        hub: &dyn Hub,
        draft: &Draft,
        to: Option<&Seat>,
        used: &'static str,
    ) -> Result<Option<u64>> {
        match self.check_record(hub, draft, to).await? {
            Record::Same(seq) => Ok(Some(seq)),
            Record::Other => bail!("{used}"),
            Record::Absent => Ok(None),
        }
    }

    /// Check whether `draft` is on record without failing on a mismatch.
    pub(super) async fn check_record(
        &self,
        hub: &dyn Hub,
        draft: &Draft,
        to: Option<&Seat>,
    ) -> Result<Record> {
        let id = draft.id.as_deref().context("missing routing id")?;
        let want = digest(&draft.kind, &draft.about, &draft.body)?;
        if let Some(entry) = lock(&self.records).by_id.get(id).cloned() {
            return Ok(if entry.matches(hub.identity(), draft.v, to, &want) {
                Record::Same(entry.seq)
            } else {
                Record::Other
            });
        }
        let Some(m) = hub.fetch(id).await? else {
            return Ok(Record::Absent);
        };
        let entry = Entry::of(&m)?;
        let same = entry.matches(hub.identity(), draft.v, to, &want);
        if same && let Some(task) = task_of(&m.env.about) {
            lock(&self.records).insert(m.env.id, task, entry.clone());
        }
        Ok(if same {
            Record::Same(entry.seq)
        } else {
            Record::Other
        })
    }

    /// Whether an id is on record, without checking its content.
    pub(super) async fn has_record(&self, hub: &dyn Hub, id: &str) -> Result<bool> {
        if lock(&self.records).by_id.contains_key(id) {
            return Ok(true);
        }
        let Some(m) = hub.fetch(id).await? else {
            return Ok(false);
        };
        if m.env.sender == hub.identity()
            && let Some(task) = task_of(&m.env.about)
        {
            let entry = Entry::of(&m)?;
            lock(&self.records).insert(m.env.id, task, entry);
        }
        Ok(true)
    }

    /// Publish an event and remember it when the hub stored this copy.
    pub(super) async fn publish(&self, hub: &dyn Hub, draft: Draft) -> Result<SendReceipt> {
        let receipt = hub.publish(draft.clone()).await?;
        if !receipt.duplicate && draft.id.is_some() {
            self.remember(hub, &draft, None, receipt.place.seq)?;
        }
        Ok(receipt)
    }

    /// Remember a draft that was just stored on record at `seq`.
    pub(super) fn remember(
        &self,
        hub: &dyn Hub,
        draft: &Draft,
        to: Option<&Seat>,
        seq: u64,
    ) -> Result<()> {
        let Some(id) = draft.id.clone() else {
            return Ok(());
        };
        let Some(task) = task_of(&draft.about) else {
            return Ok(());
        };
        let entry = Entry {
            seq,
            sender: hub.identity().to_owned(),
            v: draft.v,
            recipient: to.cloned(),
            digest: digest(&draft.kind, &draft.about, &draft.body)?,
        };
        lock(&self.records).insert(id, task, entry);
        Ok(())
    }

    /// Drop the entries kept for a task that has ended.
    pub(super) fn drop_task(&self, task: &Task) {
        lock(&self.records).drop_task(task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::Result as HubResult;
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting {
        hub: MemoryClient,
        fetches: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Hub for Counting {
        fn identity(&self) -> &str {
            self.hub.identity()
        }
        fn host(&self) -> Option<&str> {
            self.hub.host()
        }
        fn clock(&self) -> Arc<dyn hgl_ai_kit::Clock> {
            self.hub.clock()
        }
        async fn publish(&self, draft: Draft) -> HubResult<SendReceipt> {
            self.hub.publish(draft).await
        }
        async fn send_note(&self, inbox: &str, draft: Draft) -> HubResult<SendReceipt> {
            self.hub.send_note(inbox, draft).await
        }
        async fn send_note_to(&self, seat: &Seat, draft: Draft) -> HubResult<SendReceipt> {
            self.hub.send_note_to(seat, draft).await
        }
        async fn request(&self, draft: Draft, until: Time) -> HubResult<Answer> {
            self.hub.request(draft, until).await
        }
        async fn requests(&self, subject: &str) -> HubResult<hgl_ai_kit::Deliveries> {
            self.hub.requests(subject).await
        }
        async fn pass(&self, m: &Message, to: &str) -> HubResult<SendReceipt> {
            self.hub.pass(m, to).await
        }
        async fn answer(&self, m: &Message, body: Value) -> HubResult<()> {
            self.hub.answer(m, body).await
        }
        async fn consume(
            &self,
            durable: &str,
            kinds: &[String],
        ) -> HubResult<hgl_ai_kit::Deliveries> {
            self.hub.consume(durable, kinds).await
        }
        async fn fetch(&self, id: &str) -> HubResult<Option<Message>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.hub.fetch(id).await
        }
        async fn settled(&self, id: &str, d: &str, p: &Place) -> HubResult<bool> {
            self.hub.settled(id, d, p).await
        }
        async fn doc_get(&self, name: &str) -> HubResult<Option<Doc>> {
            self.hub.doc_get(name).await
        }
        async fn doc_get_at(&self, name: &str, rev: Revision) -> HubResult<Option<Doc>> {
            self.hub.doc_get_at(name, rev).await
        }
        async fn doc_create(&self, name: &str, v: Value) -> HubResult<Revision> {
            self.hub.doc_create(name, v).await
        }
        async fn doc_update(&self, name: &str, v: Value, rev: Revision) -> HubResult<Revision> {
            self.hub.doc_update(name, v, rev).await
        }
        async fn doc_watch(&self, name: &str) -> HubResult<hgl_ai_kit::Revisions> {
            self.hub.doc_watch(name).await
        }
        async fn doc_keys(&self, prefix: &str) -> HubResult<Vec<String>> {
            self.hub.doc_keys(prefix).await
        }
    }

    fn task(issue: u64) -> Task {
        Task {
            repo: "demo".into(),
            issue,
        }
    }

    fn draft(id: &str, issue: u64, reason: &str) -> Draft {
        Draft::new("evt.coordinator.decision", json!({"reason":reason}))
            .v(2)
            .id(id)
            .about(About {
                repo: Some("demo".into()),
                issue: Some(issue),
                ..Default::default()
            })
    }

    #[tokio::test]
    async fn an_id_seen_on_record_is_not_fetched_again_until_its_task_ends() {
        let (hub, _) = MemoryHub::scripted();
        hub.unit("coordinator", "coordinator", false);
        hub.rights(&json!({"unit":"coordinator","identity":"coordinator",
            "publish":["evt.coordinator.decision"]}));
        let client = Counting {
            hub: hub.connect("coordinator"),
            fetches: AtomicUsize::new(0),
        };
        let kept = Kept::default();
        let d7 = draft("dec-7", 7, "ok");
        let d8 = draft("dec-8", 8, "ok");

        // A miss asks the hub and caches nothing.
        assert_eq!(kept.on_record(&client, &d7).await.unwrap(), None);
        assert_eq!(client.fetches.load(Ordering::SeqCst), 1);

        // Publish through raw hub so the first check fetches and caches it.
        let seq7 = client.hub.publish(d7.clone()).await.unwrap().place.seq;
        assert_eq!(kept.on_record(&client, &d7).await.unwrap(), Some(seq7));
        assert_eq!(client.fetches.load(Ordering::SeqCst), 2);
        // The second check uses the kept entry without asking the hub.
        assert_eq!(kept.on_record(&client, &d7).await.unwrap(), Some(seq7));
        assert_eq!(client.fetches.load(Ordering::SeqCst), 2);
        assert!(kept.has_record(&client, "dec-7").await.unwrap());
        assert_eq!(client.fetches.load(Ordering::SeqCst), 2);

        // Different content under the same id is caught from the digest without a fetch.
        let other = draft("dec-7", 7, "changed");
        assert!(kept.on_record(&client, &other).await.is_err());
        assert_eq!(client.fetches.load(Ordering::SeqCst), 2);

        // Publish via `Kept::publish` remembers without fetching.
        let seq8 = kept.publish(&client, d8.clone()).await.unwrap().place.seq;
        assert_eq!(kept.on_record(&client, &d8).await.unwrap(), Some(seq8));
        assert_eq!(client.fetches.load(Ordering::SeqCst), 2);

        // Ending task 7 drops its entries alone.
        kept.drop_task(&task(7));
        assert_eq!(kept.on_record(&client, &d8).await.unwrap(), Some(seq8));
        assert_eq!(client.fetches.load(Ordering::SeqCst), 2);
        assert_eq!(kept.on_record(&client, &d7).await.unwrap(), Some(seq7));
        assert_eq!(client.fetches.load(Ordering::SeqCst), 3);
    }
}
