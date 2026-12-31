//! The kit has one consumer cursor. Hand off transient failures to a
//! durable FIFO for the assigned task before releasing that cursor.
//! The single kit producer appends immutable slots. A task's single
//! worker advances its cursor after publication, refusal or a kit skip.
//! It runs while the queue holds a Ready, whatever the settings say now.
use super::{
    Attempt, Handled, Hub, Ingress, Message, Result, Stop, Work, about_of, apply, checked, digest,
    hub_away, lookup, named, refusals, refused, reject, resume_unskip, retry, task_of,
    unless_published,
};
use crate::adaptor::read::{backoff, pause, transient_lookup};
use crate::adaptor::recovery;
use futures::stream::{FuturesUnordered, StreamExt};
use hgl_ai_kit::{
    Aside, Check, Place, Revision, Revisions,
    hub::{EVENTS, is_id},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::{sync::Notify, task::JoinSet};

const RETRY: &str = "doc.forge.retry.";

/// The queues that hold a Ready or have just been given one, by the key of
/// their cursor.
#[derive(Default)]
pub(in crate::adaptor) struct Queues {
    rows: Mutex<BTreeMap<String, Queue>>,
    wake: Notify,
}

struct Queue {
    /// The health check's.
    name: String,
    running: bool,
    /// A Ready can have come since the worker looked last.
    more: bool,
    /// Why the worker got no further, where the Ready's own record cannot say so:
    /// the kit still has the delivery, or the hub is away.
    why: Option<String>,
}

impl Queues {
    fn rows(&self) -> MutexGuard<'_, BTreeMap<String, Queue>> {
        self.rows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The key and the name of each, and what its worker waits for.
    fn shown(&self) -> Vec<(String, String, Option<String>)> {
        let rows = self.rows();
        let shown = |(key, q): (&String, &Queue)| (key.clone(), q.name.clone(), q.why.clone());
        rows.iter().map(shown).collect()
    }

    fn name(&self, key: &str) -> String {
        let name = self.rows().get(key).map(|queue| queue.name.clone());
        name.unwrap_or_default()
    }

    fn waits(&self, key: &str, why: Option<String>) {
        if let Some(queue) = self.rows().get_mut(key) {
            queue.why = why;
        }
    }

    fn start(&self, key: &str, name: String) {
        let mut rows = self.rows();
        let (running, why) = match rows.remove(key) {
            Some(queue) => (queue.running, queue.why),
            None => (false, None),
        };
        let queue = Queue {
            name,
            running,
            more: true,
            why,
        };
        rows.insert(key.to_owned(), queue);
        self.wake.notify_one();
    }

    fn take(&self) -> Option<String> {
        let mut rows = self.rows();
        let (key, queue) = rows.iter_mut().find(|(_, queue)| !queue.running)?;
        (queue.running, queue.more) = (true, false);
        Some(key.clone())
    }

    async fn next(&self) -> String {
        loop {
            if let Some(key) = self.take() {
                return key;
            }
            self.wake.notified().await;
        }
    }

    /// The worker found its queue empty. Whether it ends: a Ready that was
    /// saved since then keeps it.
    fn end(&self, key: &str) -> bool {
        let mut rows = self.rows();
        match rows.get_mut(key) {
            Some(queue) if queue.more => {
                queue.more = false;
                false
            }
            _ => {
                rows.remove(key);
                true
            }
        }
    }
}

fn check_name(repo: &str, issue: u64) -> String {
    format!("ready-{repo}-{issue}")
}

struct Cursor {
    key: String,
    revision: Option<Revision>,
    next: u64,
}

impl Cursor {
    async fn load(hub: &dyn Hub, key: &str) -> Result<Self> {
        let key = key.to_owned();
        let saved = hub.doc_get(&key).await.map_err(|_| hub_away())?;
        let (revision, next) = match saved {
            Some(doc) => (Some(doc.revision), doc.value.as_u64().ok_or_else(hub_away)?),
            None => (None, 0),
        };
        Ok(Self {
            key,
            revision,
            next,
        })
    }

    async fn slot(&self, hub: &dyn Hub) -> Result<Option<Value>> {
        let slot = format!("{}.{}", self.key, self.next);
        let saved = hub.doc_get(&slot).await.map_err(|_| hub_away())?;
        Ok(saved.map(|doc| doc.value))
    }

    async fn front(&self, hub: &dyn Hub) -> Result<Option<Work>> {
        let slot = self.slot(hub).await?;
        slot.map(|work| serde_json::from_value(work).map_err(|_| hub_away()))
            .transpose()
    }

    async fn advance(self, hub: &dyn Hub) -> Result<()> {
        let next = json!(self.next + 1);
        match self.revision {
            Some(r) => hub.doc_update(&self.key, next, r).await,
            None => hub.doc_create(&self.key, next).await,
        }
        .map_err(|_| hub_away())?;
        Ok(())
    }
}

pub(in crate::adaptor) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    let mut outcome = receive(ingress, hub, msg).await;
    if let Err(Stop::Refused(refusal)) = outcome {
        outcome = Err(match about_of(msg) {
            Some(about) => refused::publish(hub, &msg.env.id, about, refusal)
                .await
                .map_or_else(|stop| stop, Stop::Refused),
            None => Stop::Unpublished(refusal.line),
        });
    }
    let handled = outcome.err().map_or(Handled::Done, Handled::from);
    if let Handled::Refused(why) = &handled {
        let quoted = ingress.refusals.quoted();
        ingress.refusals.add(hub, task_of(msg, quoted), why);
    }
    handled
}

/// Whether the operator's unskip gives this message again.
pub(in crate::adaptor) async fn leased(hub: &dyn Hub, msg: &Message) -> Result<bool> {
    let name = format!("doc.forge.aside.{}", msg.env.id);
    let aside = match hub.doc_get(&name).await {
        Ok(doc) => doc,
        Err(e) if transient_lookup(&e) => {
            // A kit skip must have set the delivery aside before unskip.
            // Return ordinary delivery failures to the kit for retry.
            let held = held_key(&msg.env.id);
            if !lookup(hub, &held).await?.is_some_and(|doc| {
                matches!(doc.value["hold"].as_str(), Some("aside" | "termed"))
                    && doc.value["place"] == json!(msg.place)
            }) {
                return Err(hub_away());
            }
            backoff(hub).await;
            lookup(hub, &name).await?
        }
        Err(_) => return Err(hub_away()),
    };
    let Some(doc) = aside else {
        return Ok(false);
    };
    let other = || reject("the message that was set aside under this id is another one");
    let aside: Aside = serde_json::from_value(doc.value).map_err(|_| other())?;
    if aside.place != msg.place || aside.unskip.is_none() {
        return Err(other());
    }
    Ok(true)
}

async fn unskip(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<()> {
    if resume_unskip(ingress, hub, msg).await? {
        return Ok(());
    }
    let saved = lookup(hub, &source(&msg.env.id)).await?;
    // An answer that is out in part holds, whatever the settings say now.
    let came = |doc: &hgl_ai_kit::Doc| {
        doc.value["message"] == msg.to_json() && doc.value["place"] == json!(msg.place)
    };
    if saved.as_ref().is_some_and(came)
        && let Some(about) = about_of(msg)
        && let Some(refusal) = refused::complete(hub, &msg.env.id, about).await?
    {
        return Err(Stop::Refused(refusal));
    }
    let work = checked(ingress, hub, msg, Attempt::Unskip).await?;
    // The kit can skip before deferral. Its aside alone cannot
    // prove which branch and writer the original delivery came for.
    let unproved = || reject("the Ready was skipped before it was saved: send a new Ready");
    if saved.ok_or_else(unproved)?.value != original(&work, msg) {
        return Err(reject(
            "the writer, the branch or the forge changed after the Ready came: send a new Ready",
        ));
    }
    apply(ingress, hub, &work, Attempt::Unskip, None).await
}

async fn receive(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Result<()> {
    // A kit unskip must finish inline under its fenced hub. Reconcile
    // a prior commit before asking whether new work is still authorized.
    if leased(hub, msg).await? {
        // The operator has the answer, and can put it right and ask again.
        return unskip(ingress, hub, msg).await.map_err(Stop::unpublished);
    }
    let work = match checked(ingress, hub, msg, Attempt::Delivery).await {
        Ok(work) => work,
        Err(stop) => {
            return unless_published(
                ingress,
                hub,
                named(msg),
                &msg.env.id,
                stop,
                Attempt::Delivery,
            )
            .await;
        }
    };
    let key = format!("{RETRY}{}", digest(&(&work.repo, work.issue)));
    let wake = || {
        let name = check_name(&work.repo, work.issue);
        ingress.queues.start(&key, name);
    };
    let mut cursor = Cursor::load(hub, &key).await?;
    // Also a slot that the worker cannot read keeps its place. Only this
    // task waits for it.
    let mut pending = cursor.slot(hub).await?;
    // A worker can retire a slot between our cursor read and slot read.
    // Never reuse a retired position, even when the queue looks empty.
    if pending.is_none() && Cursor::load(hub, &key).await?.next > cursor.next {
        return Err(hub_away());
    }
    if pending.is_none() {
        match apply(ingress, hub, &work, Attempt::Delivery, None).await {
            Err(Stop::Stuck(_)) => (),
            outcome => return outcome,
        }
    }
    // Resolve a lost append reply without duplicating a queued Ready.
    while let Some(older) = pending {
        if older["id"] == work.id {
            wake();
            return Ok(());
        }
        cursor.next += 1;
        pending = cursor.slot(hub).await?;
    }
    if Cursor::load(hub, &key).await?.next > cursor.next {
        return Err(hub_away());
    }
    // Keep the whole original at its place for skip, independently of
    // the event retention window. A lost write reply is safe to replay.
    let name = source(&work.id);
    let original = original(&work, msg);
    match hub.doc_get(&name).await.map_err(|_| hub_away())? {
        Some(saved) if saved.value != original => {
            return Err(reject(
                "another Ready is saved under this id: send a new Ready",
            ));
        }
        Some(_) => (),
        None => {
            hub.doc_create(&name, original)
                .await
                .map_err(|_| hub_away())?;
        }
    }
    let slot = format!("{}.{}", cursor.key, cursor.next);
    // A lost reply can hide a committed slot. Even if the kit skips the
    // original delivery before retry, the worker must observe settlement.
    recovery::mark(hub, &slot).await.map_err(|_| hub_away())?;
    let appended = hub.doc_create(&slot, json!(work)).await;
    wake();
    appended.map(|_| ()).map_err(|_| hub_away())
}

pub(in crate::adaptor) fn held_key(id: &str) -> String {
    format!("doc.forge.stuck.{id}")
}

fn source(id: &str) -> String {
    format!("doc.forge.deferred.{id}")
}

fn original(work: &Work, msg: &Message) -> Value {
    json!({"assignment":work.assignment,"message":msg.to_json(),"place":msg.place})
}

enum Front {
    Settled,
    Retry,
}

// Cooperate with the kit's documented doc.<unit>.stuck protocol
// (kit/README.md). Only after settlement of the original delivery does
// this FIFO become the consumer. The kit alone owns the aside, the
// override receipt and the transition from aside to termed.
//
// A skip takes only a `stuck` record. Provider reads can wait on the forge
// for a long time, so the record stays `stuck` through them, and a skip
// stops the retry there as a restart would. The retry takes the record as
// `trying` for the writes alone. Both go by the same revision, so a Ready
// that was skipped never starts a write.
pub(in crate::adaptor) struct Held<'a> {
    hub: &'a dyn Hub,
    key: String,
    record: Value,
    revision: Revision,
}

impl<'a> Held<'a> {
    // `None`: the kit has terminated it.
    async fn take(hub: &'a dyn Hub, id: &str) -> Result<Option<Self>> {
        let original = hub
            .doc_get(&source(id))
            .await
            .map_err(|_| hub_away())?
            .ok_or_else(hub_away)?
            .value;
        let place = serde_json::from_value(original["place"].clone()).map_err(|_| hub_away())?;
        let message = original["message"].clone();
        Self::of(hub, id, place, message, "retrying deferred Ready").await
    }

    /// As [`Self::take`], for a message that its own queue keeps whole.
    pub(in crate::adaptor) async fn of(
        hub: &'a dyn Hub,
        id: &str,
        place: Place,
        message: Value,
        why: &str,
    ) -> Result<Option<Self>> {
        if !hub
            .settled(hub.identity(), crate::adaptor::ROLE, &place)
            .await
            .map_err(|_| hub_away())?
        {
            return Err(retry(
                "the hub has not yet settled the delivery of the Ready",
            ));
        }
        let key = held_key(id);
        let mut record = json!({
            "place": place,
            "message": message,
            "consumer": hub.identity(),
            "hold": "stuck",
            "why": why
        });
        let revision = match hub.doc_get(&key).await.map_err(|_| hub_away())? {
            None => hub.doc_create(&key, record.clone()).await,
            Some(doc) => {
                if doc.value["place"] != record["place"] || doc.value["consumer"] != hub.identity()
                {
                    return Err(hub_away());
                }
                match doc.value["hold"].as_str() {
                    Some("termed") => return Ok(None),
                    Some("aside") => return Err(hub_away()),
                    Some("stuck") => record["why"] = doc.value["why"].clone(),
                    // A past marker can also be from a kit retry of the
                    // original handoff. Replaying uses the original Ready ID.
                    Some("trying" | "past") => (),
                    _ => return Err(hub_away()),
                }
                if doc.value == record {
                    Ok(doc.revision)
                } else {
                    hub.doc_update(&key, record.clone(), doc.revision).await
                }
            }
        }
        .map_err(|_| hub_away())?;
        Ok(Some(Self {
            hub,
            key,
            record,
            revision,
        }))
    }

    /// The place of the original in EVT.
    pub(super) fn event(&self) -> Option<u64> {
        let place = serde_json::from_value::<Place>(self.record["place"].clone()).ok()?;
        (place.stream == EVENTS).then_some(place.seq)
    }

    async fn set(&mut self, hold: &str) -> Result<()> {
        self.record["hold"] = json!(hold);
        self.revision = self
            .hub
            .doc_update(&self.key, self.record.clone(), self.revision)
            .await
            .map_err(|_| hub_away())?;
        Ok(())
    }

    /// From here a skip waits. An error means that a skip came first.
    pub(in crate::adaptor) async fn writing(&mut self) -> Result<()> {
        self.set("trying").await
    }

    /// The writes are over, and slow reads follow.
    pub(in crate::adaptor) async fn written(&mut self) -> Result<()> {
        self.set("stuck").await
    }

    /// It is done with, and a skip comes too late.
    pub(in crate::adaptor) async fn past(&mut self) -> Result<()> {
        self.set("past").await
    }

    /// It is tried again later. On a conflict a skip has it, and the next try sees that.
    pub(in crate::adaptor) async fn waits(&mut self, why: &str) {
        if self.record["hold"] != "stuck" || self.record["why"] != json!(why) {
            self.record["why"] = json!(why);
            let _ = self.set("stuck").await;
        }
    }
}

// The forge can stay down for hours. Each retry repeats all its reads.
fn delay(failures: u32) -> i64 {
    1 << failures.min(5)
}

pub(super) const NO_ROW: &str = "the repository has no row in the settings";
pub(super) const FOLLOWED: &str = "v3 only follows the repository, by the landing settings";

/// The operator's command that sets this message aside.
fn skip_of(id: &str) -> String {
    format!("`hgl-ai forge override skip {id} --reason TEXT`")
}

/// Once the kit has terminated what `watch` follows, by a skip.
async fn termed(watch: &mut Revisions) -> Result<Front> {
    while let Some(Ok(doc)) = watch.next().await {
        if doc.value["hold"] == "termed" {
            return Ok(Front::Settled);
        }
    }
    Err(hub_away())
}

/// A slot that this version cannot read. It writes nothing, and a skip ends it.
async fn run_unread(ingress: &Ingress, key: &str, slot: &Value, failures: u32) -> Result<Front> {
    let hub = ingress.hub.as_ref();
    let id = slot["id"].as_str().filter(|id| is_id(id));
    let id = id.ok_or_else(|| retry("its place in the queue is not readable"))?;
    let Some(mut held) = Held::take(hub, id).await? else {
        return Ok(Front::Settled);
    };
    let mut watch = hub.doc_watch(&held.key).await.map_err(|_| hub_away())?;
    let why = "another version of the adaptor saved it, and this one cannot read it";
    held.waits(why).await;
    ingress.queues.waits(key, Some(why.into()));
    tokio::select! {
        done = termed(&mut watch) => done,
        () = pause(hub, delay(failures)) => Ok(Front::Retry),
    }
}

async fn run_front(ingress: &Ingress, key: &str, work: &Work, failures: u32) -> Result<Front> {
    let hub = ingress.hub.as_ref();
    let Some(mut held) = Held::take(hub, &work.id).await? else {
        return Ok(Front::Settled);
    };
    let mut watch = hub.doc_watch(&held.key).await.map_err(|_| hub_away())?;
    // From here its own record says what it waits for.
    ingress.queues.waits(key, None);
    let termed = termed(&mut watch);
    tokio::pin!(termed);
    let mut outcome = tokio::select! {
        // A skip releases the next item without waiting for the forge.
        done = &mut termed => return done,
        outcome = apply(ingress, hub, work, Attempt::Delivery, Some(&mut held)) => outcome,
    };
    // A skip now waits until the hub has the refusal's event, or came first. Else an
    // unskip could publish the Ready before its refusal.
    if matches!(outcome, Err(Stop::Refused(_)))
        && let Err(stop) = held.writing().await
    {
        outcome = Err(stop);
    }
    if let Err(Stop::Stuck(why)) = outcome {
        if held.record["hold"] != "stuck" || held.record["why"] != json!(why) {
            if held.record["why"] != json!(why) {
                tracing::warn!(repo=%work.repo,issue=work.issue,%why,"deferred Ready waits");
            }
            held.record["why"] = json!(why);
            // On a conflict a skip has it. Its next step is `termed`.
            let _ = held.set("stuck").await;
        }
        return tokio::select! {
            done = termed => done,
            () = pause(hub, delay(failures)) => Ok(Front::Retry),
        };
    }
    let ended = async {
        if let Err(Stop::Refused(refusal)) = outcome {
            let refusal = refused::publish(hub, &work.id, work.about(), refusal).await?;
            let reason = refusal.line;
            tracing::warn!(repo=%work.repo,issue=work.issue,%reason,"deferred Ready refused");
            ingress.refusals.add(hub, work.task(), &reason);
        }
        held.past().await
    }
    .await;
    if ended.is_err() {
        // It is tried again, and a skip can take it until then.
        let _ = held.written().await;
    }
    ended.map(|()| Front::Settled)
}

pub(in crate::adaptor) async fn checks(ingress: &Ingress, hub: &dyn Hub) -> Vec<Check> {
    let queues = ingress.queues.shown();
    let mut checks = Vec::new();
    for (key, name, early) in queues {
        let front = async { Cursor::load(hub, &key).await?.front(hub).await }.await;
        match front {
            Ok(None) => (),
            Ok(Some(work)) => {
                let repair = match ingress.rows.of(&work.repo) {
                    Some(_) => "repair what it names",
                    None if ingress.rows.followed().has(&work.repo) => {
                        "take the line `followed` out of the landing settings"
                    }
                    None => "put the repository's [[forge.ready]] row back",
                };
                // Of its last attempt, unless the worker has not got as far since.
                let held = hub.doc_get(&held_key(&work.id)).await.ok().flatten();
                let last = held.as_ref().and_then(|doc| doc.value["why"].as_str());
                let why = early.as_deref().or(last);
                let why = why.map(|why| format!(": {why}")).unwrap_or_default();
                checks.push(Check::fail(
                    name,
                    format!("Ready {} is pending{why}", work.id),
                    format!("{repair}, or run {}", skip_of(&work.id)),
                ));
            }
            Err(_) => {
                let slot = async { Cursor::load(hub, &key).await?.slot(hub).await }.await;
                let slot = slot.ok().flatten().unwrap_or_default();
                let fix = match slot["id"].as_str().filter(|id| is_id(id)) {
                    Some(id) => format!("run the version that saved it, or {}", skip_of(id)),
                    None => "check hub access, or run the version that saved it".into(),
                };
                let detail = format!("cannot read the pending Ready of {key}");
                checks.push(Check::fail(name, detail, fix));
            }
        }
    }
    checks.push(refusals::check(ingress));
    checks
}

/// The queues that a stop left. One that cannot be read has no task's name.
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    let hub = ingress.hub.as_ref();
    let mut tasks = BTreeMap::<String, Vec<(u64, String)>>::new();
    for slot in ingress.outstanding(RETRY).await? {
        let Some((key, seq)) = slot
            .rsplit_once('.')
            .filter(|(key, _)| key.starts_with(RETRY))
        else {
            // An old cursor. Only its slots carry work.
            ingress.retire(&slot).await?;
            continue;
        };
        let seq = seq
            .parse()
            .map_err(|_| crate::invalid(format!("invalid Ready slot {slot}")))?;
        tasks.entry(key.to_owned()).or_default().push((seq, slot));
    }
    for (key, slots) in tasks {
        let task = key.trim_start_matches(RETRY);
        let next = match ingress.get(&key).await? {
            None => 0,
            Some(doc) => match doc.value.as_u64() {
                Some(next) => next,
                None => {
                    ingress.queues.start(&key, format!("ready-{task}"));
                    continue;
                }
            },
        };
        for (seq, slot) in slots {
            if seq > next {
                continue;
            }
            if let Some(doc) = ingress.get(&slot).await? {
                if seq == next {
                    let name = serde_json::from_value::<Work>(doc.value)
                        .map(|work| check_name(&work.repo, work.issue))
                        .unwrap_or_else(|_| format!("ready-{task}"));
                    ingress.queues.start(&key, name);
                    continue;
                }
                if hub.doc_delete(&slot, doc.revision).await.is_err() {
                    continue;
                }
            }
            ingress.retire(&slot).await?;
        }
    }
    Ok(())
}

async fn drain_one(ingress: &Ingress, key: &str, failures: &mut u32) -> Result<bool> {
    let hub = ingress.hub.as_ref();
    let cursor = Cursor::load(hub, key).await?;
    let name = format!("{}.{}", cursor.key, cursor.next);
    let Some(doc) = hub.doc_get(&name).await.map_err(|_| hub_away())? else {
        return Ok(false);
    };
    let slot = doc.value;
    let front = match serde_json::from_value::<Work>(slot.clone()) {
        Ok(work) => run_front(ingress, key, &work, *failures).await?,
        Err(_) => run_unread(ingress, key, &slot, *failures).await?,
    };
    match front {
        Front::Settled => {
            *failures = 0;
            let ticket = recovery::ticket(hub, &name).await.map_err(|_| hub_away())?;
            cursor.advance(hub).await?;
            // A stop here leaves the slot for the startup pass. The original
            // stays under its own key for skip and unskip.
            if hub.doc_delete(&name, doc.revision).await.is_ok() {
                recovery::clear(hub, &name, ticket).await;
            }
        }
        Front::Retry => *failures = failures.saturating_add(1),
    }
    Ok(true)
}

async fn drain(ingress: &Ingress, key: String) {
    let mut failures = 0;
    let mut logged = None;
    loop {
        match drain_one(ingress, &key, &mut failures).await {
            Ok(more) => {
                logged = None;
                ingress.queues.waits(&key, None);
                if !more && ingress.queues.end(&key) {
                    return;
                }
            }
            Err(stop) => {
                let why = stop.why();
                if logged.as_ref() != Some(&why) {
                    let queue = ingress.queues.name(&key);
                    tracing::warn!(%queue,%why,"deferred Ready waits");
                    logged = Some(why.clone());
                }
                ingress.queues.waits(&key, Some(why));
                backoff(ingress.hub.as_ref()).await;
            }
        }
    }
}

/// One worker for each queue, from its first Ready until it is empty.
pub(in crate::adaptor) fn workers(ingress: &Arc<Ingress>) -> JoinSet<()> {
    let ingress = ingress.clone();
    let mut set = JoinSet::new();
    set.spawn(async move {
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                key = ingress.queues.next() => running.push(drain(&ingress, key)),
                Some(()) = running.next() => (),
            }
        }
    });
    set
}

#[cfg(test)]
mod tests {
    use super::{Queues, Work};
    use serde_json::json;

    #[test]
    fn a_ready_queued_with_no_worker_is_the_implementors() {
        let old = json!({"repo":"demo","issue":12,"host":"host-a","branch":"tasks/demo-12",
            "assignment":"a","id":"first","head":"b","pr":null});
        let work: Work = serde_json::from_value(old).unwrap();
        assert_eq!(work.worker, "impl");
    }

    #[test]
    fn a_ready_that_comes_as_its_worker_ends_is_not_left() {
        let queues = Queues::default();
        queues.start("a", "ready-a-1".into());
        assert_eq!(queues.take().as_deref(), Some("a"));
        assert_eq!(queues.take(), None);
        // The worker saw no slot, and one was saved before it could end.
        queues.start("a", "ready-a-1".into());
        assert_eq!(queues.take(), None, "one worker for each task");
        assert!(!queues.end("a"));
        assert!(queues.end("a"));
        assert!(queues.shown().is_empty());
        queues.start("a", "ready-a-1".into());
        assert_eq!(queues.take().as_deref(), Some("a"));
    }

    #[test]
    fn retries_back_off_to_a_bound() {
        let delays = [0, 1, 2, 3, 4, 5, 6, u32::MAX].map(super::delay);
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 32, 32]);
    }
}
