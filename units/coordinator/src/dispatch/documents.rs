use super::*;

pub(super) fn token(part: &str) -> Result<String> {
    hgl_ai_kit::key_token(part).map_err(anyhow::Error::msg)
}

pub(super) async fn save(hub: &dyn Hub, key: &str, old: Option<&Doc>, value: Value) -> Result<()> {
    match old {
        Some(d) if d.value == value => (),
        Some(d) => {
            hub.doc_update(key, value, d.revision).await?;
        }
        None => {
            hub.doc_create(key, value).await?;
        }
    }
    Ok(())
}

/// Publish saved transitions under their original IDs, then commit the cleared outbox.
pub(super) async fn publish_pending(
    hub: &dyn Hub,
    key: &str,
    revision: Option<Revision>,
    pending: impl IntoIterator<Item = hgl_ai_kit::Draft>,
    cleared: Value,
) -> Result<Revision> {
    for draft in pending {
        if routing::published(hub, &draft, None).await?.is_none() {
            hub.publish(draft).await?;
        }
    }
    crate::evidence::save(hub, key, revision, cleared).await
}

/// Why this worker's document cannot be read, if so.
pub(super) async fn unread_worker(hub: &dyn Hub, w: &Worker) -> Result<Option<Unreadable>> {
    let key = closing::doc_key(&w.seat())?;
    let mut s = Snapshot::default();
    if let Some(doc) = hub.doc_get(&key).await? {
        s.take(&key, &doc.value);
    }
    Ok(s.unread.into_values().next().map(Unreadable))
}

/// The same for the worker that this event is of.
pub(super) async fn unread_by(hub: &dyn Hub, m: &Message) -> Result<Option<Unreadable>> {
    let seat = match &m.env.seat_parts {
        Some(parts) if m.env.kind == "evt.roles.blocked" => serde_json::to_value(&parts.seat)?,
        _ if m.env.kind == "evt.builder.not_run" => m.body["notify_parts"].clone(),
        _ => m.body["seat"].clone(),
    };
    match serde_json::from_value::<Worker>(seat) {
        Ok(w) => unread_worker(hub, &w).await,
        Err(_) => Ok(None),
    }
}

pub(super) async fn documents(hub: &dyn Hub, keys: Vec<String>, reads: usize) -> Result<Vec<Doc>> {
    // One after the other, each would cost a round trip to the hub (#4679).
    futures::stream::iter(keys)
        .map(|name| async move {
            let doc = hub.doc_get(&name).await?;
            doc.context("document moved during admission")
        })
        .buffered(reads)
        .try_collect()
        .await
}

pub(crate) async fn rules(hub: &dyn Hub) -> Result<Rules> {
    rules_of(&hub.doc_get(RULES).await?.context("no rules document")?)
}

/// The rules of this document, which they keep.
pub(super) fn rules_of(doc: &Doc) -> Result<Rules> {
    rules_from(std::sync::Arc::new(doc.clone()))
}

/// The rules of this shared document, which they keep.
pub(super) fn rules_from(doc: std::sync::Arc<Doc>) -> Result<Rules> {
    let mut rules: Rules = serde_json::from_value(doc.value.clone())?;
    rules.doc = Some(doc);
    Ok(rules)
}

#[derive(PartialEq)]
pub(super) enum Evidence {
    Written,
    Voided,
    Unknown,
}

// A retry can be refused by the kit before reaching the bridge. Only the
// seat's binding history can establish whether a previous attempt wrote.
pub(super) async fn reconcile(
    (hub, reading): (&dyn Hub, &Reading),
    step: &Bind<'_>,
    reason: &str,
    deferred: &mut Option<Waiting>,
) -> Result<Evidence> {
    let binding = step.binding;
    let mut running = None;
    let key = closing::doc_key(&step.worker.seat())?;
    let doc = hub.doc_get(&key).await?.map(|d| d.value);
    reading.seen(&key, doc.as_ref());
    if let Some(doc) = doc.filter(|doc| closing::is_of(doc, step.worker)) {
        // Look for our write first, even if another step has since bound
        // the worker. Otherwise a consumed number can never arrive late.
        let mut fenced = doc["cleared"] == true && step.life.is_none();
        for entry in doc["bindings"].as_array().into_iter().flatten() {
            if entry["step"] == step.id {
                let written = Binding::deserialize(entry).map_err(|e| {
                    let seat = step.worker.seat().written();
                    Unreadable(format!("the binding of {seat} cannot be read: {e}"))
                })?;
                ensure!(written == *binding, "conflicting binding for step");
                if entry["void"] == true {
                    return Ok(Evidence::Voided);
                }
                // Also one with no `life`, from a coordinator that sent none
                // (#4450). It is in force: as void, its worker would get no
                // end note, and each new pick would ask for its number again.
                return Ok(Evidence::Written);
            }
            fenced |= entry["number"]
                .as_u64()
                .is_some_and(|n| n >= binding.number);
        }
        if fenced
            || doc["voided"]
                .as_array()
                .is_some_and(|numbers| numbers.iter().any(|n| *n == binding.number))
        {
            return Ok(Evidence::Voided);
        }
        running = doc["turn"]["id"].as_str().map(str::to_owned);
    }
    // The part that cannot be read could show it.
    if let Some(unread) = unread_worker(hub, step.worker).await? {
        return Err(unread.into());
    }
    let reason = reason.to_ascii_lowercase();
    if running.is_some() || (reason.contains("turn") && reason.contains("run")) {
        *deferred = Some(Waiting {
            worker: step.worker.clone(),
            turn: running,
            after: step.trigger,
            after_in: step.trigger_in,
        });
    }
    Ok(Evidence::Unknown)
}

/// The places taken now, as a decision counts them. This only reads: the
/// records are written and tidied by the steps that run beside it.
pub(crate) async fn places(hub: &dyn Hub, reading: Reading) -> Result<Snapshot> {
    let Some(doc) = hub.doc_get(KEY).await? else {
        return reading.seats(hub, &[]).await;
    };
    let mut journal: Journal = crate::evidence::decode(hub, doc.value).await?;
    journal.reading = reading;
    let mut s = journal.bound(hub).await?;
    let own = &journal.row.task;
    let bound = s.workers.iter().filter(|(_, h)| !h.cleared);
    let bound = bound.map(|(w, _)| w).chain(s.pending.keys());
    let tasks: BTreeSet<_> = bound
        .map(|w| &w.task)
        .filter(|t| *t != own)
        .cloned()
        .collect();
    s.tasks.insert(own.clone(), journal.row.work.clone());
    for task in tasks {
        let Some(doc) = hub.doc_get(&Row::key(&task)).await? else {
            continue;
        };
        let mut row = crate::evidence::decode::<Archive>(hub, doc.value)
            .await?
            .row;
        s.set_aside(&task, &row.work.prior, row.reopened());
        row.work.control = row.control(&s);
        s.tasks.insert(task, row.work);
    }
    Ok(s)
}

/// Read a record of the coordinator beside the steps that write it. A write can
/// collect the parts of the revision that is read here: then read the next one.
pub(super) async fn beside<T: serde::de::DeserializeOwned>(
    hub: &dyn Hub,
    key: &str,
) -> Result<Option<T>> {
    Ok(beside_dated(hub, key).await?.map(|(record, _)| record))
}

pub(super) async fn beside_dated<T: serde::de::DeserializeOwned>(
    hub: &dyn Hub,
    key: &str,
) -> Result<Option<(T, hgl_ai_kit::Time)>> {
    loop {
        let Some(doc) = hub.doc_get(key).await? else {
            return Ok(None);
        };
        match crate::evidence::decode(hub, doc.value).await {
            Ok(record) => return Ok(Some((record, doc.created))),
            Err(e) => {
                let now = hub.doc_get(key).await?;
                if now.is_none_or(|now| now.revision == doc.revision) {
                    return Err(e);
                }
            }
        }
    }
}

/// Those of these open questions that hold each of these tasks, by every pull
/// request that the coordinator knows of it. This only reads.
pub(crate) async fn holding(
    hub: &dyn Hub,
    reading: &Reading,
    open: &Questions,
    tasks: BTreeSet<Task>,
) -> Result<Vec<(Task, Vec<crate::question::Question>)>> {
    let mut found = Vec::new();
    if tasks.is_empty() {
        return Ok(found);
    }
    let pool = beside::<Journal>(hub, KEY).await?.map(|j| j.row);
    for task in tasks {
        let questions = match &pool {
            Some(row) if row.task == task => row.asks_of(hub, reading, open).await?,
            _ => {
                let row = Row::look(hub, &task).await?;
                row.asks_of(hub, reading, open).await?
            }
        };
        found.push((task, questions));
    }
    Ok(found)
}

/// What says which account can take a worker, as one step reads it.
pub(super) struct Accounts {
    pub(super) rules: std::sync::Arc<Rules>,
    pub(super) usage: Vec<crate::UsageRecord>,
    pub(super) signed_out: BTreeSet<allowance::Login>,
    pub(super) now: Time,
}

/// A bridge gave no answer to a bind, or to its void. The outcome is not known,
/// so the task keeps its place, and no other task waits for it (#4239).
#[derive(Debug)]
pub(super) struct Unanswered {
    pub(super) host: String,
    pub(super) why: String,
    /// It was asked now, and not left out since the host is known to be silent.
    pub(super) asked: bool,
}

/// The mix gives a helper's role no account for the task's class, so no wait ends
/// with the ask served (#4333). The asker is told at once (`helper.rs`). Any other
/// error of [`Dispatch::reserve_ask`] is no such refusal.
#[derive(Debug, PartialEq, Eq)]
pub struct NotInMix {
    pub role: String,
    /// The role has a row with an account, but none for this class.
    pub class: Option<Complexity>,
}

/// A seat document of the task cannot be read. The task waits until it can,
/// and no other task waits for it (#4394).
#[derive(Debug)]
pub(super) struct Unreadable(pub(super) String);
