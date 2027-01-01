//! One answer per rebuild request. Keep the checked change before touching
//! the target, then remember the revision that the target write returned.
//! A thread or a timeline is restored with all its parts: `attempt_parts`.
use super::*;
use hgl_ai_kit::{Doc, Revision};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const NO_EVENTS: &str = "no events for that key";
const LOST: &str = "the journal of this rebuild was lost, so whether it acted is not known: \
    read the document, and ask again under a new ID";
// What to do where the record is too large. A rebuild drops the picture and the
// saved one, also where it refuses. So the next event folds everything.
const FOLDED: &str = "so this document is left to the next event or start, \
    which folds every document again";
const STRAY: &str = "and no event gives this document, so nothing else withdraws it: \
    it needs a larger record (hgl-ai#4777)";
const PARTS: &str = "so give a shorter reason";

// Service::record writes the full before/after pair to KV and publishes
// that same record inside an EVT envelope. Both must fit before the CAS.
fn check_rebuild_record(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    changed: Changed,
    too_large: &str,
) -> Result<Changed> {
    use hgl_ai_kit::{
        Draft,
        hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES},
        way::{Outcome, Record},
    };
    let record = Record {
        request: req.env.id.clone(),
        by: req.env.sender.clone(),
        way: ov.way.clone(),
        item: ov.item.clone(),
        reason: ov.reason.clone(),
        thread: ov.thread.clone(),
        outcome: Outcome::Done,
        refusal: None,
        changed,
    };
    let body = serde_json::to_value(&record)?;
    ensure!(
        serde_json::to_vec(&body)?.len() <= MAX_DOC_BYTES,
        "rebuild record exceeds the document limit, {too_large}"
    );
    // The kit chooses the claim's event id. Reserve the full id allowed
    // by envelope.v1 and the widest possible revision.
    let (env, body) = Draft::new("evt.state.override", body)
        .v(1)
        .id("x".repeat(160))
        .stamp("state", hub.clock().as_ref());
    let event = Message {
        env,
        body,
        place: Place::new(EVENTS, 0),
    };
    ensure!(
        event.encode().len() <= MAX_MESSAGE_BYTES,
        "rebuild record exceeds the event limit, {too_large}"
    );
    Ok(record.changed)
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Repair {
    key: String,
    expected: Option<Revision>,
    change: Changed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal: Option<String>,
}

// The mark of a document that is withdrawn since no event gives it. With an
// empty index it keeps its own: the first event that gives it replaces it.
fn marker(picture: &Picture, old: &Value) -> Result<Value> {
    let own = &old["folded"];
    let valid = own["place"].as_u64().is_some_and(|p| p > 0)
        && own["id"].as_str().is_some_and(hgl_ai_kit::hub::is_id);
    picture
        .last()
        .or_else(|| valid.then(|| pick(own, &["id", "place"])))
        .context("state has folded no event yet: ask again under a new ID once it has")
}

fn journal(id: &str) -> String {
    format!("doc.state.rebuild.{id}")
}

impl Repair {
    // Whether it can be what a rebuild wrote, and not what a fault left of it.
    fn sound(&self) -> bool {
        match (&self.refusal, self.change.revision) {
            (Some(_), revision) => revision.is_none(),
            (None, None) if in_parts(&self.key) => self.change.before.is_some(),
            (None, _) => self.change.after.is_some(),
        }
    }

    // Whether it is of the change that the writer decided, finished or not.
    fn is_of(&self, decided: &Self) -> bool {
        self.key == decided.key
            && self.expected == decided.expected
            && self.change.before == decided.change.before
            && self.change.after == decided.change.after
    }

    // A pending writer decision can be finished in the journal. Once the
    // writer holds the result, even an intact earlier decision is stale.
    fn agrees_with_writer(&self, writer: &Self) -> bool {
        if writer.pending() {
            self.is_of(writer)
        } else {
            self == writer
        }
    }

    fn refused(key: &str, why: &anyhow::Error) -> Self {
        Self {
            key: key.into(),
            expected: None,
            change: Changed::default(),
            refusal: Some(why.to_string()),
        }
    }

    async fn prepare(
        hub: &dyn Hub,
        req: &Message,
        ov: &Override,
        key: &str,
        picture: &Picture,
        keep_days: i64,
    ) -> Result<Self> {
        ensure!(
            !days::past(key, hub.clock().now(), keep_days),
            "{}",
            days::left_alone(key, keep_days)
        );
        let old = hub.doc_get(key).await?;
        let (value, too_large) = match (picture.docs.get(key), &old) {
            (Some(v), _) => (Value::clone(v), FOLDED),
            // No event gives it, so a fault left it.
            (None, Some(old)) if kind(key) == "task" => {
                let task = Task::from_key(key).context("invalid task key")?;
                // An earlier rebuild could have withdrawn a task without its identity.
                ensure!(
                    old.value["withdrawn"] != true
                        || Task::read(&old.value).as_ref() != Some(&task),
                    NO_EVENTS
                );
                let folded = marker(picture, &old.value)?;
                (withdrawn("task", &task.value(), folded), STRAY)
            }
            (None, Some(old)) if old.value["withdrawn"] != true => {
                let folded = marker(picture, &old.value)?;
                (withdrawn(kind(key), &old.value, folded), STRAY)
            }
            _ => anyhow::bail!(NO_EVENTS),
        };
        if let Some(old) = &old {
            ensure!(
                !newer_fold(hub, &old.value, picture.through).await?,
                "newer fold already published"
            );
        }
        let expected = old.as_ref().map(|d| d.revision);
        let mut change = check_rebuild_record(
            hub,
            req,
            ov,
            Changed {
                before: old.map(|d| d.value),
                after: Some(value),
                revision: Some(u64::MAX),
                ..Default::default()
            },
            too_large,
        )?;
        // An intact target already has its final revision.
        change.revision = if change.before == change.after {
            expected.map(|r| r.0)
        } else {
            None
        };
        Ok(Self {
            key: key.into(),
            expected,
            change,
            refusal: None,
        })
    }

    async fn prepare_parts(
        hub: &dyn Hub,
        req: &Message,
        ov: &Override,
        key: &str,
        picture: &Picture,
        stored: &BTreeMap<u64, Doc>,
    ) -> Result<Self> {
        let first = picture.docs.get(key).filter(|v| v["withdrawn"] != true);
        ensure!(
            first.is_some() || stored.values().any(|d| d.value["withdrawn"] != true),
            NO_EVENTS
        );
        let parts = folded_parts(key, picture, stored)?;
        if key.starts_with(TIMELINE)
            && let Some(first) = first
            && let Some(why) = command::expired(hub, first).await?
        {
            anyhow::bail!(why);
        }
        // A long reason can make it too large, and so can very many parts. Tell so
        // before any write.
        let after = parts.values().map(|(part, v)| (part.as_str(), u64::MAX, v));
        let change = Changed {
            before: Some(listed_docs(key, stored)),
            after: Some(listed(key, after)),
            revision: Some(u64::MAX),
            ..Default::default()
        };
        let short = Override {
            reason: "x".into(),
            ..ov.clone()
        };
        let too_large = if check_rebuild_record(hub, req, &short, change.clone(), "").is_ok() {
            PARTS
        } else if first.is_some() {
            FOLDED
        } else {
            STRAY
        };
        let mut change = check_rebuild_record(hub, req, ov, change, too_large)?;
        change.after = None;
        change.revision = None;
        Ok(Self {
            key: key.into(),
            expected: None,
            change,
            refusal: None,
        })
    }

    fn pending(&self) -> bool {
        self.refusal.is_none() && self.change.revision.is_none()
    }

    fn answer(self) -> Result<Changed> {
        if let Some(why) = self.refusal {
            anyhow::bail!("{why}");
        }
        ensure!(self.change.revision.is_some(), "unfinished repair");
        Ok(self.change)
    }

    // The owner and a successor may both finish the same pending write.
    // Only one target CAS can win. A later projection can replace it only
    // once its exact revision is durable in the journal.
    async fn write_target(&mut self, hub: &dyn Hub) -> Result<()> {
        let after = self
            .change
            .after
            .as_ref()
            .context("missing rebuild value")?;
        let write = match self.expected {
            Some(old) => hub.doc_update(&self.key, after.clone(), old).await,
            None => hub.doc_create(&self.key, after.clone()).await,
        };
        match write {
            Ok(written) => self.change.revision = Some(written.0),
            Err(err) => {
                let current = hub.doc_get(&self.key).await?;
                if let Some(doc) = current.as_ref().filter(|d| d.value == *after) {
                    self.change.revision = Some(doc.revision.0);
                } else if current.as_ref().map(|d| d.revision) != self.expected {
                    // The target CAS is fenced. If another finisher already
                    // recorded success, its journal revision wins below.
                    self.refusal = Some("rebuild target moved on".into());
                } else {
                    return Err(err.into());
                }
            }
        }
        Ok(())
    }

    // The writer CAS chose whether to apply or reject. Every successor
    // must finish that choice before dropping the recovery pointer.
    async fn finish(
        mut self,
        hub: &dyn Hub,
        name: &str,
        at: Revision,
        reject: bool,
    ) -> Result<Self> {
        if !self.pending() {
            return Ok(self);
        }
        if reject {
            self.refusal = Some("rebuild target moved on".into());
        } else {
            self.write_target(hub).await?;
        }
        match hub.doc_update(name, sealed(name, &self)?, at).await {
            Ok(_) => Ok(self),
            Err(HubError::Conflict { .. }) => {
                let winner = hub.doc_get(name).await?;
                // Only another finisher of this change can win. With any other
                // journal, or an unfinished one, the caller starts again.
                winner
                    .and_then(|doc| whole(name, doc.value))
                    .filter(|winner| !winner.pending() && winner.is_of(&self))
                    .ok_or_else(|| {
                        let (key, expected) = (name.into(), at.0);
                        HubError::Conflict { key, expected }.into()
                    })
            }
            Err(err) => Err(err.into()),
        }
    }
}

// Of the record and its request, whose ID ends the names of its journal and copy.
// So an intact record of another request does not pass for this one's.
fn digest(name: &str, value: &Value) -> Result<String> {
    let id = name.rsplit('.').next().unwrap_or_default();
    let mut all = Sha256::new();
    all.update(id);
    all.update([0]);
    all.update(serde_json::to_vec(value)?);
    Ok(format!("{:x}", all.finalize()))
}

// A record with its digest, so that a damaged one is told from an intact one.
fn sealed(name: &str, repair: &Repair) -> Result<Value> {
    let mut value = serde_json::to_value(repair)?;
    value["sum"] = json!(digest(name, &value)?);
    Ok(value)
}

// The record that `name` should have, and whether its digest shows it as intact.
// None: a fault left it, or it is of another request. An earlier build wrote no
// digest: such a one must be of `key`, where that is known.
fn readable(name: &str, mut value: Value, key: Option<&str>) -> Option<(Repair, bool)> {
    let sum = value.as_object_mut()?.remove("sum");
    if let Some(sum) = &sum
        && *sum != digest(name, &value).ok()?
    {
        return None;
    }
    let repair = serde_json::from_value::<Repair>(value).ok()?;
    let intact = sum.is_some();
    let ours = intact || key.is_none_or(|key| repair.key == key);
    (ours && repair.sound()).then_some((repair, intact))
}

// Only one that its digest shows as intact. The kit binds the request to its key,
// so every reader takes the same ones.
fn whole(name: &str, value: Value) -> Option<Repair> {
    let (repair, intact) = readable(name, value, None)?;
    intact.then_some(repair)
}

// A second record, for a journal that is lost before the kit has written the
// answer. Every answer has one before it is given, and a rebuild in parts also
// has one of its start.
fn copy_name(journal: &str) -> String {
    journal.replacen("doc.state.rebuild.", "doc.state.rebuild-copy.", 1)
}

async fn put(hub: &dyn Hub, name: &str, old: Option<Revision>, new: &Repair) -> Result<Revision> {
    let value = sealed(name, new)?;
    Ok(match old {
        Some(at) => hub.doc_update(name, value, at).await?,
        None => hub.doc_create(name, value).await?,
    })
}

// A copy of a result is never replaced. An attempt that is behind it, with only
// the start, begins again and finds the result.
async fn put_copy(hub: &dyn Hub, journal: &str, repair: &Repair) -> Result<()> {
    let name = copy_name(journal);
    let old = hub.doc_get(&name).await?;
    let at = old.as_ref().map(|doc| doc.revision);
    match old.and_then(|doc| whole(&name, doc.value)) {
        Some(copy) if !copy.pending() && repair.pending() => {
            let expected = at.map_or(0, |at| at.0);
            Err(HubError::Conflict {
                key: name,
                expected,
            }
            .into())
        }
        Some(copy) if !copy.pending() || copy == *repair => Ok(()),
        _ => put(hub, &name, at, repair).await.map(drop),
    }
}

enum Journal {
    Known(Box<Repair>, Revision),
    Missing,
    Unreadable(Revision),
}

// The journal of `key`, written again from its copy where that is needed. An
// intact journal stands, unless only the copy has the result. One with no digest
// is of an earlier build, or damaged where there is a copy.
async fn read_journal(hub: &dyn Hub, name: &str, key: &str) -> Result<Journal> {
    let doc = hub.doc_get(name).await?;
    let copy = hub.doc_get(&copy_name(name)).await?;
    let copy = copy.and_then(|doc| whole(name, doc.value));
    let old = doc.as_ref().map(|doc| doc.revision);
    let known = doc.and_then(|doc| readable(name, doc.value, Some(key)));
    Ok(match (known, copy, old) {
        (Some((repair, intact)), copy, Some(at))
            if copy
                .as_ref()
                .is_none_or(|copy| intact && (copy.pending() || !repair.pending())) =>
        {
            Journal::Known(Box::new(repair), at)
        }
        (_, Some(copy), old) => {
            tracing::warn!(%name, "a rebuild's journal is written again from its copy");
            let at = put(hub, name, old, &copy).await?;
            Journal::Known(Box::new(copy), at)
        }
        (_, None, Some(at)) => Journal::Unreadable(at),
        (_, None, None) => Journal::Missing,
    })
}

// The request is spent, so that it never acts twice.
async fn spend(hub: &dyn Hub, name: &str, key: &str, at: Revision) -> Result<Repair> {
    let refusal = Repair::refused(key, &anyhow::anyhow!(LOST));
    put(hub, name, Some(at), &refusal).await?;
    Ok(refusal)
}

const TIMELINE: &str = "doc.state.timeline.";

// Where one part ends depends on all the text before it, so these two are
// restored whole.
fn in_parts(key: &str) -> bool {
    key.starts_with("doc.state.thread.") || key.starts_with(TIMELINE)
}

fn kind(key: &str) -> &str {
    key.split('.').nth(2).unwrap_or_default()
}

// The number of the part that `name` is of `key`, whose own document is the first.
pub(super) fn part_of(key: &str, name: &str) -> Option<u64> {
    match name.strip_prefix(key)? {
        "" => Some(1),
        rest => rest
            .strip_prefix('.')?
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 1),
    }
}

// The stored parts by number, those withdrawn included.
async fn stored_parts(hub: &dyn Hub, key: &str) -> Result<BTreeMap<u64, Doc>> {
    let mut parts = BTreeMap::new();
    let mut names = hub.doc_keys(&format!("{key}.")).await?;
    names.push(key.into());
    for name in names {
        if let Some(n) = part_of(key, &name)
            && let Some(doc) = hub.doc_get(&name).await?
        {
            parts.insert(n, doc);
        }
    }
    Ok(parts)
}

// The parts as the fold gives them. A stored one that it does not know is
// withdrawn, as `repair_partial` does. With no event for the key that is all.
fn folded_parts(
    key: &str,
    picture: &Picture,
    stored: &BTreeMap<u64, Doc>,
) -> Result<BTreeMap<u64, (String, Value)>> {
    let first = picture.docs.get(key).filter(|v| v["withdrawn"] != true);
    let mut parts: BTreeMap<_, _> = picture
        .docs
        .iter()
        .filter_map(|(name, v)| Some((part_of(key, name)?, (name.clone(), Value::clone(v)))))
        .collect();
    for (&n, doc) in stored {
        if parts.contains_key(&n) {
            continue;
        }
        let v = match first {
            _ if doc.value["withdrawn"] == true => doc.value.clone(),
            Some(first) => {
                let mut v = pick(first, &["repo", "issue", "folded"]);
                v["part"] = json!(n);
                v["withdrawn"] = json!(true);
                if key.starts_with(TIMELINE) {
                    v["rows"] = json!([]);
                }
                v
            }
            None => withdrawn(kind(key), &doc.value, marker(picture, &doc.value)?),
        };
        parts.insert(n, (doc.name.clone(), v));
    }
    Ok(parts)
}

// What the record says of each part. It holds no forge text.
fn listed<'a>(key: &str, parts: impl Iterator<Item = (&'a str, u64, &'a Value)>) -> Value {
    parts
        .map(|(name, revision, v)| {
            let text = serde_json::to_vec(v).unwrap();
            let mut part = json!({"key":name,"revision":revision,"bytes":text.len(),
                "sha256":format!("{:x}", Sha256::digest(&text)),
                "withdrawn":v["withdrawn"] == true});
            if key.starts_with(TIMELINE) {
                part["rows"] = json!(rows(&v["rows"]).len());
            }
            part
        })
        .collect()
}

fn listed_docs(key: &str, docs: &BTreeMap<u64, Doc>) -> Value {
    let parts = docs.values();
    listed(
        key,
        parts.map(|d| (d.name.as_str(), d.revision.0, &d.value)),
    )
}

// The caller starts again on it: another writer was here, which is no refusal.
fn moved_on(writer: Revision) -> anyhow::Error {
    let (key, expected) = (WRITER.into(), writer.0);
    HubError::Conflict { key, expected }.into()
}

// The journal keeps `before` from the first attempt. All else comes from the
// fold, so an attempt that was cut short is only made again.
async fn attempt_parts(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    key: &str,
    name: &str,
    failure: Option<&anyhow::Error>,
    policy: Policy,
) -> Result<Repair> {
    let journal = match read_journal(hub, name, key).await? {
        Journal::Known(repair, _) if !repair.pending() => return Ok(*repair),
        Journal::Known(repair, at) => Some((*repair, at)),
        Journal::Unreadable(at) => return spend(hub, name, key, at).await,
        Journal::Missing => {
            if let Some(why) = failure {
                let refusal = Repair::refused(key, why);
                put(hub, name, None, &refusal).await?;
                return Ok(refusal);
            }
            None
        }
    };

    // From here on no saved picture holds, so the next event of each fold reads
    // everything too.
    let writer = claim_writer(hub, None).await?.revision;
    let mut picture = Picture {
        writer: writer.0,
        ..Default::default()
    };
    let mut quiet = Reading::default();
    quiet.policy = policy;
    quiet.whole(&format!("a rebuild of {key} was asked for"), Some(req));
    replay(hub, &mut picture, None, None, false, &quiet).await?;
    let stored = stored_parts(hub, key).await?;
    let (mut repair, at) = match journal {
        Some(known) => known,
        None => {
            let candidate = Repair::prepare_parts(hub, req, ov, key, &picture, &stored)
                .await
                .unwrap_or_else(|e| Repair::refused(key, &e));
            if !owns(hub, writer.0).await? {
                return Err(moved_on(writer));
            }
            let at = put(hub, name, None, &candidate).await?;
            (candidate, at)
        }
    };
    if !repair.pending() {
        return Ok(repair);
    }
    // Before any part is written: `before` is known only now.
    put_copy(hub, name, &repair).await?;
    // Later parts before the first, which has their count.
    let parts = folded_parts(key, &picture, &stored)?;
    for (part, new) in parts.values().rev() {
        let old = hub.doc_get(part).await?;
        if !owns(hub, writer.0).await? {
            return Err(moved_on(writer));
        }
        match old {
            Some(old) if old.value == *new => {}
            Some(old) => {
                hub.doc_update(part, new.clone(), old.revision).await?;
            }
            None => {
                hub.doc_create(part, new.clone()).await?;
            }
        }
    }
    let after = stored_parts(hub, key).await?;
    let whole = after.len() == parts.len()
        && after
            .iter()
            .all(|(n, doc)| parts.get(n).is_some_and(|(_, v)| *v == doc.value));
    // One that took over can have saved a picture before this was done.
    if !whole || !owns(hub, writer.0).await? {
        return Err(moved_on(writer));
    }
    repair.change.after = Some(listed_docs(key, &after));
    repair.change.revision = after.values().next().map(|doc| doc.revision.0);
    put(hub, name, Some(at), &repair).await?;
    Ok(repair)
}

// Preserve the pending request across the generation change. Merely reading
// the old target cannot fence a write already in flight on the old owner.
pub(super) async fn claim_writer(hub: &dyn Hub, fold: Option<&saved::Fold>) -> Result<Claim> {
    let writer = hub.doc_get(WRITER).await?;
    // An earlier build drops it with its claim.
    let parts = match (fold, &writer) {
        (None, Some(writer)) => writer.value["parts"].clone(),
        _ => json!(IN_SLOTS),
    };
    let next = |epoch: &str| match fold {
        Some(fold) => json!({"fold":fold.0,"epoch":epoch,"parts":parts}),
        // Without a fold it only prepares a rebuild.
        None => json!({"preparing":true,"epoch":epoch,"parts":parts}),
    };
    let claimed = |revision, epoch| Claim {
        revision,
        epoch,
        parts: parts.clone(),
    };
    let Some(writer) = writer else {
        let epoch = utc_stamp(hub.clock().now());
        let revision = hub.doc_create(WRITER, next(&epoch)).await?;
        return Ok(claimed(revision, epoch));
    };
    let known = writer.value["epoch"].as_str();
    // Another build can have written every document by its own fold. Its
    // saved picture stays, and this one's is compared with the documents. That
    // is noted before the claim: a start cut short leaves it to the next.
    if let Some(fold) = fold
        && writer.value["fold"] != fold.0.as_str()
    {
        saved::compare_next(hub, fold).await?;
    }
    // Before the claim too, for the same reason.
    if fold.is_some() && writer.value["parts"] != IN_SLOTS {
        saved::list_later(hub).await?;
    }
    // Preparations only read the fold. Share this generation so two
    // redeliveries cannot continually invalidate each other's replay.
    // Installing a target write below still requires an exclusive CAS.
    // No picture was saved since, so the epoch is still new too.
    if let Some(epoch) = known.filter(|_| fold.is_none() && writer.value["preparing"] == true) {
        return Ok(claimed(writer.revision, epoch.into()));
    }
    // Each rebuild begins an epoch, also one that is taken up again. A build that
    // knows none drops it, and then nobody knows which pictures still hold.
    let epoch = match known.filter(|_| fold.is_some()) {
        Some(epoch) => epoch.to_owned(),
        None => new_epoch(writer.revision),
    };
    let mut next = next(&epoch);
    let Some(id) = writer.value["rebuild"].as_str() else {
        let revision = hub.doc_update(WRITER, next, writer.revision).await?;
        return Ok(claimed(revision, epoch));
    };
    let name = journal(id);
    let request = id.to_owned();
    let reject = writer.value["reject"] == true;
    let decided = whole(&name, writer.value["repair"].clone());
    let taken = hub
        .doc_update(WRITER, writer.value, writer.revision)
        .await?;
    let saved = hub.doc_get(&name).await?;
    let known = saved.as_ref().and_then(|doc| {
        let (repair, intact) = readable(&name, doc.value.clone(), None)?;
        let sound = decided
            .as_ref()
            .is_none_or(|decided| intact && repair.agrees_with_writer(decided));
        sound.then_some((repair, doc.revision))
    });
    let (repair, at) = match known {
        Some(known) => known,
        // It is lost, or a fault changed it. The writer's copy has the change as it
        // was decided. An earlier build wrote none: then, with no other copy, the
        // request is spent, so that it never acts twice.
        None => {
            tracing::warn!(%name, copy = decided.is_some(), "a rebuild has lost its journal");
            let other = match decided {
                Some(decided) => Some(decided),
                None => {
                    let copy = hub.doc_get(&copy_name(&name)).await?;
                    copy.and_then(|doc| whole(&name, doc.value))
                }
            };
            let repair = other.unwrap_or_else(|| Repair::refused("", &anyhow::anyhow!(LOST)));
            let at = put(hub, &name, saved.map(|doc| doc.revision), &repair).await?;
            (repair, at)
        }
    };
    let result = repair.finish(hub, &name, at, reject).await?;
    // A projection can keep the terminal result in the writer until its
    // separate copy succeeds. Another rebuild needs that space for itself.
    if let Err(err) = put_copy(hub, &name, &result).await {
        if fold.is_none() || !err.is::<HubError>() {
            return Err(err);
        }
        tracing::warn!(%request, operation = "save result copy", cause = %err,
            "retaining rebuild result in the writer");
        next["rebuild"] = json!(request);
        next["repair"] = sealed(&name, &result)?;
    }
    let revision = hub.doc_update(WRITER, next, taken).await?;
    Ok(claimed(revision, epoch))
}

/// In the writer's document as `parts`: no build has written since that names a part of
/// a saved picture by its digest. So what is there is written down (`saved::list_later`).
const IN_SLOTS: &str = "slots";

/// What [`claim_writer`] gives.
pub(super) struct Claim {
    pub revision: Revision,
    /// A saved picture holds only in the epoch in which it was saved. So one write
    /// of the writer's document ends the pictures of every fold, also one that a
    /// writer from before still saves.
    pub epoch: String,
    /// [`IN_SLOTS`], or null. Each write of the writer's document keeps it.
    parts: Value,
}

// A revision of the writer's document is replaced once.
fn new_epoch(replaced: Revision) -> String {
    replaced.0.to_string()
}

/// Begin an epoch as the writer of `picture`: what earlier events mean changes in
/// each fold.
pub(super) async fn begin_epoch(
    hub: &dyn Hub,
    fold: &saved::Fold,
    picture: &mut Picture,
) -> Result<()> {
    let writer = Revision(picture.writer);
    let epoch = new_epoch(writer);
    // Keep any completed rebuild whose separate copy is still outstanding.
    let Some(current) = hub.doc_get(WRITER).await?.filter(|d| d.revision == writer) else {
        return Err(moved_on(writer));
    };
    let mut next = current.value;
    next["fold"] = json!(fold.0);
    next["epoch"] = json!(epoch);
    picture.writer = hub.doc_update(WRITER, next, writer).await?.0;
    picture.epoch = epoch;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Attempts(u8);
impl Default for Attempts {
    fn default() -> Self {
        Self(8)
    }
}
impl Attempts {
    pub fn new(value: i64) -> Result<Self> {
        let n = u8::try_from(value).ok().filter(|&n| n > 0);
        n.map(Self)
            .context("rebuild_attempts must be from 1 to 255")
    }
}

pub(super) async fn run(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    policy: Policy,
) -> Result<Changed> {
    let attempts = policy.attempts;
    let key = ov.item.id.as_deref().context("missing rebuild key")?;
    let name = journal(&req.env.id);
    // The kit treats every returned refusal as permanent. A failed write
    // can only propose a refusal. It must win the journal create, or help
    // the request that did. An installed write stays pending until its
    // conditional target write or its refusal has been recorded.
    let mut failure = None;
    let mut remaining = attempts.0;
    loop {
        let why = failure.as_ref();
        let attempted = if in_parts(key) {
            attempt_parts(hub, req, ov, key, &name, why, policy).await
        } else {
            attempt(hub, req, ov, key, &name, why, policy).await
        };
        // Each answer has its copy before the kit can have it, also a refusal and
        // one found on a retry.
        let operation = if attempted.is_ok() {
            "save result copy"
        } else {
            "recover or apply rebuild"
        };
        let kept = match attempted {
            Ok(repair) => put_copy(hub, &name, &repair).await.map(|()| repair),
            Err(err) => Err(err),
        };
        match kept {
            Ok(repair) => return repair.answer(),
            Err(err) if err.is::<HubError>() => {
                remaining -= 1;
                if remaining == 0 {
                    tracing::warn!(request = %req.env.id, %key, operation, cause = %err,
                        attempts = attempts.0, "deferring rebuild");
                    return Err(err);
                }
                // JetStream can reject an operation while connected. No
                // hub error proves that a competing attempt did not act.
                if !matches!(err.downcast_ref(), Some(HubError::Conflict { .. })) {
                    failure = Some(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

async fn attempt(
    hub: &dyn Hub,
    req: &Message,
    ov: &Override,
    key: &str,
    name: &str,
    failure: Option<&anyhow::Error>,
    policy: Policy,
) -> Result<Repair> {
    // The kit binds this id to the full request. Only a terminal answer
    // is safe to use without first taking over any in-flight target CAS.
    let journal = read_journal(hub, name, key).await?;
    let writer = hub.doc_get(WRITER).await?;
    let named = writer.filter(|w| w.value["rebuild"] == req.env.id);
    let decided = named
        .as_ref()
        .and_then(|w| whole(name, w.value["repair"].clone()));
    match journal {
        Journal::Known(repair, _)
            if !repair.pending()
                && decided
                    .as_ref()
                    .is_none_or(|decided| repair.agrees_with_writer(decided)) =>
        {
            return Ok(*repair);
        }
        Journal::Missing if named.is_none() => {
            if let Some(why) = failure {
                let refusal = Repair::refused(key, why);
                put(hub, name, None, &refusal).await?;
                return Ok(refusal);
            }
        }
        // The claim below finishes or mends one that the writer names.
        _ => {}
    }

    let Claim {
        revision: writer,
        epoch,
        parts,
    } = claim_writer(hub, None).await?;
    // Taking over can restore or finish this very request. A later broken
    // index entry cannot change a result that is already durable.
    if let Journal::Known(repair, _) = read_journal(hub, name, key).await?
        && !repair.pending()
    {
        return Ok(*repair);
    }
    let mut picture = Picture::default();
    // The kit answers no health while a request of it runs, so only the log
    // tells of this one.
    let mut quiet = Reading::default();
    quiet.policy = policy;
    quiet.whole(&format!("a rebuild of {key} was asked for"), Some(req));
    replay(hub, &mut picture, None, None, false, &quiet).await?;
    // A competing delivery could have finished after our first read.
    // Even preflight refusals must win the same create as repairs.
    let (repair, at) = match read_journal(hub, name, key).await? {
        Journal::Known(repair, at) => (*repair, at),
        Journal::Unreadable(at) => return spend(hub, name, key, at).await,
        Journal::Missing => {
            let candidate = Repair::prepare(hub, req, ov, key, &picture, policy.event_keep_days)
                .await
                .unwrap_or_else(|e| Repair::refused(key, &e));
            if !owns(hub, writer.0).await? {
                return Err(HubError::Conflict {
                    key: WRITER.into(),
                    expected: writer.0,
                }
                .into());
            }
            let at = put(hub, name, None, &candidate).await?;
            (candidate, at)
        }
    };
    if !repair.pending() {
        return Ok(repair);
    }
    // A late event-index commit can give two readers of one generation
    // different pictures. A mismatch must exclude an older install, just
    // as a successful install must exclude a competing refusal.
    let after = repair.change.after.as_ref();
    let reject = match picture.docs.get(key).map(Arc::as_ref) {
        Some(v) => Some(v) != after,
        // Withdrawn, since no event gives it.
        None => after.is_none_or(|v| v["withdrawn"] != true),
    };
    // With the change itself, in case the journal is lost. It is about as
    // long as the record, which was checked to fit an event, below a document's limit.
    let decision = json!({"rebuild": req.env.id, "reject": reject, "repair": sealed(name, &repair)?,
            "epoch": epoch, "parts": parts});
    hub.doc_update(WRITER, decision, writer).await?;
    repair.finish(hub, name, at, reject).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Unit, hub::memory::MemoryHub};

    // `override.state` does not take a day's key yet, so this goes past
    // the check of the request.
    #[tokio::test]
    async fn a_day_is_folded_again_while_its_events_are_kept_and_then_left_alone() {
        let (bus, clock) = MemoryHub::scripted();
        let c = Ctx {
            unit: "state".into(),
            hub: Arc::new(bus.connect("state")),
        };
        let hub = c.hub.as_ref();
        let rolled = Message::decode(
            include_bytes!(
                "../../../contracts/deploy/evt.deploy.rolled.v1.examples/ok/rolled.json"
            ),
            Place::new(EVENTS, 1).with_accepted_at(hub.clock().now()),
        )
        .unwrap();
        let p = Projector::default();
        assert_eq!(p.handle(&c, &rolled).await, Handled::Done);
        let key = "doc.state.day.2026-12-18";
        let good = hub.doc_get(key).await.unwrap().unwrap();
        let mut bad = good.value.clone();
        bad["lines"] = json!([]);
        let ask = |id: &str| {
            let mut req: Value = serde_json::from_str(include_str!(
                "../../../contracts/state/override.state.v1.examples/ok/rebuild.json"
            ))
            .unwrap();
            req["env"]["id"] = json!(id);
            req["body"]["item"]["id"] = json!(key);
            let req =
                Message::decode(&serde_json::to_vec(&req).unwrap(), Place::new("REQ", 1)).unwrap();
            let ov: Override = serde_json::from_value(req.body.clone()).unwrap();
            (req, ov)
        };

        hub.doc_update(key, bad.clone(), good.revision)
            .await
            .unwrap();
        clock.advance(chrono::Duration::days(14));
        let (req, ov) = ask("inside");
        let change = p.rebuild(hub, &req, &ov).await.unwrap();
        assert_eq!(change.before, Some(bad.clone()));
        assert_eq!(change.after, Some(good.value.clone()));
        let kept = hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(kept.value, good.value);

        hub.doc_update(key, bad.clone(), kept.revision)
            .await
            .unwrap();
        clock.advance(chrono::Duration::seconds(1));
        let (req, ov) = ask("outside");
        let why = p.rebuild(hub, &req, &ov).await.unwrap_err().to_string();
        assert!(
            why.contains("14 days") && why.contains("2026-12-18"),
            "{why}"
        );
        assert_eq!(hub.doc_get(key).await.unwrap().unwrap().value, bad);
    }
}
