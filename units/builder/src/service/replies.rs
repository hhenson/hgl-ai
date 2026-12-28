//! The hub keeps one reply per subject. Replace artifact bytes once taken or once the
//! inbox's wait and grace period end (hgl-ai#3940).
use super::*;
use futures::stream::FuturesUnordered;
use hgl_ai_kit::{
    Revision, Time,
    hub::{self, ReplyTarget},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const GONE: &str = "this piece was taken, or its asker's wait has ended: ask with a new id";
const LATE: &str = "late: received after its until";
const CLEANUP: &str = "doc.builder.taken-artifact.";
const RESERVE: &str = "doc.builder.taken-artifact.reserve.";

type Ask = (String, String); // Sender and request ID.
type Job = (String, String, String); // Shard, ask, inbox.

#[derive(Clone)]
struct Inbox {
    hub: Bus,
    saved: Pending,
    confirmed: bool,
    saving: bool,
    taken: bool,
}

#[derive(Default)]
struct Piece {
    inboxes: HashMap<String, Inbox>,
}

#[derive(Default)]
struct Pieces {
    active: HashMap<Ask, Piece>,
    gone: HashMap<Ask, Time>,
    swept: bool,
}

#[derive(Default)]
pub(super) struct Replies {
    pieces: Mutex<Pieces>,
    changed: tokio::sync::Notify,
    // A queued value tells the current job to check the journal again.
    cleaning: Mutex<HashMap<Job, Option<bool>>>,
    pub(super) freed: tokio::sync::watch::Sender<u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    until: Time,
    forget_after: Time,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    host: String,
    until: Time,
    target: ReplyTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registered_at: Option<Time>,
}

impl Pending {
    fn new(host: &str, request: &Message) -> hub::Result<Self> {
        Ok(Self {
            host: host.to_owned(),
            until: request.env.until.expect("a tracked reply has a deadline"),
            target: request.reply_target()?,
            registered_at: None,
        })
    }

    fn subject(&self) -> &str {
        self.target.subject()
    }
}

struct Registration<'a> {
    worker: &'a Journal,
    hub: &'a Bus,
    ask: &'a Ask,
    saved: Option<Pending>,
    prior: Option<Pending>,
    confirmed: bool,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        // Keep the last observed durable version when a renewal may have failed.
        // Expiry checks the journal again before replacing it.
        let prior = self.prior.take().filter(|_| !self.confirmed);
        let confirmed = self.confirmed || prior.is_some();
        if let Some(saved) = prior.or_else(|| self.saved.take()) {
            self.worker
                .track(self.hub, self.ask.clone(), saved, confirmed);
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Cleanup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed: Option<Marker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    active: BTreeMap<String, Pending>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, Pending>,
}

impl Cleanup {
    fn closed(&self, subject: &str, now: Time) -> bool {
        self.closed
            .as_ref()
            .is_some_and(|marker| marker.until > now)
            || self.pending.contains_key(subject)
    }

    fn reserved(&self, subject: &str, now: Time) -> bool {
        self.closed
            .as_ref()
            .is_some_and(|marker| marker.forget_after > now)
            || self.pending.contains_key(subject)
    }

    fn keep(&self, now: Time, reserve: bool) -> bool {
        !self.active.is_empty()
            || !self.pending.is_empty()
            || self
                .closed
                .as_ref()
                .is_some_and(|m| reserve || m.forget_after > now)
    }

    fn close(&mut self, until: Option<Time>, skew: std::time::Duration, now: Time) -> bool {
        let Some(until) = until else {
            return false;
        };
        let forget_after = until + skew;
        if forget_after <= now {
            return false;
        }
        if let Some(marker) = &mut self.closed {
            let changed = until > marker.until || forget_after > marker.forget_after;
            marker.until = marker.until.max(until);
            marker.forget_after = marker.forget_after.max(forget_after);
            changed
        } else {
            self.closed = Some(Marker {
                until,
                forget_after,
            });
            true
        }
    }
}

type Shard = BTreeMap<String, Cleanup>;

fn keep_newest(inboxes: &mut BTreeMap<String, Pending>, saved: Pending) -> bool {
    if inboxes
        .get(saved.subject())
        .is_some_and(|current| current.until >= saved.until)
    {
        return false;
    }
    inboxes.insert(saved.subject().to_owned(), saved);
    true
}

#[derive(Clone, Default)]
struct Take {
    until: Option<Time>,
    inboxes: BTreeMap<String, Pending>,
    marker: Option<Marker>,
}

impl Take {
    fn one(saved: Pending) -> Self {
        Self {
            until: Some(saved.until),
            inboxes: [(saved.subject().to_owned(), saved)].into(),
            marker: None,
        }
    }

    fn include(&mut self, entry: &Cleanup) -> bool {
        let previous = self.until;
        let mut changed = false;
        for saved in entry.active.values().chain(entry.pending.values()) {
            self.until = self.until.max(Some(saved.until));
            changed |= keep_newest(&mut self.inboxes, saved.clone());
        }
        self.until = self
            .until
            .max(entry.closed.as_ref().map(|marker| marker.until));
        changed || previous != self.until
    }
}

// A reserve write may have committed even if the delivery is deferred or cancelled.
struct ReserveWrite<'a> {
    worker: &'a Journal,
    hub: &'a Bus,
    name: &'a str,
    key: &'a str,
    subjects: BTreeSet<String>,
}

impl<'a> ReserveWrite<'a> {
    fn new(worker: &'a Journal, hub: &'a Bus, name: &'a str, key: &'a str) -> Self {
        Self {
            worker,
            hub,
            name,
            key,
            subjects: BTreeSet::new(),
        }
    }

    async fn save(&mut self, covered: &Take) -> hub::Result<Take> {
        self.subjects.extend(covered.inboxes.keys().cloned());
        let saved = self
            .worker
            .take_at(self.hub.as_ref(), self.name, self.key, covered)
            .await
            .map_err(|failure| journal_retry(failure.error()))?;
        self.subjects.extend(saved.inboxes.keys().cloned());
        Ok(saved)
    }

    fn settled(mut self) {
        self.subjects.clear();
    }
}

impl Drop for ReserveWrite<'_> {
    fn drop(&mut self) {
        if !self.subjects.is_empty() {
            self.worker.replies.changed.notify_one();
            for subject in std::mem::take(&mut self.subjects) {
                self.worker.queue_replacement(
                    self.hub,
                    (self.name.to_owned(), self.key.to_owned(), subject),
                    false,
                );
            }
        }
    }
}

enum EditFailure<T> {
    Read(HubError),
    Write(HubError, T),
}

impl<T> EditFailure<T> {
    fn error(self) -> HubError {
        match self {
            Self::Read(error) | Self::Write(error, _) => error,
        }
    }
}

fn gone_key((sender, id): &Ask) -> (String, String) {
    let key = format!("{sender}/{id}");
    let shard = crate::digest(key.as_bytes()) as u8;
    (format!("{CLEANUP}{shard:02x}"), key)
}

fn reserve_shard(name: &str) -> String {
    format!(
        "{RESERVE}{}",
        name.strip_prefix(CLEANUP).expect("a cleanup shard")
    )
}

fn journal_retry(error: HubError) -> HubError {
    match error {
        error @ HubError::Unreachable { .. } => error,
        error => HubError::Unreachable {
            url: "builder artifact cleanup".into(),
            reason: error.to_string(),
        },
    }
}

fn ask_of(request: &Message) -> Ask {
    (request.env.sender.clone(), request.env.id.clone())
}

async fn load_gone(hub: &dyn Hub, name: &str) -> hub::Result<(Option<Revision>, Shard)> {
    match hub.doc_get(name).await? {
        Some(doc) => Ok((
            Some(doc.revision),
            serde_json::from_value(doc.value).map_err(|error| {
                HubError::Invalid(format!("invalid cleanup record {name}: {error}"))
            })?,
        )),
        None => Ok((None, Shard::new())),
    }
}

async fn edit_shard(
    hub: &dyn Hub,
    name: &str,
    mut edit: impl FnMut(&mut Shard, Time) -> bool,
) -> hub::Result<()> {
    edit_shard_with(hub, name, |shard, now| (edit(shard, now), ()))
        .await
        .map_err(EditFailure::error)
}

async fn edit_shard_with<T>(
    hub: &dyn Hub,
    name: &str,
    mut edit: impl FnMut(&mut Shard, Time) -> (bool, T),
) -> std::result::Result<T, EditFailure<T>> {
    let clock = hub.clock();
    loop {
        let (revision, mut shard) = load_gone(hub, name).await.map_err(EditFailure::Read)?;
        let now = clock.now();
        shard.retain(|_, entry| entry.keep(now, name.starts_with(RESERVE)));
        let (changed, output) = edit(&mut shard, now);
        if !changed {
            return Ok(output);
        }
        // Keep space for a closure marker and a second map key when a live inbox
        // becomes pending. The target itself is moved with its original size.
        let reserved: usize = shard
            .values()
            .map(|entry| {
                usize::from(entry.closed.is_none()) * 160
                    + usize::from(entry.pending.is_empty() && !entry.active.is_empty()) * 16
            })
            .sum();
        let value = json!(shard);
        if serde_json::to_vec(&value).expect("a shard is JSON").len() + reserved
            > hub::nats::MAX_DOC_BYTES
        {
            return Err(EditFailure::Write(
                journal_retry(HubError::Invalid(format!(
                    "artifact cleanup shard {name} is full"
                ))),
                output,
            ));
        }
        let result = match revision {
            Some(revision) => hub.doc_update(name, value, revision).await,
            None => hub.doc_create(name, value).await,
        };
        match result {
            Ok(_) => return Ok(output),
            Err(HubError::Conflict { .. }) => tokio::task::yield_now().await,
            Err(error) => return Err(EditFailure::Write(error, output)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Journal {
    host: String,
    waits: crate::waits::Live,
    replies: Arc<Replies>,
    shutdown: futures::future::Shared<futures::future::BoxFuture<'static, ()>>,
}

#[cfg(unix)]
impl Worker {
    pub(super) fn journal(&self) -> Journal {
        let stop = self.shutdown.clone();
        Journal::new(
            self.lane.cfg.host.clone(),
            self.lane.cfg.waits.clone(),
            self.replies.clone(),
            async move { cancelled(&stop).await },
        )
    }

    pub(crate) fn resume_piece_cleanup(&self, hub: Bus) {
        self.journal().resume_piece_cleanup(hub);
    }
}

impl Journal {
    #[cfg(any(windows, test))]
    pub(crate) fn standalone(
        host: String,
        waits: crate::waits::Live,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self::new(host, waits, Default::default(), shutdown)
    }

    fn new(
        host: String,
        waits: crate::waits::Live,
        replies: Arc<Replies>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        use futures::FutureExt;
        Self {
            host,
            waits,
            replies,
            shutdown: shutdown.boxed().shared(),
        }
    }

    async fn result_pause(&self, hub: &dyn Hub) {
        self.waits
            .pause(hub.clock().as_ref(), |w| w.result_retry)
            .await;
    }

    pub(super) fn reply_deadline(&self, h: &dyn Hub, request: &Message) -> Time {
        let now = h.clock().now();
        let retry = now + self.waits.get().result_retry;
        request
            .env
            .until
            .filter(|until| *until > now)
            .map_or(retry, |until| until.min(retry))
    }

    #[cfg(all(test, unix))]
    async fn checkpoint(&self, h: &dyn Hub, ask: &Ask, until: Option<Time>) -> hub::Result<()> {
        let (name, key) = gone_key(ask);
        self.checkpoint_at(h, &name, &key, until, None).await
    }

    async fn checkpoint_at(
        &self,
        hub: &dyn Hub,
        name: &str,
        key: &str,
        close_until: Option<Time>,
        inbox: Option<&Pending>,
    ) -> hub::Result<()> {
        let skew = self.waits.get().reply_kept;
        edit_shard(hub, name, |shard, now| {
            let entry = shard.entry(key.to_owned()).or_default();
            let mut changed = false;
            let mut until = close_until;
            if let Some(saved) = inbox {
                let subject = saved.subject();
                if let Some(active) = entry.active.remove(subject) {
                    keep_newest(&mut entry.pending, active);
                    changed = true;
                }
                changed |= keep_newest(&mut entry.pending, saved.clone());
                if let Some(until) = &mut until {
                    *until = (*until).max(entry.pending[subject].until);
                }
            }
            changed | entry.close(until, skew, now)
        })
        .await
    }

    async fn remember(&self, h: &Bus, request: &Message, ask: &Ask) -> hub::Result<Option<Reply>> {
        let mut saved = Pending::new(&self.host, request)?;
        let (name, key) = gone_key(ask);
        // A cancellation or lost acknowledgement can leave a committed active inbox.
        let mut registration = Registration {
            worker: self,
            hub: h,
            ask,
            saved: None,
            prior: None,
            confirmed: false,
        };
        let refusal = edit_shard_with(h.as_ref(), &name, |shard, now| {
            let entry = shard.entry(key.clone()).or_default();
            let refusal = if saved.until <= now {
                Some(Reply::refused(LATE))
            } else if entry.closed(saved.subject(), now) {
                Some(Reply::refused(GONE))
            } else {
                None
            };
            if refusal.is_some() {
                registration.saved = None;
                registration.prior = None;
                return (false, refusal);
            }
            saved.registered_at = Some(now);
            registration.prior = entry.active.get(saved.subject()).cloned();
            let changed = keep_newest(&mut entry.active, saved.clone());
            registration.saved = Some(entry.active[saved.subject()].clone());
            (changed, None)
        })
        .await
        .map_err(EditFailure::error)?;
        registration.confirmed = true;
        Ok(refusal)
    }

    fn track(&self, h: &Bus, ask: Ask, saved: Pending, confirmed: bool) {
        let mut pieces = self.replies.pieces.lock().unwrap();
        let wake = pieces.active.contains_key(&ask)
            || pieces
                .active
                .values()
                .all(|p| p.inboxes.values().all(|i| i.saving));
        let piece = pieces.active.entry(ask).or_default();
        piece
            .inboxes
            .entry(saved.subject().to_owned())
            .and_modify(|inbox| {
                if confirmed && (!inbox.confirmed || saved.until > inbox.saved.until) {
                    inbox.taken &= inbox.saved == saved;
                    inbox.saved = saved.clone();
                    inbox.hub = h.clone();
                    inbox.confirmed = true;
                }
            })
            .or_insert_with(|| Inbox {
                hub: h.clone(),
                saved,
                confirmed,
                saving: false,
                taken: false,
            });
        if !std::mem::replace(&mut pieces.swept, true) {
            let worker = self.clone();
            let clock = h.clock();
            tokio::spawn(async move {
                tokio::select! {
                    () = worker.shutdown.clone() => {}
                    () = sweep(&worker, clock) => {}
                }
            });
        } else if wake {
            self.replies.changed.notify_one();
        }
    }

    async fn piece_taken(&self, h: &Bus, m: &Message) -> hub::Result<()> {
        let Some(id) = m.body["taken"].as_str() else {
            return Ok(());
        };
        let ask = (m.env.sender.clone(), id.to_owned());
        {
            let mut pieces = self.replies.pieces.lock().unwrap();
            if let Some(piece) = pieces.active.get_mut(&ask) {
                for inbox in piece.inboxes.values_mut() {
                    inbox.taken = true;
                }
            }
        }
        let (name, key) = gone_key(&ask);
        match self
            .take_at(h.as_ref(), &name, &key, &Take::default())
            .await
        {
            Ok(taken) => self.queue_taken(h, &ask, &name, &key, taken),
            Err(EditFailure::Read(error)) => return Err(journal_retry(error)),
            Err(EditFailure::Write(error, taken)) => {
                tracing::warn!(%error, id, "trying the reserve cleanup shard");
                self.reserve_take(h, ask, name, key, taken).await?;
            }
        }
        self.replies.changed.notify_one();
        Ok(())
    }

    async fn take_at(
        &self,
        hub: &dyn Hub,
        name: &str,
        key: &str,
        seed: &Take,
    ) -> std::result::Result<Take, EditFailure<Take>> {
        let skew = self.waits.get().reply_kept;
        edit_shard_with(hub, name, |shard, now| {
            let entry = shard.entry(key.to_owned()).or_default();
            let mut changed = !entry.active.is_empty();
            for saved in std::mem::take(&mut entry.active)
                .into_values()
                .chain(seed.inboxes.values().cloned())
            {
                changed |= keep_newest(&mut entry.pending, saved);
            }
            let until = entry
                .pending
                .values()
                .map(|saved| saved.until)
                .chain(entry.closed.as_ref().map(|marker| marker.until))
                .chain(seed.until)
                .max();
            changed |= entry.close(until, skew, now);
            (
                changed,
                Take {
                    until,
                    inboxes: entry.pending.clone(),
                    marker: entry.closed.clone(),
                },
            )
        })
        .await
    }

    async fn reserve_take(
        &self,
        hub: &Bus,
        ask: Ask,
        primary: String,
        key: String,
        mut covered: Take,
    ) -> hub::Result<()> {
        let reserve = reserve_shard(&primary);
        let mut write = ReserveWrite::new(self, hub, &reserve, &key);
        loop {
            let saved = write.save(&covered).await?;
            // A failed primary write may have missed a registration. Verify after
            // writing the reserve, which new registrations check before reading data.
            let (_, current) = load_gone(hub.as_ref(), &primary)
                .await
                .map_err(journal_retry)?;
            if !current
                .get(&key)
                .is_some_and(|entry| covered.include(entry))
            {
                write.settled();
                self.queue_taken(hub, &ask, &reserve, &key, saved.clone());
                self.reconcile_primary(hub.clone(), ask, primary, key, saved);
                return Ok(());
            }
        }
    }

    async fn cover_reserved_inbox(
        &self,
        hub: &Bus,
        ask: &Ask,
        request: &Message,
        reserve: Option<&Cleanup>,
        now: Time,
    ) -> hub::Result<Option<Reply>> {
        let (Some(until), Some(subject)) = (request.env.until, &request.env.reply) else {
            return Ok(None);
        };
        if until <= now {
            return Ok(Some(Reply::refused(LATE)));
        }
        let Some(entry) = reserve else {
            return Ok(None);
        };

        let (primary, key) = gone_key(ask);
        let reserve = reserve_shard(&primary);
        if !entry.reserved(subject, now) {
            let Some(marker) = &entry.closed else {
                return Ok(None);
            };
            let covered = Take {
                until: Some(marker.until),
                marker: Some(marker.clone()),
                ..Take::default()
            };
            let repaired = self
                .repair_reserve(hub, ask, &primary, &key, &covered)
                .await
                .map_err(journal_retry)?;
            return Ok(repaired
                .filter(|until| *until > now)
                .map(|_| Reply::refused(GONE)));
        }
        let mut write = ReserveWrite::new(self, hub, &reserve, &key);
        let covered = Take::one(Pending::new(&self.host, request)?);
        // A registration can commit after the take's final primary read. Keep
        // this inbox protected even if its own primary answer never checkpoints.
        let saved = write.save(&covered).await?;
        write.settled();
        self.queue_taken(hub, ask, &reserve, &key, saved.clone());
        self.reconcile_primary(hub.clone(), ask.clone(), primary, key, saved);
        Ok(Some(Reply::refused(GONE)))
    }

    async fn repair_take(
        &self,
        hub: &dyn Hub,
        name: &str,
        key: &str,
        covered: &Take,
        finalizing: bool,
    ) -> hub::Result<Take> {
        let skew = self.waits.get().reply_kept;
        edit_shard_with(hub, name, |shard, now| {
            let mut repair = Take {
                until: covered.until,
                ..Default::default()
            };
            let Some(entry) = shard.get_mut(key) else {
                return (finalizing, repair);
            };
            let applies = |subject: &String, saved: &Pending| {
                covered.inboxes.get(subject) == Some(saved)
                    || covered.marker.as_ref().is_some_and(|marker| {
                        saved
                            .registered_at
                            .is_none_or(|time| time < marker.forget_after)
                    })
            };
            let mut changed = finalizing;
            entry.active.retain(|subject, saved| {
                if !applies(subject, saved) {
                    return true;
                }
                keep_newest(&mut entry.pending, saved.clone());
                changed = true;
                false
            });
            for (subject, saved) in entry
                .pending
                .iter()
                .filter(|(subject, saved)| applies(subject, saved))
            {
                repair.until = repair.until.max(Some(saved.until));
                repair.inboxes.insert(subject.clone(), saved.clone());
            }
            let until = repair.until;
            if !repair.inboxes.is_empty() {
                changed |= entry.close(until, skew, now);
            }
            repair.until = until.max(entry.closed.as_ref().map(|marker| marker.until));
            (changed, repair)
        })
        .await
        .map_err(EditFailure::error)
    }

    async fn repair_reserve(
        &self,
        hub: &Bus,
        ask: &Ask,
        primary: &str,
        key: &str,
        covered: &Take,
    ) -> hub::Result<Option<Time>> {
        // After grace, fence primary writes still using an older revision before
        // allowing the reserve marker to be removed.
        let expired = covered
            .marker
            .as_ref()
            .filter(|m| m.forget_after <= hub.clock().now());
        let taken = self
            .repair_take(hub.as_ref(), primary, key, covered, expired.is_some())
            .await?;
        let until = taken.until;
        self.queue_taken(hub, ask, primary, key, taken);
        if let Some(marker) = expired {
            edit_shard(hub.as_ref(), &reserve_shard(primary), |shard, _| {
                let Some(entry) = shard.get_mut(key) else {
                    return false;
                };
                if entry.closed.as_ref() != Some(marker) {
                    return false;
                }
                entry.closed = None;
                if entry.pending.is_empty() && entry.active.is_empty() {
                    shard.remove(key);
                }
                true
            })
            .await?;
        }
        Ok(until)
    }

    fn reconcile_primary(&self, hub: Bus, ask: Ask, name: String, key: String, covered: Take) {
        let worker = self.clone();
        tokio::spawn(async move {
            let repair = || async {
                loop {
                    match worker
                        .repair_reserve(&hub, &ask, &name, &key, &covered)
                        .await
                    {
                        Ok(_) => return,
                        Err(error) => {
                            tracing::warn!(%error, "cannot yet reconcile the primary cleanup shard");
                            worker.result_pause(hub.as_ref()).await;
                        }
                    }
                }
            };
            let recover = async {
                let clock = hub.clock();
                let grace = covered.marker.as_ref().map(|marker| marker.forget_after);
                let after_repair = grace.filter(|until| *until > clock.now());
                repair().await;
                if let Some(until) = after_repair {
                    clock.until(until).await;
                    repair().await;
                }
            };
            tokio::select! {
                () = worker.shutdown.clone() => {}
                () = recover => {}
            }
        });
    }

    pub(crate) async fn late_piece(&self, hub: &Bus, request: &Message) -> Result<Reply> {
        let deadline = self.reply_deadline(hub.as_ref(), request);
        let clock = hub.clock();
        tokio::select! {
            () = clock.until(deadline) => Err(journal_retry(HubError::Invalid("artifact journal deadline reached".into())).into()),
            taken = self.piece_taken(hub, request) => {
                taken?;
                Ok(Reply::refused(LATE))
            }
        }
    }

    pub(crate) async fn piece_asked(&self, h: &Bus, m: &Message) -> Result<Option<Reply>> {
        let (Some(until), Some(subject)) = (m.env.until, &m.env.reply) else {
            return Ok(None);
        };
        let deadline = self.reply_deadline(h.as_ref(), m);
        let clock = h.clock();
        tokio::select! {
            () = clock.until(deadline) => Err(journal_retry(HubError::Invalid("artifact journal deadline reached".into())).into()),
            reply = self.ask_piece(h, m, subject, until) => reply,
        }
    }

    async fn ask_piece(
        &self,
        h: &Bus,
        m: &Message,
        subject: &str,
        until: Time,
    ) -> Result<Option<Reply>> {
        self.piece_taken(h, m).await?;
        let clock = h.clock();
        if until <= clock.now() {
            return Ok(Some(Reply::refused(LATE)));
        }
        let ask = ask_of(m);
        let (name, key) = gone_key(&ask);
        let reserve_name = reserve_shard(&name);
        let ((_, shard), (_, reserve)) = tokio::try_join!(
            load_gone(h.as_ref(), &name),
            load_gone(h.as_ref(), &reserve_name)
        )
        .map_err(journal_retry)?;
        let now = clock.now();
        let locally_closed = {
            let pieces = self.replies.pieces.lock().unwrap();
            pieces.gone.get(&ask).is_some_and(|until| *until > now)
                || pieces.active.get(&ask).is_some_and(|p| {
                    p.inboxes
                        .values()
                        .any(|i| i.taken && i.confirmed && i.saved.until > now)
                })
        };
        if let Some(reply) = self
            .cover_reserved_inbox(h, &ask, m, reserve.get(&key), now)
            .await?
        {
            return Ok(Some(reply));
        }
        if locally_closed
            || shard
                .get(&key)
                .is_some_and(|entry| entry.closed(subject, now))
        {
            return Ok(Some(Reply::refused(GONE)));
        }
        if let Some(reply) = self.remember(h, m, &ask).await.map_err(journal_retry)? {
            return Ok(Some(reply));
        }
        // The initial lookup can precede a reserve take. A registration must
        // pass this check after its primary write before it can read the file.
        let (_, reserve) = load_gone(h.as_ref(), &reserve_name)
            .await
            .map_err(journal_retry)?;
        self.cover_reserved_inbox(h, &ask, m, reserve.get(&key), clock.now())
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn answer_piece(
        &self,
        hub: &Bus,
        request: &Message,
        reply: Reply,
    ) -> hub::Result<()> {
        let id = &request.env.id;
        let Some(until) = request
            .env
            .until
            .filter(|_| request.env.kind == "req.builder.artifact")
        else {
            return hub.answer(request, reply.body(id)).await;
        };
        let done = reply.state == hgl_ai_kit::State::Done;
        let gone = reply.reason.as_deref() == Some(GONE);
        let clock = hub.clock();
        // A read can finish after the sweep removes its inbox. A conditional
        // refusal leaves any renewed reply and the sibling inboxes available.
        if reply.reason.as_deref() == Some(LATE) || ((done || gone) && until <= clock.now()) {
            let deadline = self.reply_deadline(hub.as_ref(), request);
            return tokio::select! {
                () = clock.until(deadline) => Err(journal_retry(HubError::Invalid("late artifact reply did not settle in time".into()))),
                result = hub.answer_if_empty(request, Reply::refused(LATE).body(id)) => result,
            };
        }
        let ask = ask_of(request);
        let tracked = {
            let pieces = self.replies.pieces.lock().unwrap();
            request
                .env
                .reply
                .as_ref()
                .and_then(|s| pieces.active.get(&ask)?.inboxes.get(s))
                .is_some_and(|i| i.confirmed && !i.taken)
        };
        if gone || (done && !tracked) {
            return self.answer_gone(hub, request, &ask, until).await;
        }
        hub.answer_if_empty(request, reply.body(id)).await
    }

    async fn answer_gone(
        &self,
        hub: &Bus,
        request: &Message,
        ask: &Ask,
        request_until: Time,
    ) -> hub::Result<()> {
        let clock = hub.clock();
        let deadline = self
            .reply_deadline(hub.as_ref(), request)
            .min(request_until);
        let elapsed = || {
            journal_retry(HubError::Invalid(
                "artifact cleanup did not settle in time".into(),
            ))
        };
        let until = {
            let pieces = self.replies.pieces.lock().unwrap();
            pieces
                .active
                .get(ask)
                .into_iter()
                .flat_map(|p| {
                    p.inboxes
                        .values()
                        .filter(|i| i.confirmed)
                        .map(|i| i.saved.until)
                })
                .chain(pieces.gone.get(ask).copied())
                .fold(request_until, Time::max)
        };
        let (name, key) = gone_key(ask);
        let saved = Pending::new(&self.host, request)?;
        let job = (name, key, saved.subject().to_owned());
        let checkpoint = tokio::select! {
            biased;
            () = clock.until(deadline) => Err(elapsed()),
            result = self.checkpoint_at(hub.as_ref(), &job.0, &job.1, Some(until), Some(&saved)) => result,
        };
        if let Err(error) = checkpoint {
            // If the hub wrote the checkpoint before losing the acknowledgement,
            // the replacement is already safe to resume from its saved record.
            self.queue_replacement(hub, job, false);
            return Err(journal_retry(error));
        }
        {
            let mut pieces = self.replies.pieces.lock().unwrap();
            let current = pieces.gone.entry(ask.clone()).or_insert(until);
            *current = (*current).max(until);
        }
        let published = tokio::select! {
            () = clock.until(deadline) => Err(elapsed()),
            result = publish_gone(hub.as_ref(), &saved) => result,
        };
        self.queue_replacement(hub, job, published.is_ok());
        published.map_err(journal_retry)
    }

    fn queue_taken(&self, hub: &Bus, ask: &Ask, name: &str, key: &str, taken: Take) {
        self.queue_saved(
            hub,
            ask,
            name,
            key,
            taken.inboxes.into_values(),
            taken.until,
        );
    }

    fn queue_saved(
        &self,
        h: &Bus,
        ask: &Ask,
        name: &str,
        key: &str,
        inboxes: impl IntoIterator<Item = Pending>,
        close_until: Option<Time>,
    ) {
        let mut pieces = self.replies.pieces.lock().unwrap();
        if let Some(until) = close_until {
            let current = pieces.gone.entry(ask.clone()).or_insert(until);
            *current = (*current).max(until);
        }
        for saved in inboxes {
            let subject = saved.subject();
            if let Some(piece) = pieces.active.get_mut(ask)
                && piece.inboxes.get(subject).is_some_and(|i| i.saved == saved)
            {
                piece.inboxes.remove(subject);
            }
            self.queue_replacement(
                h,
                (name.to_owned(), key.to_owned(), subject.to_owned()),
                false,
            );
        }
        if pieces
            .active
            .get(ask)
            .is_some_and(|piece| piece.inboxes.is_empty())
        {
            pieces.active.remove(ask);
        }
    }

    async fn expire_at(
        &self,
        hub: &dyn Hub,
        name: &str,
        key: &str,
        subject: &str,
    ) -> hub::Result<Expiry> {
        let grace = self.waits.get().reply_kept;
        edit_shard_with(hub, name, |shard, now| {
            let Some(entry) = shard.get_mut(key) else {
                return (false, Expiry::Absent);
            };
            if let Some(saved) = entry.active.get(subject) {
                if saved.until + grace > now {
                    return (false, Expiry::Renewed(saved.clone()));
                }
                let saved = entry
                    .active
                    .remove(subject)
                    .expect("the active inbox was found");
                keep_newest(&mut entry.pending, saved);
                return (true, Expiry::Pending(entry.pending[subject].clone()));
            }
            let pending = entry.pending.get(subject).cloned();
            (false, pending.map_or(Expiry::Absent, Expiry::Pending))
        })
        .await
        .map_err(EditFailure::error)
    }

    fn queue_replacement(&self, h: &Bus, job: Job, mut published: bool) {
        match self.replies.cleaning.lock().unwrap().entry(job.clone()) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                *e.get_mut() = Some(published);
                return;
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(None);
            }
        }
        let worker = self.clone();
        let h = h.clone();
        tokio::spawn(async move {
            let mut count = !published;
            let work = async {
                loop {
                    let result = replace_one(h.as_ref(), &job, &mut published).await;
                    match result {
                        Ok(found) => {
                            if found && count {
                                worker.replies.freed.send_modify(|n| *n += 1);
                            }
                            let mut cleaning = worker.replies.cleaning.lock().unwrap();
                            if let Some(again) = cleaning.get_mut(&job).and_then(Option::take) {
                                published = again;
                                count = !again;
                            } else {
                                cleaning.remove(&job);
                                return;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, reply = %job.2, "artifact cleanup is pending");
                            worker.result_pause(h.as_ref()).await;
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                () = worker.shutdown.clone() => {
                    worker.replies.cleaning.lock().unwrap().remove(&job);
                }
                () = work => {}
            }
        });
    }

    pub(crate) fn resume_piece_cleanup(&self, h: Bus) {
        let worker = self.clone();
        tokio::spawn(async move {
            let recover = async {
                let names = loop {
                    match h.doc_keys(CLEANUP).await {
                        Ok(names) => break names,
                        Err(error) => {
                            tracing::warn!(%error, "cannot yet list artifact cleanup shards");
                            worker.result_pause(h.as_ref()).await;
                        }
                    }
                };
                let mut shards = FuturesUnordered::new();
                for name in names {
                    shards.push(worker.recover_shard(&h, name));
                }
                while shards.next().await.is_some() {}
            };
            tokio::select! {
                () = worker.shutdown.clone() => {}
                () = recover => {}
            }
        });
    }

    async fn recover_shard(&self, h: &Bus, name: String) {
        let shard = loop {
            match load_gone(h.as_ref(), &name).await {
                Ok((_, shard)) => break shard,
                Err(error) => {
                    tracing::warn!(%error, %name, "cannot yet recover artifact cleanup shard");
                    self.result_pause(h.as_ref()).await;
                }
            }
        };
        for (key, entry) in shard {
            if let Some((sender, id)) = key.split_once('/') {
                let ask = (sender.to_owned(), id.to_owned());
                if let Some(suffix) = name.strip_prefix(RESERVE)
                    && let Some(marker) = entry.closed
                {
                    self.reconcile_primary(
                        h.clone(),
                        ask.clone(),
                        format!("{CLEANUP}{suffix}"),
                        key.clone(),
                        Take {
                            until: Some(marker.until),
                            inboxes: entry.pending.clone(),
                            marker: Some(marker),
                        },
                    );
                }
                for saved in entry.active.into_values() {
                    if saved.host == self.host {
                        self.track(h, ask.clone(), saved, true);
                    }
                }
            }
            for (subject, pending) in entry.pending {
                if pending.host == self.host {
                    self.queue_replacement(h, (name.clone(), key.clone(), subject), false);
                }
            }
        }
    }
}

async fn publish_gone(hub: &dyn Hub, saved: &Pending) -> hub::Result<()> {
    hub.replace_reply(&saved.target, Reply::refused(GONE).body(saved.target.id()))
        .await
}

async fn replace_one(
    h: &dyn Hub,
    (name, key, subject): &Job,
    published: &mut bool,
) -> hub::Result<bool> {
    let (_, mut shard) = load_gone(h, name).await?;
    let Some(saved) = shard
        .get_mut(key)
        .and_then(|entry| entry.pending.remove(subject))
    else {
        return Ok(false);
    };
    if !*published {
        publish_gone(h, &saved).await?;
        *published = true;
    }
    edit_shard(h, name, |shard, _| {
        let Some(entry) = shard.get_mut(key) else {
            return false;
        };
        if entry.pending.get(subject) != Some(&saved) {
            return false;
        }
        entry.pending.remove(subject);
        if entry.pending.is_empty() && entry.active.is_empty() && entry.closed.is_none() {
            shard.remove(key);
        }
        true
    })
    .await?;
    Ok(true)
}

async fn sweep(worker: &Journal, clock: Arc<dyn hgl_ai_kit::Clock>) {
    let (replies, waits) = (&worker.replies, &worker.waits);
    let mut shown = waits.changes();
    let mut checkpoints = FuturesUnordered::new();
    loop {
        let after = shown.borrow_and_update().in_force.reply_kept;
        let (due, next) = {
            let mut pieces = replies.pieces.lock().unwrap();
            let now = clock.now();
            pieces.gone.retain(|_, until| *until > now);
            let end = |p: &Inbox| p.saved.until + after;
            let due = pieces.active.iter_mut().find_map(|(ask, piece)| {
                let inbox = piece
                    .inboxes
                    .values_mut()
                    .find(|i| !i.saving && (i.taken || end(i) <= now))?;
                inbox.saving = true;
                Some((ask.clone(), inbox.clone(), inbox.taken))
            });
            let next = pieces
                .active
                .values()
                .flat_map(|piece| piece.inboxes.values())
                .filter(|i| !i.saving)
                .map(end)
                .chain(pieces.gone.values().copied())
                .min();
            if next.is_none() && due.is_none() && checkpoints.is_empty() {
                pieces.swept = false;
                return;
            }
            (due, next)
        };
        if let Some((ask, inbox, taken)) = due {
            checkpoints.push(save_due(worker, ask, inbox, taken));
            continue;
        }
        tokio::select! {
            Some(()) = checkpoints.next(), if !checkpoints.is_empty() => {}
            () = async {
                match next {
                    Some(next) => clock.until(next).await,
                    None => std::future::pending().await,
                }
            } => {}
            () = replies.changed.notified() => {}
            changed = shown.changed() => changed.expect("the worker has the sender"),
        }
    }
}

enum Expiry {
    Absent,
    Renewed(Pending),
    Pending(Pending),
}

async fn save_due(worker: &Journal, ask: Ask, inbox: Inbox, taken: bool) {
    let (name, key) = gone_key(&ask);
    let subject = inbox.saved.subject();
    let covered = taken.then(|| Take::one(inbox.saved.clone()));
    loop {
        let checkpoint = async {
            if let Some(covered) = &covered {
                let repaired = worker
                    .repair_take(inbox.hub.as_ref(), &name, &key, covered, false)
                    .await?;
                if !repaired.inboxes.is_empty() {
                    worker.queue_taken(&inbox.hub, &ask, &name, &key, repaired);
                    return Ok(true);
                }
            }
            let expiry = worker
                .expire_at(inbox.hub.as_ref(), &name, &key, subject)
                .await?;
            Ok::<_, HubError>(match expiry {
                Expiry::Absent => true,
                Expiry::Renewed(saved) => {
                    worker.track(&inbox.hub, ask.clone(), saved, true);
                    false
                }
                Expiry::Pending(saved) => {
                    worker.queue_saved(&inbox.hub, &ask, &name, &key, [saved], None);
                    true
                }
            })
        };
        match checkpoint.await {
            Ok(release) => {
                let mut pieces = worker.replies.pieces.lock().unwrap();
                if let Some(piece) = pieces.active.get_mut(&ask) {
                    if release
                        && piece
                            .inboxes
                            .get(subject)
                            .is_some_and(|i| i.saved == inbox.saved)
                    {
                        piece.inboxes.remove(subject);
                    } else if let Some(current) = piece.inboxes.get_mut(subject) {
                        current.saving = false;
                    }
                    if piece.inboxes.is_empty() {
                        pieces.active.remove(&ask);
                    }
                }
                return;
            }
            Err(error) => {
                tracing::warn!(id = %ask.1, %error, "cannot yet record pending artifact cleanup")
            }
        }
        worker.result_pause(inbox.hub.as_ref()).await;
        let pieces = worker.replies.pieces.lock().unwrap();
        if !pieces
            .active
            .get(&ask)
            .is_some_and(|p| p.inboxes.contains_key(subject))
        {
            return;
        }
    }
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::service::tests::{
        FIRST,
        faulty::{Fault, Faulty},
        log_fixture, on, worker,
    };
    use hgl_ai_kit::clock::ScriptedClock;
    use hgl_ai_kit::{Answer, Clock, Deliveries, Delivery, State, hub::memory::MemoryHub};
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn ask(
        memory: &MemoryHub,
        id: &str,
        taken: Option<&str>,
        until: Time,
    ) -> (tokio::task::JoinHandle<Answer>, Message) {
        let mut body = json!({"id":FIRST,"step":"artifacts/check/report","bytes":"0-6"});
        if let Some(taken) = taken {
            body["taken"] = taken.into();
        }
        ask_body(memory, id, body, until).await
    }

    async fn ask_body(
        memory: &MemoryHub,
        id: &str,
        body: Value,
        until: Time,
    ) -> (tokio::task::JoinHandle<Answer>, Message) {
        let tester = memory.connect("tester");
        let draft = Draft::new("req.builder.artifact", body).id(id);
        let before = memory.stored().len();
        let answer = tokio::spawn(async move { tester.request(draft, until).await.unwrap() });
        let sent = |memory: &MemoryHub| {
            memory
                .stored()
                .into_iter()
                .skip(before)
                .filter(|m| m.subject == "req.builder.artifact")
                .filter_map(|m| m.decode().ok())
                .find(|m| m.env.id == id)
        };
        memory.until(|m| sent(m).is_some()).await;
        (answer, sent(memory).unwrap())
    }

    async fn expect_data(answer: tokio::task::JoinHandle<Answer>) {
        let Answer::Reply(message) = answer.await.unwrap() else {
            panic!("expected artifact data");
        };
        let (_, reply) = Reply::of(&message.body).unwrap();
        assert_eq!(reply.state, State::Done, "{reply:?}");
        assert_eq!(reply.value.unwrap()["data"], STANDARD.encode("report"));
    }

    fn states(memory: &MemoryHub, request: &Message) -> Vec<State> {
        memory
            .replies()
            .iter()
            .filter(|(subject, _)| Some(subject) == request.env.reply.as_ref())
            .map(|(_, message)| Reply::of(&message.body).unwrap().1.state)
            .collect()
    }

    fn expect_gone(memory: &MemoryHub, request: &Message) {
        let kept = memory
            .take_reply(request.env.reply.as_ref().unwrap())
            .unwrap();
        assert_eq!(Reply::of(&kept.body).unwrap().1, Reply::refused(GONE));
    }

    async fn serve(worker: &Worker, hub: &Bus, m: &Message) -> Reply {
        let reply = worker.request(hub.clone(), m).await.unwrap();
        worker
            .journal()
            .answer_piece(hub, m, reply.clone())
            .await
            .unwrap();
        reply
    }

    async fn ask_a(
        memory: &MemoryHub,
        hub: &Bus,
        worker: &Worker,
        asks: &mut Deliveries,
        until: Time,
    ) -> (Message, Delivery) {
        let (answer, request) = ask(memory, "a", None, until).await;
        let delivery = asks.next().await.unwrap().unwrap();
        assert_eq!(serve(worker, hub, &request).await.state, State::Done);
        expect_data(answer).await;
        (request, delivery)
    }

    async fn replay_without_file(
        root: &std::path::Path,
        asks: &mut Deliveries,
        worker: &Worker,
        hub: &Bus,
        request: &Message,
    ) -> std::path::PathBuf {
        let replay = asks.next().await.unwrap().unwrap();
        let original = replay.message.as_ref().unwrap();
        assert_eq!(original.place, request.place);
        assert_eq!(original.env, request.env);
        assert!(hub.clock().now() < original.env.until.unwrap());
        let path = piece_file(root);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(serve(worker, hub, original).await, Reply::refused(GONE));
        replay.ack().await.unwrap();
        path
    }

    fn piece_file(root: &std::path::Path) -> std::path::PathBuf {
        root.join("artifacts").join(FIRST).join("check/report")
    }

    async fn taken(
        memory: &MemoryHub,
        hub: &Bus,
        worker: &Worker,
        asks: &mut Deliveries,
        until: Time,
        taking_until: Time,
    ) -> Delivery {
        let (_, a) = ask_a(memory, hub, worker, asks, until).await;
        take_a(memory, hub, worker, asks, taking_until).await;
        let mut freed = worker.replies.freed.subscribe();
        freed.wait_for(|count| *count == 1).await.unwrap();
        a
    }

    async fn take_a(
        memory: &MemoryHub,
        hub: &Bus,
        worker: &Worker,
        asks: &mut Deliveries,
        until: Time,
    ) {
        let (answer, next) = ask(memory, "b", Some("a"), until).await;
        let delivery = asks.next().await.unwrap().unwrap();
        finish_take(hub, worker, &next, delivery, answer).await;
    }

    async fn finish_take(
        hub: &Bus,
        worker: &Worker,
        request: &Message,
        delivery: Delivery,
        answer: tokio::task::JoinHandle<Answer>,
    ) {
        assert_eq!(serve(worker, hub, request).await.state, State::Done);
        expect_data(answer).await;
        delivery.ack().await.unwrap();
    }

    struct TakeFixture {
        memory: MemoryHub,
        clock: ScriptedClock,
        hub: Bus,
        root: tempfile::TempDir,
        reader: Worker,
        asks: Deliveries,
        a: Message,
        delivery: Delivery,
    }

    async fn take_fixture(seconds: i64) -> TakeFixture {
        take_fixture_with_sweep(seconds, true).await
    }

    async fn take_fixture_with_sweep(seconds: i64, start_sweep: bool) -> TakeFixture {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        reader.replies.pieces.lock().unwrap().swept = !start_sweep;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(seconds);
        let (a, delivery) = ask_a(&memory, &hub, &reader, &mut asks, until).await;
        TakeFixture {
            memory,
            clock,
            hub,
            root,
            reader,
            asks,
            a,
            delivery,
        }
    }

    async fn acknowledged_piece(seconds: i64, start_sweep: bool) -> TakeFixture {
        let fixture = take_fixture_with_sweep(seconds, start_sweep).await;
        fixture.delivery.ack().await.unwrap();
        fixture
    }

    async fn two_inboxes() -> (TakeFixture, Message) {
        let mut site = acknowledged_piece(60, false).await;
        let until = site.clock.now() + chrono::Duration::seconds(600);
        let (second, delivery) =
            ask_a(&site.memory, &site.hub, &site.reader, &mut site.asks, until).await;
        delivery.ack().await.unwrap();
        (site, second)
    }

    async fn start(hub: Bus, unit: impl Unit) -> hgl_ai_kit::Running {
        let now = hub.clock().now();
        Builder::service(hub)
            .boot(now, None)
            .started(now)
            .start(unit)
            .await
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn log_status_health_and_gate_finish_while_sixteen_artifact_replies_are_blocked() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        memory.only("req.builder.health", &["operator"]);
        let root = tempfile::tempdir().unwrap();
        let worker = log_fixture(root.path(), hub.as_ref(), b"abcdef").await;
        let until = clock.now() + chrono::Duration::seconds(60);
        let mut pieces = Vec::new();
        for n in 0..16 {
            let (answer, request) = ask(&memory, &format!("slow-{n}"), None, until).await;
            let held = memory.gate(&format!("answer:{}", request.env.reply.unwrap()));
            pieces.push((held, answer));
        }
        let running = start(
            hub.clone(),
            Builder::new(Contracts::built().unwrap(), worker.clone()),
        )
        .await;
        for (held, _) in &pieces {
            held.reached().await;
        }

        let operator = memory.connect("operator");
        let lander = memory.connect("lander");
        let deadline = clock.now() + chrono::Duration::seconds(5);
        let log = Draft::new(
            "req.builder.log",
            json!({"id":FIRST,"step":"check","bytes":"0-3"}),
        );
        let health = Draft::new("req.builder.health", json!({}));
        let example = Message::decode(
            include_bytes!(
                "../../../../contracts/builder/req.builder.run.v2.examples/ok/gate-task.json"
            ),
            hgl_ai_kit::Place::new("REQ", 1),
        )
        .unwrap();
        let gate = Draft::new("req.builder.run", example.body)
            .v(2)
            .about(example.env.about.unwrap());
        let args = [FIRST.to_owned()];
        let (status, log, health, gate) = tokio::join!(
            crate::cli::client(&operator, "status", &args, None),
            operator.request(log, deadline),
            operator.request(health, deadline),
            lander.request(gate, deadline)
        );
        let reply = |answer: hub::Result<Answer>| {
            let Answer::Reply(message) = answer.unwrap() else {
                panic!("control request missed its deadline")
            };
            message.body
        };
        assert!(clock.now() < deadline);
        assert_eq!(status.unwrap().value["status"], "pass");
        assert_eq!(reply(log)["value"]["data"], STANDARD.encode("abc"));
        assert_eq!(reply(health)["value"]["unit"], "builder");
        let gate = reply(gate);
        assert_eq!(gate["state"], "accepted", "{gate}");
        let id = gate["value"]["id"].as_str().unwrap();
        assert_eq!(
            get(hub.as_ref(), id).await.unwrap().value["purpose"],
            "gate"
        );

        for (held, answer) in pieces {
            held.open();
            expect_data(answer).await;
        }
        running.stop().await.unwrap();
        worker.quiesce();
        worker.drained().await;
    }

    async fn delayed_artifact_publish(stop: bool) {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        let until = clock.now() + chrono::Duration::seconds(60);
        let (answer, request) = ask(&memory, "late-piece", None, until).await;
        let subject = request.env.reply.as_ref().unwrap();
        let held = memory.gate(&format!("answer:{subject}"));
        let (rejected, unexpected_repair) = tokio::sync::oneshot::channel();
        let rejected = Mutex::new(Some(rejected));
        let first_gone = AtomicBool::new(true);
        let hub = Faulty::picked(&hub, move |call, id, body| {
            if call == "answer"
                && id == "late-piece"
                && body["reason"] == GONE
                && !first_gone.swap(false, Ordering::AcqRel)
            {
                if let Some(rejected) = rejected.lock().unwrap().take() {
                    let _ = rejected.send(());
                }
                return Fault::Invalid;
            }
            Fault::No
        });
        let (standby_hub, open) = standby::hub(hub.clone(), reader.lane.cfg.waits.clone(), true);
        let unit = standby::Late::new(true);
        unit.begin(Builder::new(Contracts::built().unwrap(), reader.clone()));
        open.send_replace(true);
        let mut running = start(standby_hub, unit).await;
        held.reached().await;
        clock.set(until + reader.lane.cfg.waits.get().reply_kept);
        memory
            .until(|m| states(m, &request) == [State::Refused])
            .await;
        let ack = stop.then(|| memory.gate(&format!("ack:{}", request.place)));
        held.open();
        tokio::select! {
            () = async {
                if let Some(ack) = &ack {
                    ack.reached().await;
                } else {
                    let status = running.wait(|s| s.answered.contains(&request.env.id)).await;
                    assert!(status.answered.contains(&request.env.id));
                }
            } => {}
            attempt = unexpected_repair => panic!("late data attempted repair: {attempt:?}"),
        }
        if ack.is_some() {
            assert!(running.stop_unless(std::future::ready(())).await.is_none());
            let successor = worker(root.path()).await;
            running = start(hub, Builder::new(Contracts::built().unwrap(), successor)).await;
            let status = running.wait(|s| s.answered.contains(&request.env.id)).await;
            assert!(status.answered.contains(&request.env.id));
        }
        answer.await.unwrap();
        assert_eq!(states(&memory, &request), [State::Refused]);
        expect_gone(&memory, &request);

        let (fresh, _) = ask(
            &memory,
            "on-time-piece",
            None,
            clock.now() + chrono::Duration::seconds(60),
        )
        .await;
        expect_data(fresh).await;
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_artifact_publish_cannot_restore_cleaned_bytes() {
        delayed_artifact_publish(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_delivery_stays_gone_after_a_forced_stop() {
        delayed_artifact_publish(true).await;
    }

    async fn replay_taken_artifact(takeover: bool) {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(600);
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let a = taken(&memory, &hub, &former, &mut asks, until, until).await;
        let request = a.message.as_ref().unwrap().clone();
        let worker = if takeover {
            drop(former);
            worker(root.path()).await
        } else {
            former
        };

        // Drop A's unsettled delivery so the hub gives its original envelope again.
        drop(a);
        let path = replay_without_file(root.path(), &mut asks, &worker, &hub, &request).await;
        assert_eq!(
            states(&memory, &request),
            [State::Done, State::Refused, State::Refused]
        );

        std::fs::write(path, "report").unwrap();
        let (answer, fresh) = ask(&memory, "fresh", None, until).await;
        let delivery = asks.next().await.unwrap().unwrap();
        assert_eq!(serve(&worker, &hub, &fresh).await.state, State::Done);
        expect_data(answer).await;
        delivery.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_artifact_is_not_read_or_restored_on_redelivery() {
        replay_taken_artifact(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_artifact_is_not_read_or_restored_after_takeover() {
        replay_taken_artifact(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn admitted_replay_is_refused_if_its_owner_read_crosses_expiry() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let worker = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(600);
        let b_until = until - worker.lane.cfg.waits.get().reply_kept;
        let a = taken(&memory, &hub, &worker, &mut asks, until, b_until).await;
        let request = a.message.as_ref().unwrap().clone();
        drop(asks);
        clock.set(until - chrono::Duration::seconds(1));

        let lookup = memory.gate(&format!("get:{}", key(FIRST)));
        let unit = Builder::new(Contracts::built().unwrap(), worker.clone());
        let mut running = start(hub, unit).await;
        drop(a);
        lookup.reached().await;
        clock.set(until);
        let mut freed = worker.replies.freed.subscribe();
        freed.wait_for(|count| *count == 2).await.unwrap();
        assert!(worker.replies.pieces.lock().unwrap().gone.is_empty());
        lookup.open();
        running.wait(|s| s.answered.contains(&request.env.id)).await;
        assert_eq!(states(&memory, &request), [State::Done, State::Refused]);
        expect_gone(&memory, &request);
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn taking_an_artifact_replaces_data_in_each_inbox() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let short = clock.now() + chrono::Duration::seconds(60);
        let long = clock.now() + chrono::Duration::seconds(600);

        let mut deliveries = Vec::new();
        for (id, taken, until) in [
            ("a", None, short),
            ("a", None, long),
            ("b", Some("a"), long),
        ] {
            let (answer, request) = ask(&memory, id, taken, until).await;
            let delivery = asks.next().await.unwrap().unwrap();
            assert_eq!(serve(&former, &hub, &request).await.state, State::Done);
            expect_data(answer).await;
            if until == short || taken.is_some() {
                delivery.ack().await.unwrap();
            }
            deliveries.push(delivery);
        }
        let mut freed = former.replies.freed.subscribe();
        freed.wait_for(|count| *count == 2).await.unwrap();
        let second = deliveries.swap_remove(1);
        let first = deliveries[0].message.as_ref().unwrap();
        let request = second.message.as_ref().unwrap().clone();
        assert_ne!(first.env.reply, request.env.reply);
        assert_eq!(states(&memory, first), [State::Done, State::Refused]);
        assert_eq!(states(&memory, &request), [State::Done, State::Refused]);
        drop(second);
        clock.set(short + chrono::Duration::seconds(1));
        let successor = worker(root.path()).await;
        let replay = asks.next().await.unwrap().unwrap();
        let redelivered = replay.message.as_ref().unwrap();
        assert_eq!(redelivered.place, request.place);
        assert_eq!(
            serve(&successor, &hub, redelivered).await,
            Reply::refused(GONE)
        );
        replay.ack().await.unwrap();
        expect_gone(&memory, first);
        expect_gone(&memory, &request);
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_cannot_publish_gone_before_the_shared_marker() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(600);

        let (request, a) = ask_a(&memory, &hub, &former, &mut asks, until).await;
        let (shard, _) = gone_key(&("tester".into(), "a".into()));
        let sweep = memory.gate(&format!("put:{shard}"));
        let checkpoint = memory.gate(&format!("put:{shard}"));
        let (answer, taking) = ask(&memory, "b", Some("a"), until).await;
        let b = asks.next().await.unwrap().unwrap();
        let take = serve(&former, &hub, &taking);
        let mut take = std::pin::pin!(take);
        assert!(futures::poll!(&mut take).is_pending());
        sweep.reached().await;
        drop(a);

        let replay = asks.next().await.unwrap().unwrap();
        {
            let original = replay.message.as_ref().unwrap();
            assert_eq!(original.place, request.place);
            let again = serve(&former, &hub, original);
            let mut again = std::pin::pin!(again);
            assert!(futures::poll!(&mut again).is_pending());
            checkpoint.reached().await;
            assert_eq!(states(&memory, &request), [State::Done]);
            let (_, contents) = load_gone(hub.as_ref(), &shard).await.unwrap();
            assert!(contents["tester/a"].closed.is_none());
            checkpoint.open();
            assert_eq!(again.await, Reply::refused(GONE));
        }
        drop(replay);

        let successor = worker(root.path()).await;
        let replay = asks.next().await.unwrap().unwrap();
        let original = replay.message.as_ref().unwrap();
        assert_eq!(original.place, request.place);
        assert_eq!(
            serve(&successor, &hub, original).await,
            Reply::refused(GONE)
        );
        replay.ack().await.unwrap();
        expect_gone(&memory, &request);
        sweep.open();
        assert_eq!(take.await.state, State::Done);
        expect_data(answer).await;
        b.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_first_replacement_is_retried_after_delayed_data() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        let until = clock.now() + chrono::Duration::seconds(60);
        let (late, request) = ask(&memory, "held", None, until).await;
        let gate = memory.gate(&format!("answer:{}", request.env.reply.as_ref().unwrap()));
        let (sent, rejected) = tokio::sync::oneshot::channel();
        let sent = Mutex::new(Some(sent));
        let hub = Faulty::picked(&hub, move |call, id, body| {
            if call == "answer"
                && id == "held"
                && body["reason"] == GONE
                && let Some(sent) = sent.lock().unwrap().take()
            {
                sent.send(()).unwrap();
                return Fault::Invalid;
            }
            Fault::No
        });
        let mut running = start(
            hub,
            Builder::new(Contracts::built().unwrap(), reader.clone()),
        )
        .await;
        gate.reached().await;
        let waits = reader.lane.cfg.waits.get();
        clock.set(until + waits.reply_kept);
        rejected.await.unwrap();
        assert_eq!(reader.replies.cleaning.lock().unwrap().len(), 1);
        gate.open();
        running.wait(|s| s.answered.contains(&request.env.id)).await;
        late.await.unwrap();
        assert_eq!(states(&memory, &request), [State::Done]);
        let (fresh, _) = ask(
            &memory,
            "fresh",
            None,
            clock.now() + chrono::Duration::seconds(60),
        )
        .await;
        expect_data(fresh).await;
        clock.set(clock.now() + waits.result_retry);
        let mut freed = reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        expect_gone(&memory, &request);
        running.stop().await.unwrap();
    }

    async fn recover_pending_replacements(first_finished: bool) {
        let mut site = acknowledged_piece(60, true).await;
        let until = site.a.env.until.unwrap();
        let (second, second_delivery) =
            ask_a(&site.memory, &site.hub, &site.reader, &mut site.asks, until).await;
        let held = |m: &Message| {
            site.memory
                .gate(&format!("answer:{}", m.env.reply.as_ref().unwrap()))
        };
        let first_gate = (!first_finished).then(|| held(&site.a));
        let second_gate = held(&second);
        take_a(&site.memory, &site.hub, &site.reader, &mut site.asks, until).await;
        second_gate.reached().await;
        if let Some(gate) = first_gate {
            gate.reached().await;
        } else {
            let mut freed = site.reader.replies.freed.subscribe();
            freed.wait_for(|n| *n == 1).await.unwrap();
        }
        let (name, key) = gone_key(&ask_of(&site.a));
        let (_, shard) = load_gone(site.hub.as_ref(), &name).await.unwrap();
        assert_eq!(
            shard[&key].pending.len(),
            if first_finished { 1 } else { 2 }
        );
        site.reader.quiesce();
        drop(site.asks);
        site.clock.set(until + chrono::Duration::seconds(1));
        let successor = worker(site.root.path()).await;
        let mut running = start(
            site.hub.clone(),
            Builder::new(Contracts::built().unwrap(), successor.clone()),
        )
        .await;
        successor.resume_piece_cleanup(site.hub);
        drop(second_delivery);
        running.wait(|s| s.settled.contains(&second.place)).await;
        site.memory
            .until(|m| {
                states(m, &site.a).last() == Some(&State::Refused)
                    && states(m, &second).last() == Some(&State::Refused)
            })
            .await;
        expect_gone(&site.memory, &site.a);
        expect_gone(&site.memory, &second);
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn restart_recovers_a_take_before_any_replacement() {
        recover_pending_replacements(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn restart_recovers_a_take_between_inboxes() {
        recover_pending_replacements(true).await;
    }

    async fn shard_fault(persistent: bool) {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        let until = clock.now() + chrono::Duration::seconds(600);
        let (answer, a) = ask(&memory, "a", None, until).await;
        let (shard, _) = gone_key(&ask_of(&a));
        let failed = AtomicBool::new(false);
        let faulty = Faulty::picked(&hub, move |call, name, _| {
            if call == "get"
                && name == shard
                && (persistent || !failed.swap(true, Ordering::AcqRel))
            {
                Fault::Away
            } else {
                Fault::No
            }
        });
        let mut running = start(faulty, Builder::new(Contracts::built().unwrap(), reader)).await;
        let status = running
            .wait(|s| s.deferred.contains(&a.env.id) || s.settled.contains(&a.place))
            .await;
        assert!(!status.settled.contains(&a.place));
        assert!(status.deferred.contains(&a.env.id));
        assert!(states(&memory, &a).is_empty());
        clock.advance(chrono::Duration::seconds(30));
        if persistent {
            let (fresh, _) = ask(
                &memory,
                "fresh",
                None,
                clock.now() + chrono::Duration::seconds(60),
            )
            .await;
            expect_data(fresh).await;
            assert!(states(&memory, &a).is_empty());
        } else {
            expect_data(answer).await;
            assert_eq!(states(&memory, &a), [State::Done]);
        }
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_transient_shard_read_leaves_the_same_request_to_retry() {
        shard_fault(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_persistent_shard_fault_leaves_fresh_reads_available() {
        shard_fault(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_delivery_never_waits_for_its_shard() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        let until = clock.now() + chrono::Duration::seconds(60);
        let (late, a) = ask(&memory, "a", None, until).await;
        let (shard, _) = gone_key(&ask_of(&a));
        assert_ne!(shard, gone_key(&("tester".into(), "fresh".into())).0);
        let held = memory.gate(&format!("get:{shard}"));
        clock.set(until + chrono::Duration::seconds(1));
        let mut running = start(hub, Builder::new(Contracts::built().unwrap(), reader)).await;
        tokio::select! {
            () = held.reached() => panic!("a late delivery read its cleanup shard"),
            status = running.wait(|s| s.settled.contains(&a.place)) => {
                assert!(status.settled.contains(&a.place));
            }
        }
        late.await.unwrap();
        let (fresh, _) = ask(
            &memory,
            "fresh",
            None,
            clock.now() + chrono::Duration::seconds(60),
        )
        .await;
        expect_data(fresh).await;
        running.stop().await.unwrap();
    }

    async fn staged_take(fail_lookup: bool, fail_reserve: bool) {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(600);
        let (a, a_delivery) = ask_a(&memory, &hub, &former, &mut asks, until).await;
        let (primary, key) = gone_key(&ask_of(&a));
        let reserve = reserve_shard(&primary);
        let (b_shard, _) = gone_key(&("tester".into(), "b".into()));
        assert_ne!(primary, b_shard);
        let fault = Faulty::picked(&hub, {
            let primary = primary.clone();
            let reserve = reserve.clone();
            move |call, name, _| {
                if (fail_lookup && call == "get" && name == b_shard)
                    || (!fail_lookup
                        && matches!(call, "create" | "put")
                        && (name == primary || (fail_reserve && name == reserve)))
                {
                    Fault::Away
                } else {
                    Fault::No
                }
            }
        });
        // When both writes from B fail, hold the former worker's independent sweep
        // before it can make the take durable using A's healthy connection.
        let old_checkpoint = fail_reserve.then(|| memory.gate(&format!("put:{primary}")));
        let held = memory.gate(&format!("answer:{}", a.env.reply.as_ref().unwrap()));
        let (answer, b) = ask(&memory, "b", Some("a"), until).await;
        drop(asks);
        let mut running = start(
            fault,
            Builder::new(Contracts::built().unwrap(), former.clone()),
        )
        .await;
        let status = running
            .wait(|s| s.settled.contains(&b.place) || s.deferred.contains(&b.env.id))
            .await;
        if fail_lookup || fail_reserve {
            assert!(!status.settled.contains(&b.place));
            assert!(states(&memory, &b).is_empty());
        } else {
            assert!(status.settled.contains(&b.place));
        }
        running.stop().await.unwrap();
        if fail_reserve {
            old_checkpoint.unwrap().reached().await;
            former.quiesce();
            let successor = worker(root.path()).await;
            let running = start(
                hub.clone(),
                Builder::new(Contracts::built().unwrap(), successor.clone()),
            )
            .await;
            clock.advance(chrono::Duration::seconds(30));
            expect_data(answer).await;
            running.stop().await.unwrap();
            held.open();
            drop(a_delivery);
            let mut asks = hub.requests("builder").await.unwrap();
            replay_without_file(root.path(), &mut asks, &successor, &hub, &a).await;
            expect_gone(&memory, &a);
            return;
        }
        if !fail_lookup {
            expect_data(answer).await;
        }
        let name = if fail_lookup { primary } else { reserve };
        let (_, shard) = load_gone(hub.as_ref(), &name).await.unwrap();
        let closed = &shard[&key];
        assert!(closed.closed.is_some());
        assert!(closed.pending.contains_key(a.env.reply.as_ref().unwrap()));
        held.reached().await;
        former.quiesce();
        drop(a_delivery);
        let mut asks = hub.requests("builder").await.unwrap();
        let successor = worker(root.path()).await;
        replay_without_file(root.path(), &mut asks, &successor, &hub, &a).await;
        expect_gone(&memory, &a);
    }

    #[tokio::test(start_paused = true)]
    async fn a_take_is_durable_before_looking_up_its_carrier() {
        staged_take(true, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_primary_take_checkpoint_survives_takeover() {
        staged_take(false, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_unrecorded_take_leaves_its_carrier_unsettled() {
        staged_take(false, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_checkpoint_leaves_other_inboxes_eligible_for_cleanup() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        reader.replies.pieces.lock().unwrap().swept = true;
        let a_shard = gone_key(&("tester".into(), "a".into())).0;
        let (b_shard, b_key) = gone_key(&("tester".into(), "b".into()));
        assert_ne!(a_shard, b_shard);
        let faulty = Faulty::picked(&hub, move |call, name, _| {
            if call == "put" && name == a_shard {
                Fault::Away
            } else {
                Fault::No
            }
        });
        let mut asks = hub.requests("builder").await.unwrap();
        let early = clock.now() + chrono::Duration::seconds(60);
        let late = early + chrono::Duration::seconds(1);
        let serve_next = async |asks: &mut Deliveries, id: &str, until: Time| {
            let (answer, request) = ask(&memory, id, None, until).await;
            let delivery = asks.next().await.unwrap().unwrap();
            assert_eq!(serve(&reader, &faulty, &request).await.state, State::Done);
            expect_data(answer).await;
            delivery.ack().await.unwrap();
        };
        serve_next(&mut asks, "a", early).await;
        let grace = reader.lane.cfg.waits.get().reply_kept;
        let journal = reader.journal();
        let mut sweep = std::pin::pin!(sweep(&journal, hub.clock()));
        clock.set(early + grace);
        assert!(futures::poll!(&mut sweep).is_pending());
        let healthy_until = late + grace;
        serve_next(&mut asks, "b", healthy_until).await;
        clock.set(healthy_until + grace);
        assert!(futures::poll!(&mut sweep).is_pending());
        let (_, healthy) = load_gone(hub.as_ref(), &b_shard).await.unwrap();
        assert_eq!(healthy[&b_key].pending.len(), 1);
        let mut freed = reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_inbox_does_not_close_the_other_inboxes_of_its_ask() {
        let mut site = acknowledged_piece(600, true).await;
        let long = site.a.env.until.unwrap();
        let short = site.clock.now() + chrono::Duration::seconds(60);
        // Another worker already knows the long wait when it sees an expired inbox.
        let peer = worker(site.root.path()).await;
        assert_eq!(
            peer.request(site.hub.clone(), &site.a).await.unwrap().state,
            State::Done
        );
        let (answer, b) = ask(&site.memory, "a", None, short).await;
        let delivery = site.asks.next().await.unwrap().unwrap();
        let lookup = site.memory.gate(&format!("get:{}", key(FIRST)));
        let serving = serve(&peer, &site.hub, &b);
        let mut serving = std::pin::pin!(serving);
        assert!(futures::poll!(&mut serving).is_pending());
        lookup.reached().await;
        site.clock.set(short + chrono::Duration::seconds(1));
        lookup.open();
        assert_eq!(serving.await, Reply::refused(LATE));
        answer.await.unwrap();
        delivery.ack().await.unwrap();
        let successor = worker(site.root.path()).await;
        for worker in [&site.reader, &successor] {
            let (_, delivery) = ask_a(&site.memory, &site.hub, worker, &mut site.asks, long).await;
            delivery.ack().await.unwrap();
        }
        assert_eq!(states(&site.memory, &site.a), [State::Done]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_finishing_after_its_sweep_keeps_a_live_sibling() {
        let mut site = acknowledged_piece(600, false).await;
        let short = site.clock.now() + chrono::Duration::seconds(60);
        let (_answer, request) = ask(&site.memory, "a", None, short).await;
        let delivery = site.asks.next().await.unwrap().unwrap();
        let owner = site.memory.gate(&format!("get:{}", key(FIRST)));
        let read = site.memory.gate(&format!("get:{}", key(FIRST)));
        let mut reading = std::pin::pin!(site.reader.request(site.hub.clone(), &request));
        assert!(futures::poll!(&mut reading).is_pending());
        owner.reached().await;
        owner.open();
        assert!(futures::poll!(&mut reading).is_pending());
        read.reached().await;

        let grace = site.reader.lane.cfg.waits.get().reply_kept;
        site.clock.set(short + grace);
        let journal = site.reader.journal();
        let mut sweeping = std::pin::pin!(sweep(&journal, site.hub.clock()));
        assert!(futures::poll!(&mut sweeping).is_pending());
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|count| *count == 1).await.unwrap();

        read.open();
        let reply = reading.await.unwrap();
        assert_eq!(reply.state, State::Done);
        site.reader
            .journal()
            .answer_piece(&site.hub, &request, reply)
            .await
            .unwrap();
        delivery.ack().await.unwrap();

        let successor = worker(site.root.path()).await;
        for worker in [&site.reader, &successor] {
            assert_eq!(serve(worker, &site.hub, &site.a).await.state, State::Done);
        }
        assert_live_reply(&site, &site.a).await;
        assert_eq!(states(&site.memory, &request), [State::Refused]);
        expect_gone(&site.memory, &request);
    }

    #[tokio::test(start_paused = true)]
    async fn each_inbox_is_cleaned_at_its_own_expiry() {
        // Drive the sweep directly to observe the journal before the replacement runs.
        let (site, second) = two_inboxes().await;
        let grace = site.reader.lane.cfg.waits.get().reply_kept;
        let mut freed = site.reader.replies.freed.subscribe();
        let journal = site.reader.journal();
        let mut sweeping = std::pin::pin!(sweep(&journal, site.hub.clock()));
        site.clock.set(site.a.env.until.unwrap() + grace);
        assert!(futures::poll!(&mut sweeping).is_pending());
        let (name, key) = gone_key(&ask_of(&site.a));
        let (_, shard) = load_gone(site.hub.as_ref(), &name).await.unwrap();
        assert_eq!(shard[&key].pending.len(), 1);
        assert!(
            shard[&key]
                .pending
                .contains_key(site.a.env.reply.as_ref().unwrap())
        );
        freed.wait_for(|n| *n == 1).await.unwrap();
        expect_gone(&site.memory, &site.a);
        assert_eq!(states(&site.memory, &second), [State::Done]);
        site.clock.set(second.env.until.unwrap() + grace);
        assert!(futures::poll!(&mut sweeping).is_ready());
        freed.wait_for(|n| *n == 2).await.unwrap();
        expect_gone(&site.memory, &second);
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_peer_cannot_prune_a_live_replay_marker() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(600);
        let a = taken(&memory, &hub, &former, &mut asks, until, until).await;
        let (name, key) = gone_key(&ask_of(a.message.as_ref().unwrap()));
        let peer_ask = (0..4096)
            .map(|n| ("tester".to_owned(), format!("peer-{n}")))
            .find(|ask| gone_key(ask).0 == name)
            .unwrap();
        clock.set(until - chrono::Duration::seconds(1));
        let fast = ScriptedClock::new(until + chrono::Duration::seconds(1));
        let peer_hub = Faulty::with_clock(&hub, Arc::new(fast));
        let successor = worker(root.path()).await;
        successor
            .journal()
            .checkpoint(
                peer_hub.as_ref(),
                &peer_ask,
                Some(until + chrono::Duration::seconds(60)),
            )
            .await
            .unwrap();
        let (_, shard) = load_gone(hub.as_ref(), &name).await.unwrap();
        assert!(shard[&key].closed.is_some());
        drop(a);
        let replay = asks.next().await.unwrap().unwrap();
        assert_eq!(
            serve(&successor, &hub, replay.message.as_ref().unwrap()).await,
            Reply::refused(GONE)
        );
        replay.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_cleans_direct_and_forwarded_inboxes_of_acknowledged_requests() {
        let (memory, clock) = MemoryHub::scripted();
        memory.rights(&crate::rights(true));
        let hub: Bus = Arc::new(memory.connect("builder.host-a"));
        let passer = memory.connect("builder.host-b");
        let root = tempfile::tempdir().unwrap();
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut from = passer.requests("builder").await.unwrap();
        let mut at = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(60);

        let (request, direct) = ask_a(&memory, &hub, &former, &mut at, until).await;
        direct.ack().await.unwrap();
        let (answer, asked) = ask(&memory, "passed", None, until).await;
        let delivery = from.next().await.unwrap().unwrap();
        assert_eq!(delivery.place(), &asked.place);
        passer
            .pass(delivery.message.as_ref().unwrap(), "host-a")
            .await
            .unwrap();
        delivery.ack().await.unwrap();
        let delivery = at.next().await.unwrap().unwrap();
        let passed = delivery.message.as_ref().unwrap();
        assert_eq!(passed.env.host.as_deref(), Some("host-a"));
        assert_eq!(serve(&former, &hub, passed).await.state, State::Done);
        expect_data(answer).await;
        delivery.ack().await.unwrap();
        former.quiesce();
        let successor = worker(root.path()).await;
        successor.resume_piece_cleanup(hub);
        let mut freed = successor.replies.freed.subscribe();
        clock.set(until + successor.lane.cfg.waits.get().reply_kept);
        freed.wait_for(|n| *n == 2).await.unwrap();
        expect_gone(&memory, &request);
        expect_gone(&memory, &asked);
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_checkpoint_cannot_hold_the_serial_runner() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let long = clock.now() + chrono::Duration::seconds(600);
        let first = taken(&memory, &hub, &reader, &mut asks, long, long).await;
        let request = first.message.as_ref().unwrap().clone();
        let (shard, _) = gone_key(&ask_of(&request));
        let (armed, checkpoint) = tokio::sync::oneshot::channel();
        let armed = Mutex::new(Some(armed));
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let wrapped = Faulty::picked(&hub, {
            let memory = memory.clone();
            move |call, name, _| {
                if call == "get"
                    && name == shard
                    && seen.fetch_add(1, Ordering::AcqRel) == 1
                    && let Some(armed) = armed.lock().unwrap().take()
                {
                    armed.send(memory.gate(&format!("get:{shard}"))).ok();
                }
                Fault::No
            }
        });
        let running = start(
            wrapped,
            Builder::new(Contracts::built().unwrap(), reader.clone()),
        )
        .await;
        drop(first);
        let held = checkpoint.await.unwrap();
        held.reached().await;
        let deadline = clock.now() + reader.lane.cfg.waits.get().result_retry;
        clock.set(deadline);
        let (answer, _) = ask(
            &memory,
            "fresh",
            None,
            clock.now() + chrono::Duration::seconds(60),
        )
        .await;
        expect_data(answer).await;
        assert!(running.status().deferred.contains(&request.env.id));
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_short_inbox_cannot_hold_the_runner_at_its_late_reply() {
        let site = acknowledged_piece(600, false).await;
        let short = site.clock.now() + chrono::Duration::seconds(60);
        let lookup = site.memory.gate(&format!("get:{}", key(FIRST)));
        let running = start(
            site.hub.clone(),
            Builder::new(Contracts::built().unwrap(), site.reader.clone()),
        )
        .await;
        let (_answer, request) = ask(&site.memory, "a", None, short).await;
        lookup.reached().await;
        let held = site
            .memory
            .gate(&format!("answer:{}", request.env.reply.as_ref().unwrap()));
        site.clock.set(short);
        lookup.open();
        held.reached().await;
        site.clock
            .set(short + site.reader.lane.cfg.waits.get().result_retry);
        let (answer, _) = ask(
            &site.memory,
            "fresh",
            None,
            short + chrono::Duration::seconds(120),
        )
        .await;
        expect_data(answer).await;
        assert!(running.status().deferred.contains(&request.env.id));
        running.stop().await.unwrap();
    }

    fn pending_is_empty(memory: &MemoryHub, shard: &str, key: &str) -> bool {
        memory
            .writes()
            .iter()
            .rev()
            .find(|write| write.name == shard)
            .is_some_and(|write| {
                write.value[key]["pending"]
                    .as_object()
                    .is_none_or(|pending| pending.is_empty())
            })
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_during_journal_removal_requeues_cleanup() {
        let mut site = take_fixture(600).await;
        let first = site
            .memory
            .gate(&format!("answer:{}", site.a.env.reply.as_ref().unwrap()));
        take_a(
            &site.memory,
            &site.hub,
            &site.reader,
            &mut site.asks,
            site.a.env.until.unwrap(),
        )
        .await;
        first.reached().await;
        let (shard, key) = gone_key(&ask_of(&site.a));
        let removal = site.memory.gate(&format!("wrote:{shard}"));
        first.open();
        removal.reached().await;
        assert!(pending_is_empty(&site.memory, &shard, &key));
        drop(site.delivery);
        let replay = site.asks.next().await.unwrap().unwrap();
        assert_eq!(
            serve(&site.reader, &site.hub, replay.message.as_ref().unwrap()).await,
            Reply::refused(GONE)
        );
        replay.ack().await.unwrap();
        assert!(!pending_is_empty(&site.memory, &shard, &key));
        assert!(
            site.reader
                .replies
                .cleaning
                .lock()
                .unwrap()
                .values()
                .any(Option::is_some)
        );
        removal.open();
        site.memory
            .until(|m| pending_is_empty(m, &shard, &key))
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn lost_primary_acknowledgement_drains_both_journals() {
        lost_take_acknowledgement(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn lost_reserve_acknowledgement_drains_both_journals() {
        lost_take_acknowledgement(true).await;
    }

    async fn lost_take_acknowledgement(lost_reserve: bool) {
        let mut site = take_fixture(600).await;
        let until = site.a.env.until.unwrap();
        let (primary, key) = gone_key(&ask_of(&site.a));
        let reserve = reserve_shard(&primary);
        let (answer, b) = ask(&site.memory, "b", Some("a"), until).await;
        let taking = site.asks.next().await.unwrap().unwrap();
        let faulty = if lost_reserve {
            let away = Faulty::at(&site.hub, "put", &primary, Fault::Away, 1);
            Faulty::at(&away, "create", &reserve, Fault::Lost, 1)
        } else {
            Faulty::at(&site.hub, "put", &primary, Fault::Lost, 1)
        };
        let mut freed = site.reader.replies.freed.subscribe();
        let reserve_answer = lost_reserve.then(|| {
            site.memory
                .gate(&format!("answer:{}", site.a.env.reply.as_ref().unwrap()))
        });
        if let Some(held) = reserve_answer {
            let primary_write = site.memory.gate(&format!("put:{primary}"));
            assert!(
                site.reader
                    .request(faulty, &b)
                    .await
                    .unwrap_err()
                    .is::<HubError>()
            );
            assert!(
                site.reader.replies.cleaning.lock().unwrap().contains_key(&(
                    reserve.clone(),
                    key.clone(),
                    site.a.env.reply.clone().unwrap()
                )),
                "the committed reserve has no cleanup job"
            );
            held.reached().await;
            held.open();
            freed.wait_for(|n| *n == 1).await.unwrap();
            assert!(pending_is_empty(&site.memory, &reserve, &key));
            primary_write.open();
            finish_take(&site.hub, &site.reader, &b, taking, answer).await;
        } else {
            finish_take(&faulty, &site.reader, &b, taking, answer).await;
        }
        freed.wait_for(|n| *n == 2).await.unwrap();
        assert!(pending_is_empty(&site.memory, &primary, &key));
        assert!(pending_is_empty(&site.memory, &reserve, &key));
    }

    #[tokio::test(start_paused = true)]
    async fn reserve_take_recovers_an_inbox_registered_after_the_primary_read() {
        let mut site = acknowledged_piece(60, true).await;
        let short = site.a.env.until.unwrap();
        let long = site.clock.now() + chrono::Duration::seconds(600);
        let (primary, _) = gone_key(&ask_of(&site.a));
        let taking = worker(site.root.path()).await;
        let faulty = Faulty::at(&site.hub, "put", &primary, Fault::Away, 1);
        let (answer, b) = ask(&site.memory, "b", Some("a"), long).await;
        let carrier = site.asks.next().await.unwrap().unwrap();
        let snapshot = site.memory.gate(&format!("get:{primary}"));
        let mut serve_b = std::pin::pin!(finish_take(&faulty, &taking, &b, carrier, answer));
        assert!(futures::poll!(&mut serve_b).is_pending());
        snapshot.reached().await;
        let (concurrent, delivery) =
            ask_a(&site.memory, &site.hub, &site.reader, &mut site.asks, long).await;
        delivery.ack().await.unwrap();
        let repair = site.memory.gate(&format!("put:{primary}"));
        let short_answer = site
            .memory
            .gate(&format!("answer:{}", site.a.env.reply.as_ref().unwrap()));
        let long_answer = site.memory.gate(&format!(
            "answer:{}",
            concurrent.env.reply.as_ref().unwrap()
        ));
        snapshot.open();
        serve_b.await;
        repair.reached().await;
        short_answer.reached().await;
        taking.quiesce();
        site.reader.quiesce();

        let successor = worker(site.root.path()).await;
        successor.resume_piece_cleanup(site.hub.clone());
        site.memory
            .until(|m| states(m, &site.a).last() == Some(&State::Refused))
            .await;
        site.clock.set(short + chrono::Duration::seconds(1));
        std::fs::remove_file(piece_file(site.root.path())).unwrap();
        let (answer, reissued) = ask(&site.memory, "a", None, long).await;
        let delivery = site.asks.next().await.unwrap().unwrap();
        assert_eq!(
            serve(&successor, &site.hub, &reissued).await,
            Reply::refused(GONE)
        );
        delivery.ack().await.unwrap();
        assert!(matches!(answer.await.unwrap(), Answer::Reply(_)));
        long_answer.open();
        site.memory
            .until(|m| states(m, &concurrent).last() == Some(&State::Refused))
            .await;
        expect_gone(&site.memory, &site.a);
        expect_gone(&site.memory, &concurrent);
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_primary_repair_leaves_a_later_inbox_active() {
        let mut site = acknowledged_piece(60, true).await;
        let (memory, clock, hub, a, asks) = (
            &site.memory,
            &site.clock,
            &site.hub,
            &site.a,
            &mut site.asks,
        );
        let reader = &site.reader;
        reader.quiesce();
        let until = a.env.until.unwrap();
        let taking = worker(site.root.path()).await;
        let (primary, key) = gone_key(&ask_of(a));
        let faulty = Faulty::at(hub, "put", &primary, Fault::Away, 1);
        let repair = memory.gate(&format!("put:{primary}"));
        take_a(memory, &faulty, &taking, asks, until).await;
        repair.reached().await;
        let mut freed = taking.replies.freed.subscribe();
        freed.wait_for(|count| *count == 1).await.unwrap();
        expect_gone(memory, a);

        let grace = taking.lane.cfg.waits.get().reply_kept;
        clock.set(until + grace + chrono::Duration::seconds(1));
        let later_until = clock.now() + chrono::Duration::seconds(600);
        let (later, delivery) = ask_a(memory, hub, &taking, asks, later_until).await;
        delivery.ack().await.unwrap();
        let conflict = memory.gate(&format!("wrote:{primary}"));
        let committed = memory.gate(&format!("wrote:{primary}"));
        repair.open();
        conflict.reached().await;
        conflict.open();
        committed.reached().await;
        let (_, journal) = load_gone(hub.as_ref(), &primary).await.unwrap();
        assert!(
            journal[&key]
                .active
                .contains_key(later.env.reply.as_ref().unwrap())
        );
        assert_eq!(states(memory, &later), [State::Done]);
        committed.open();
        clock.set(later_until + grace);
        memory
            .until(|m| states(m, &later).last() == Some(&State::Refused))
            .await;
        expect_gone(memory, &later);
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_sweep_held_during_reserve_verification_preserves_a_later_inbox() {
        let mut site = acknowledged_piece(60, false).await;
        let ask_id = ask_of(&site.a);
        let (primary, key) = gone_key(&ask_id);
        let short = site.a.env.until.unwrap();
        let (answer, b) = ask(&site.memory, "b", Some("a"), short).await;
        let carrier = site.asks.next().await.unwrap().unwrap();
        let (armed, verification) = tokio::sync::oneshot::channel();
        let armed = Mutex::new(Some(armed));
        let failed = AtomicBool::new(false);
        let faulty = Faulty::picked(&site.hub, {
            let (memory, primary) = (site.memory.clone(), primary.clone());
            move |call, name, _| {
                if name == primary {
                    if call == "put" && !failed.swap(true, Ordering::AcqRel) {
                        return Fault::Away;
                    }
                    if call == "get"
                        && failed.load(Ordering::Acquire)
                        && let Some(armed) = armed.lock().unwrap().take()
                    {
                        armed.send(memory.gate(&format!("get:{primary}"))).ok();
                    }
                }
                Fault::No
            }
        });
        let mut taking = std::pin::pin!(finish_take(&faulty, &site.reader, &b, carrier, answer));
        assert!(futures::poll!(&mut taking).is_pending());
        let verification = verification.await.unwrap();
        verification.reached().await;
        let inbox = site.reader.replies.pieces.lock().unwrap().active[&ask_id].inboxes
            [site.a.env.reply.as_ref().unwrap()]
        .clone();
        let held_sweep = site.memory.gate(&format!("put:{primary}"));
        let journal = site.reader.journal();
        let mut swept = std::pin::pin!(save_due(&journal, ask_id, inbox, true));
        assert!(futures::poll!(&mut swept).is_pending());
        held_sweep.reached().await;
        verification.open();
        taking.await;
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 2).await.unwrap();
        let grace = site.reader.lane.cfg.waits.get().reply_kept;
        site.clock.set(short + grace + chrono::Duration::seconds(1));
        let long = site.clock.now() + chrono::Duration::seconds(600);
        let (later, delivery) =
            ask_a(&site.memory, &site.hub, &site.reader, &mut site.asks, long).await;
        delivery.ack().await.unwrap();
        held_sweep.open();
        swept.await;
        let (_, shard) = load_gone(site.hub.as_ref(), &primary).await.unwrap();
        assert!(
            shard[&key]
                .active
                .contains_key(later.env.reply.as_ref().unwrap())
        );
        assert_eq!(states(&site.memory, &later), [State::Done]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_grace_window_reserve_take_covers_a_registration_after_verification() {
        a_registration_after_reserve_verification(true, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_in_time_reserve_take_protects_a_registration_if_its_answer_is_deferred() {
        a_registration_after_reserve_verification(false, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn restart_recovers_a_registration_that_could_not_read_the_reserve_again() {
        a_registration_after_reserve_verification(false, true).await;
    }

    async fn a_registration_after_reserve_verification(in_grace: bool, fault_after_commit: bool) {
        let mut site = acknowledged_piece(60, false).await;
        let short = site.a.env.until.unwrap();
        let grace = site.reader.lane.cfg.waits.get().reply_kept;
        if in_grace {
            site.clock.set(short + chrono::Duration::seconds(1));
        }
        let long = site.clock.now() + chrono::Duration::seconds(600);
        let (primary, key) = gone_key(&ask_of(&site.a));
        let reserve = reserve_shard(&primary);
        let registration_hub = if fault_after_commit {
            let reserve = reserve.clone();
            let read = AtomicBool::new(false);
            Faulty::picked(&site.hub, move |call, name, _| {
                if call == "get" && name == reserve && read.swap(true, Ordering::AcqRel) {
                    return Fault::Away;
                }
                Fault::No
            })
        } else {
            site.hub.clone()
        };
        let (answer, later) = ask(&site.memory, "a", None, long).await;
        let delivery = site.asks.next().await.unwrap().unwrap();
        let registration = site.memory.gate(&format!("put:{primary}"));
        let mut registering = std::pin::pin!(site.reader.request(registration_hub, &later));
        assert!(futures::poll!(&mut registering).is_pending());
        registration.reached().await;
        let taking = worker(site.root.path()).await;
        let repair = site.memory.gate(&format!("put:{primary}"));
        let faulty = Faulty::at(&site.hub, "put", &primary, Fault::Away, 1);
        take_a(&site.memory, &faulty, &taking, &mut site.asks, long).await;
        repair.reached().await;
        let _newer_repair = site.memory.gate(&format!("put:{primary}"));
        let replacement = site
            .memory
            .gate(&format!("answer:{}", later.env.reply.as_ref().unwrap()));
        registration.open();
        if fault_after_commit {
            assert!(is_away(&registering.await.unwrap_err()));
            let (_, shard) = load_gone(site.hub.as_ref(), &primary).await.unwrap();
            assert!(
                shard[&key]
                    .active
                    .contains_key(later.env.reply.as_ref().unwrap())
            );
            let (_, shard) = load_gone(site.hub.as_ref(), &reserve).await.unwrap();
            assert_eq!(shard[&key].closed.as_ref().unwrap().until, short);
        } else {
            assert_eq!(registering.await.unwrap(), Reply::refused(GONE));
            let faulty = Faulty::at(&site.hub, "get", &primary, Fault::Away, 1);
            assert!(
                site.reader
                    .journal()
                    .answer_piece(&faulty, &later, Reply::refused(GONE))
                    .await
                    .is_err()
            );
        }
        site.reader.quiesce();
        taking.quiesce();

        site.clock.set(short + grace + chrono::Duration::seconds(1));
        std::fs::remove_file(piece_file(site.root.path())).unwrap();
        let successor = worker(site.root.path()).await;
        drop(delivery);
        let replay = site.asks.next().await.unwrap().unwrap();
        assert_eq!(replay.place(), &later.place);
        replacement.open();
        if fault_after_commit {
            successor.resume_piece_cleanup(site.hub.clone());
            site.memory
                .until(|m| states(m, &later).last() == Some(&State::Refused))
                .await;
        }
        assert_eq!(
            successor
                .request(site.hub.clone(), replay.message.as_ref().unwrap())
                .await
                .unwrap(),
            Reply::refused(GONE)
        );
        site.memory
            .until(|m| states(m, &later).last() == Some(&State::Refused))
            .await;
        replay.ack().await.unwrap();
        expect_gone(&site.memory, &later);
        assert!(matches!(answer.await.unwrap(), Answer::Reply(_)));
    }

    async fn failed_renewal(site: &mut TakeFixture) -> Delivery {
        let (name, _) = gone_key(&ask_of(&site.a));
        let renewal = renew_inbox(&site.memory, &mut site.asks, &site.a, &site.clock).await;
        let faulty = Faulty::at(&site.hub, "put", &name, Fault::Away, 1);
        assert!(
            site.reader
                .request(faulty, renewal.message.as_ref().unwrap())
                .await
                .unwrap_err()
                .is::<HubError>()
        );
        renewal
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_renewal_does_not_delay_an_untaken_expiry() {
        let mut site = acknowledged_piece(850, false).await;
        let _unsettled = failed_renewal(&mut site).await;
        let (name, key) = gone_key(&ask_of(&site.a));
        site.clock
            .set(site.a.env.until.unwrap() + site.reader.lane.cfg.waits.get().reply_kept);
        let journal = site.reader.journal();
        let mut sweeping = std::pin::pin!(sweep(&journal, site.hub.clock()));
        let _ = futures::poll!(&mut sweeping);
        let (_, shard) = load_gone(site.hub.as_ref(), &name).await.unwrap();
        assert!(
            shard[&key].active.is_empty(),
            "failed renewal postponed the durable expiry"
        );
        site.memory
            .until(|m| states(m, &site.a).last() == Some(&State::Refused))
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_renewal_does_not_extend_the_shared_closure() {
        let mut site = acknowledged_piece(850, false).await;
        let _unsettled = failed_renewal(&mut site).await;
        let (name, key) = gone_key(&ask_of(&site.a));
        site.reader
            .journal()
            .answer_piece(&site.hub, &site.a, Reply::refused(GONE))
            .await
            .unwrap();
        let (_, shard) = load_gone(site.hub.as_ref(), &name).await.unwrap();
        assert_eq!(
            shard[&key].closed.as_ref().unwrap().until,
            site.a.env.until.unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_renewal_and_reserve_take_leave_the_later_inbox_available() {
        let mut site = acknowledged_piece(850, false).await;
        let _unsettled = failed_renewal(&mut site).await;
        let (primary, _) = gone_key(&ask_of(&site.a));
        let faulty = Faulty::at(&site.hub, "put", &primary, Fault::Away, 1);
        let short = site.a.env.until.unwrap();
        let grace = site.reader.lane.cfg.waits.get().reply_kept;
        take_a(&site.memory, &faulty, &site.reader, &mut site.asks, short).await;
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 2).await.unwrap();
        site.clock.set(short + grace + chrono::Duration::seconds(1));
        let long = site.clock.now() + chrono::Duration::seconds(600);
        let (_, delivery) =
            ask_a(&site.memory, &site.hub, &site.reader, &mut site.asks, long).await;
        delivery.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_renewal_is_no_longer_due_once_the_older_reply_is_pending() {
        let mut site = acknowledged_piece(850, false).await;
        let original_until = site.a.env.until.unwrap();
        let (name, key) = gone_key(&ask_of(&site.a));
        let renewal = renew_inbox(&site.memory, &mut site.asks, &site.a, &site.clock).await;
        let renewed = renewal.message.as_ref().unwrap();
        let faulty = Faulty::at(&site.hub, "put", &name, Fault::Away, 1);
        assert!(
            site.reader
                .request(faulty, renewed)
                .await
                .unwrap_err()
                .is::<HubError>()
        );
        let subject = site.a.env.reply.as_ref().unwrap();
        let held = site.memory.gate(&format!("answer:{subject}"));
        take_a(
            &site.memory,
            &site.hub,
            &site.reader,
            &mut site.asks,
            renewed.env.until.unwrap(),
        )
        .await;
        held.reached().await;
        let (_, shard) = load_gone(site.hub.as_ref(), &name).await.unwrap();
        assert_eq!(shard[&key].pending[subject].until, original_until);
        let ask = ask_of(&site.a);
        let local = site
            .reader
            .replies
            .pieces
            .lock()
            .unwrap()
            .active
            .get(&ask)
            .and_then(|piece| piece.inboxes.get(subject))
            .cloned();
        if let Some(inbox) = local {
            assert_eq!(inbox.saved.until, renewed.env.until.unwrap());
            save_due(&site.reader.journal(), ask.clone(), inbox, true).await;
        }
        assert!(
            !site
                .reader
                .replies
                .pieces
                .lock()
                .unwrap()
                .active
                .get(&ask)
                .is_some_and(|piece| piece.inboxes.contains_key(subject))
        );
        held.open();
        site.memory
            .until(|m| pending_is_empty(m, &name, &key))
            .await;
        expect_gone(&site.memory, &site.a);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reused_subject_protects_the_renewed_wait_across_takeover() {
        let mut site = acknowledged_piece(850, true).await;
        let original_until = site.a.env.until.unwrap();
        let renewed = renew_inbox(&site.memory, &mut site.asks, &site.a, &site.clock).await;
        let place = renewed.place().clone();
        let updated = renewed.message.as_ref().unwrap();
        let renewed_until = updated.env.until.unwrap();
        assert_eq!(
            serve(&site.reader, &site.hub, updated).await.state,
            State::Done
        );
        site.clock.advance(chrono::Duration::seconds(10));
        take_a(
            &site.memory,
            &site.hub,
            &site.reader,
            &mut site.asks,
            renewed_until,
        )
        .await;
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();

        site.clock
            .set(original_until + chrono::Duration::seconds(100));
        std::fs::remove_file(piece_file(site.root.path())).unwrap();
        site.memory.redeliver(&place);
        let first_replay = site.asks.next().await.unwrap().unwrap();
        assert_eq!(first_replay.place(), &place);
        assert_eq!(
            serve(
                &site.reader,
                &site.hub,
                first_replay.message.as_ref().unwrap()
            )
            .await,
            Reply::refused(GONE)
        );
        expect_gone(&site.memory, updated);
        site.reader.quiesce();
        site.clock
            .set(original_until + chrono::Duration::seconds(450));
        let successor = worker(site.root.path()).await;
        site.memory.redeliver(&place);
        let replay = site.asks.next().await.unwrap().unwrap();
        assert_eq!(replay.place(), &place);
        assert_eq!(
            serve(&successor, &site.hub, replay.message.as_ref().unwrap()).await,
            Reply::refused(GONE)
        );
        replay.ack().await.unwrap();
        expect_gone(&site.memory, updated);
    }

    async fn renew_inbox(
        memory: &MemoryHub,
        asks: &mut Deliveries,
        request: &Message,
        clock: &ScriptedClock,
    ) -> Delivery {
        let original_until = request.env.until.unwrap();
        clock.set(original_until - chrono::Duration::seconds(200));
        // JetStream uses the same subject after request and reply retention roll over.
        let subject = request.env.reply.as_ref().unwrap();
        memory.take_reply(subject).unwrap();
        let mut renewed = request.clone();
        renewed.env.until = Some(original_until + chrono::Duration::seconds(850));
        let place = memory.inject("req.builder.artifact", renewed.encode());
        let delivery = asks.next().await.unwrap().unwrap();
        assert_eq!(delivery.place(), &place);
        assert_eq!(
            delivery.message.as_ref().unwrap().env.reply.as_ref(),
            Some(subject)
        );
        delivery
    }

    #[tokio::test(start_paused = true)]
    async fn a_take_includes_inboxes_that_recovery_has_not_loaded() {
        let mut site = acknowledged_piece(600, true).await;
        site.reader.quiesce();
        let successor = worker(site.root.path()).await;
        let long = site.a.env.until.unwrap();
        let short = site.clock.now() + chrono::Duration::seconds(60);
        let (primary, key) = gone_key(&ask_of(&site.a));
        let recovery = site.memory.gate(&format!("get:{primary}"));
        successor.resume_piece_cleanup(site.hub.clone());
        recovery.reached().await;
        let (second, delivery) =
            ask_a(&site.memory, &site.hub, &successor, &mut site.asks, short).await;
        delivery.ack().await.unwrap();
        let (answer, b) = ask(&site.memory, "b", Some("a"), long).await;
        let carrier = site.asks.next().await.unwrap().unwrap();
        let faulty = Faulty::at(&site.hub, "get", &primary, Fault::Away, 1);
        let mut concurrent = None;
        match successor.request(faulty, &b).await {
            Err(error) if error.is::<HubError>() => {
                let held = site.memory.gate(&format!("put:{primary}"));
                let mut retry =
                    std::pin::pin!(finish_take(&site.hub, &successor, &b, carrier, answer));
                assert!(futures::poll!(&mut retry).is_pending());
                held.reached().await;
                let registrar = worker(site.root.path()).await;
                let middle = site.clock.now() + chrono::Duration::seconds(300);
                let (request, delivery) =
                    ask_a(&site.memory, &site.hub, &registrar, &mut site.asks, middle).await;
                delivery.ack().await.unwrap();
                concurrent = Some(request);
                held.open();
                retry.await;
            }
            result => {
                let reply = result.unwrap();
                assert_eq!(reply.state, State::Done);
                successor
                    .journal()
                    .answer_piece(&site.hub, &b, reply)
                    .await
                    .unwrap();
                expect_data(answer).await;
                carrier.ack().await.unwrap();
            }
        }
        let (_, shard) = load_gone(site.hub.as_ref(), &primary).await.unwrap();
        assert_eq!(shard[&key].closed.as_ref().unwrap().until, long);
        let mut freed = successor.replies.freed.subscribe();
        freed
            .wait_for(|n| *n == 2 + u64::from(concurrent.is_some()))
            .await
            .unwrap();
        expect_gone(&site.memory, &site.a);
        expect_gone(&site.memory, &second);
        if let Some(concurrent) = concurrent {
            expect_gone(&site.memory, &concurrent);
        }
        site.clock.set(short + chrono::Duration::seconds(1));
        std::fs::remove_file(piece_file(site.root.path())).unwrap();
        let (answer, third) = ask(&site.memory, "a", None, long).await;
        let delivery = site.asks.next().await.unwrap().unwrap();
        assert_eq!(
            serve(&successor, &site.hub, &third).await,
            Reply::refused(GONE)
        );
        delivery.ack().await.unwrap();
        assert!(matches!(answer.await.unwrap(), Answer::Reply(_)));
        recovery.open();
    }

    #[tokio::test(start_paused = true)]
    async fn a_registration_expires_after_a_lost_acknowledgement() {
        uncertain_registration(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_registration_expires_with_its_acknowledgement_held() {
        uncertain_registration(true).await;
    }

    async fn uncertain_registration(hold: bool) {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        // Drive the sweep ourselves to expose its eligibility decision immediately.
        reader.replies.pieces.lock().unwrap().swept = true;
        let until = clock.now() + chrono::Duration::seconds(10);
        let (answer, a) = ask(&memory, "a", None, until).await;
        let (name, key) = gone_key(&ask_of(&a));
        if hold {
            hub.doc_create(&name, json!({})).await.unwrap();
        }
        let held = hold.then(|| memory.gate(&format!("wrote:{name}")));
        let faulty = if hold {
            hub.clone()
        } else {
            Faulty::at(&hub, "create", &name, Fault::Lost, 1)
        };
        let mut trying = std::pin::pin!(reader.request(faulty, &a));
        if let Some(held) = &held {
            assert!(futures::poll!(&mut trying).is_pending());
            held.reached().await;
            clock.set(until);
        }
        assert!(trying.await.unwrap_err().is::<HubError>());
        let (_, journal) = load_gone(hub.as_ref(), &name).await.unwrap();
        assert_eq!(journal[&key].active.len(), 1);
        clock.set(until + reader.lane.cfg.waits.get().reply_kept);
        let journal = reader.journal();
        let mut sweeping = std::pin::pin!(sweep(&journal, hub.clock()));
        let _ = futures::poll!(&mut sweeping);
        let (_, journal) = load_gone(hub.as_ref(), &name).await.unwrap();
        assert!(
            journal[&key].active.is_empty(),
            "the committed registration was left active"
        );
        let mut freed = reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        assert!(pending_is_empty(&memory, &name, &key));
        expect_gone(&memory, &a);
        answer.await.unwrap();
        if let Some(held) = held {
            held.open();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_replay_publication_cannot_hold_the_serial_runner() {
        let mut site = take_fixture(60).await;
        let until = site.a.env.until.unwrap();
        take_a(&site.memory, &site.hub, &site.reader, &mut site.asks, until).await;
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        let held = site
            .memory
            .gate(&format!("answer:{}", site.a.env.reply.as_ref().unwrap()));
        let journal = site.reader.journal();
        let mut answer =
            std::pin::pin!(journal.answer_piece(&site.hub, &site.a, Reply::refused(GONE)));
        assert!(futures::poll!(&mut answer).is_pending());
        held.reached().await;
        let (fresh, next) = ask(
            &site.memory,
            "fresh",
            None,
            until + chrono::Duration::seconds(60),
        )
        .await;
        site.clock
            .set(until + site.reader.lane.cfg.waits.get().result_retry);
        assert!(matches!(
            futures::poll!(&mut answer),
            std::task::Poll::Ready(Err(HubError::Unreachable { .. }))
        ));
        let next_delivery = site.asks.next().await.unwrap().unwrap();
        assert_eq!(next_delivery.place(), &next.place);
        assert_eq!(
            serve(&site.reader, &site.hub, &next).await.state,
            State::Done
        );
        expect_data(fresh).await;
        next_delivery.ack().await.unwrap();
        let (name, key) = gone_key(&ask_of(&site.a));
        site.memory
            .until(|m| pending_is_empty(m, &name, &key))
            .await;
        held.open();
        site.delivery.ack().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_checkpoint_does_not_delay_another_inbox_of_the_same_ask() {
        let (site, second) = two_inboxes().await;
        let (shard, key) = gone_key(&ask_of(&site.a));
        let checkpoint = site.memory.gate(&format!("put:{shard}"));
        let grace = site.reader.lane.cfg.waits.get().reply_kept;
        let journal = site.reader.journal();
        let mut sweeping = std::pin::pin!(sweep(&journal, site.hub.clock()));
        site.clock.set(site.a.env.until.unwrap() + grace);
        assert!(futures::poll!(&mut sweeping).is_pending());
        checkpoint.reached().await;
        site.clock.set(second.env.until.unwrap() + grace);
        assert!(futures::poll!(&mut sweeping).is_pending());
        let (_, journal) = load_gone(site.hub.as_ref(), &shard).await.unwrap();
        assert!(
            journal[&key]
                .pending
                .contains_key(second.env.reply.as_ref().unwrap())
        );
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        assert_eq!(states(&site.memory, &site.a), [State::Done]);
        expect_gone(&site.memory, &second);
        checkpoint.open();
        sweeping.await;
        freed.wait_for(|n| *n == 2).await.unwrap();
        expect_gone(&site.memory, &site.a);
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_carrier_still_takes_the_previous_inbox() {
        let site = acknowledged_piece(600, true).await;
        drop(site.asks);
        let until = site.clock.now() + chrono::Duration::seconds(60);
        let (_answer, b) = ask(&site.memory, "b", Some("a"), until).await;
        let held = site.memory.gate(&format!("get:{}", key(FIRST)));
        let mut running = start(
            site.hub,
            Builder::new(Contracts::built().unwrap(), site.reader.clone()),
        )
        .await;
        held.reached().await;
        site.clock.set(until);
        held.open();
        let status = running
            .wait(|s| s.settled.contains(&b.place) || s.deferred.contains(&b.env.id))
            .await;
        assert!(status.settled.contains(&b.place));
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        expect_gone(&site.memory, &site.a);
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_already_late_carrier_takes_the_previous_inbox_without_its_build() {
        let site = acknowledged_piece(600, false).await;
        let until = site.clock.now() + chrono::Duration::seconds(60);
        let body = json!({"id":"20261218-163500-ffffff","step":"artifacts/check/report","bytes":"0-6","taken":"a"});
        let (_answer, carrier) = ask_body(&site.memory, "b", body, until).await;
        site.clock.set(until + chrono::Duration::seconds(1));
        let mut running = start(
            site.hub.clone(),
            Builder::new(Contracts::built().unwrap(), site.reader.clone()),
        )
        .await;
        running.wait(|s| s.answered.contains(&carrier.env.id)).await;
        assert_taken(&site).await;
        let mut freed = site.reader.replies.freed.subscribe();
        freed.wait_for(|count| *count == 1).await.unwrap();
        expect_gone(&site.memory, &site.a);
        let kept = site
            .memory
            .take_reply(carrier.env.reply.as_ref().unwrap())
            .unwrap();
        assert_eq!(Reply::of(&kept.body).unwrap().1, Reply::refused(LATE));
        running.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_already_late_carrier_preserves_a_renewed_reply() {
        let mut site = acknowledged_piece(2000, false).await;
        let until = site.clock.now() + chrono::Duration::seconds(850);
        let (_answer, carrier) = ask(&site.memory, "b", Some("a"), until).await;
        site.asks
            .next()
            .await
            .unwrap()
            .unwrap()
            .ack()
            .await
            .unwrap();
        // JetStream reuses the subject after its deduplication window.
        site.clock.set(until - chrono::Duration::seconds(200));
        let mut renewed = carrier.clone();
        renewed.env.until = Some(until + chrono::Duration::seconds(850));
        renewed.body.as_object_mut().unwrap().remove("taken");
        site.memory.inject("req.builder.artifact", renewed.encode());
        let delivery = site.asks.next().await.unwrap().unwrap();
        let renewed = delivery.message.as_ref().unwrap();
        assert_eq!(
            serve(&site.reader, &site.hub, renewed).await.state,
            State::Done
        );
        delivery.ack().await.unwrap();
        site.clock.set(until + chrono::Duration::seconds(1));
        let old = site.memory.inject("req.builder.artifact", carrier.encode());
        let unit = standby::Late::new(true);
        unit.begin(Builder::new(
            Contracts::built().unwrap(),
            site.reader.clone(),
        ));
        let mut running = start(site.hub.clone(), unit).await;
        running.wait(|s| s.settled.contains(&old)).await;
        assert_live_reply(&site, renewed).await;
        assert_taken(&site).await;
        running.stop().await.unwrap();
    }

    async fn assert_taken(site: &TakeFixture) {
        let (shard, key) = gone_key(&ask_of(&site.a));
        let (_, journal) = load_gone(site.hub.as_ref(), &shard).await.unwrap();
        assert_eq!(
            Some(journal[&key].closed.as_ref().unwrap().until),
            site.a.env.until
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_delivery_crossing_its_deadline_preserves_a_renewed_reply() {
        let mut site = acknowledged_piece(850, false).await;
        let renewal = renew_inbox(&site.memory, &mut site.asks, &site.a, &site.clock).await;
        let renewed = renewal.message.as_ref().unwrap();
        assert_eq!(
            serve(&site.reader, &site.hub, renewed).await.state,
            State::Done
        );
        renewal.ack().await.unwrap();
        let lookup = site.memory.gate(&format!("get:{}", key(FIRST)));
        let old = site.memory.inject("req.builder.artifact", site.a.encode());
        let mut running = start(
            site.hub.clone(),
            Builder::new(Contracts::built().unwrap(), site.reader.clone()),
        )
        .await;
        lookup.reached().await;
        site.clock.set(site.a.env.until.unwrap());
        lookup.open();
        running.wait(|s| s.settled.contains(&old)).await;
        assert_live_reply(&site, renewed).await;
        running.stop().await.unwrap();
    }

    async fn assert_live_reply(site: &TakeFixture, renewed: &Message) {
        let subject = renewed.env.reply.as_ref().unwrap();
        let kept = site.memory.take_reply(subject).unwrap();
        let (_, reply) = Reply::of(&kept.body).unwrap();
        assert_eq!(reply.state, State::Done);
        assert_eq!(reply.value.unwrap()["data"], STANDARD.encode("report"));
        let (primary, key) = gone_key(&ask_of(renewed));
        let (_, journal) = load_gone(site.hub.as_ref(), &primary).await.unwrap();
        assert!(journal[&key].closed.is_none());
        assert_eq!(Some(journal[&key].active[subject].until), renewed.env.until);
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_recovery_shard_does_not_delay_another_shard() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let former = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(600);
        let mut requests = Vec::new();
        for id in ["a", "b"] {
            let (answer, request) = ask(&memory, id, None, until).await;
            let delivery = asks.next().await.unwrap().unwrap();
            assert_eq!(serve(&former, &hub, &request).await.state, State::Done);
            expect_data(answer).await;
            delivery.ack().await.unwrap();
            let (shard, key) = gone_key(&ask_of(&request));
            let saved = Pending::new(&former.lane.cfg.host, &request).unwrap();
            former
                .journal()
                .checkpoint_at(hub.as_ref(), &shard, &key, None, Some(&saved))
                .await
                .unwrap();
            requests.push((shard, request));
        }
        former.quiesce();
        requests.sort_by(|a, b| a.0.cmp(&b.0));
        let held = memory.gate(&format!("get:{}", requests[0].0));
        let successor = worker(root.path()).await;
        successor.resume_piece_cleanup(hub);
        held.reached().await;
        let mut freed = successor.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        assert_eq!(states(&memory, &requests[0].1), [State::Done]);
        expect_gone(&memory, &requests[1].1);
        held.open();
        freed.wait_for(|n| *n == 2).await.unwrap();
        expect_gone(&memory, &requests[0].1);
    }

    #[tokio::test(start_paused = true)]
    async fn large_request_extensions_do_not_expand_the_cleanup_shard() {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, hub) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let reader = log_fixture(root.path(), hub.as_ref(), b"").await;
        let mut asks = hub.requests("builder").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(60);
        let shard = gone_key(&("tester".into(), "a".into())).0;
        let other = (0..4096)
            .map(|n| format!("large-{n}"))
            .find(|id| gone_key(&("tester".into(), id.clone())).0 == shard)
            .unwrap();
        let mut requests = Vec::new();
        for id in ["a", &other] {
            let body = json!({"id":FIRST,"step":"artifacts/check/report","bytes":"0-6","extension":"x".repeat(600 * 1024)});
            let (answer, request) = ask_body(&memory, id, body, until).await;
            let delivery = asks.next().await.unwrap().unwrap();
            assert_eq!(serve(&reader, &hub, &request).await.state, State::Done);
            expect_data(answer).await;
            delivery.ack().await.unwrap();
            requests.push(request);
        }
        let held = memory.gate(&format!(
            "answer:{}",
            requests[0].env.reply.as_ref().unwrap()
        ));
        clock.set(until + reader.lane.cfg.waits.get().reply_kept);
        held.reached().await;
        let mut freed = reader.replies.freed.subscribe();
        freed.wait_for(|n| *n == 1).await.unwrap();
        assert_eq!(states(&memory, &requests[0]), [State::Done]);
        expect_gone(&memory, &requests[1]);
        held.open();
        freed.wait_for(|n| *n == 2).await.unwrap();
        expect_gone(&memory, &requests[0]);
        for write in memory.writes().into_iter().filter(|w| w.name == shard) {
            assert!(serde_json::to_vec(&write.value).unwrap().len() < 4096);
        }
    }
}
