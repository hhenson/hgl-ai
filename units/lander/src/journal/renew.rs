//! The way `queue-renew` (hgl-ai#4581): past a dispatch document that cannot be read. What
//! still reads is kept row by row, git says what became of a lost attempt, and the asker of
//! each lost ask is told. Nothing lands by it.
use super::*;
use crate::{
    follow,
    history::History,
    queue::Readable,
    redact::redact,
    schema,
    settings::seconds,
    standing::{End, refused, refused_id},
};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

/// The bounds that `override-record.v1` gives for what a way set aside.
const ENTRIES: usize = 64;
const ENTRY: usize = 256;
/// A greater old document is named in the override's record, which is an event too.
const INLINE: usize = 512 << 10;
const LOST: &str = "the lander's saved queue was lost: ask again";
const LEASE: &str = "part `_lease`: it could not be read";
const CHANGED: &str = "the saved document has changed since this override began: send a new one";

/// Why it is refused, also after it has written something: another try gives the same. Any
/// other error passes.
#[derive(Debug)]
pub(crate) struct NotRenewed(pub String);

impl std::fmt::Display for NotRenewed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the operator named, and what the rewrite needs beside the hub.
pub(crate) struct Renewal<'a> {
    /// The request.
    pub by: &'a str,
    pub at: u64,
    pub receiver: &'a str,
    pub remotes: &'a Remotes,
    /// The landing settings.
    pub file: &'a Value,
    pub history: &'a Mutex<History>,
    pub figures: &'a Figures,
    pub holder: &'a str,
    /// Asked last before the mark moves, before an event is stated and before the save. Its
    /// error is a [NotRenewed].
    pub allowed: &'a Allowed<'a>,
}

/// The answer.
#[derive(Debug)]
pub(crate) struct Renewed {
    /// The old document without its lease.
    pub before: Value,
    pub set_aside: Vec<String>,
}

/// An ask that the old document or the public queue names.
#[derive(Default)]
struct Known {
    /// `None`: nothing that reads says which pull request it is for.
    ask: Option<LandAsk>,
    /// It is the ask of the last attempt.
    own: bool,
    /// The old queue has it as open.
    open: bool,
    /// The public queue has it.
    public: bool,
    /// It was refused, and not by this way.
    refused: bool,
}

/// The lost attempt, which landed.
struct Landed {
    /// The pull request, head and task that the event is about.
    ask: LandAsk,
    merge: String,
    nonce: String,
    /// `None`: it is stated already.
    event: Option<Draft>,
    /// Of an override: its request, and what the kit is to hear.
    ended: Option<(String, Ended)>,
}

struct Plan {
    kept: Kept,
    landed: Option<Landed>,
    /// The asks to refuse.
    lost: Vec<LandAsk>,
    set_aside: Vec<String>,
}

fn copy_key(repo: &str, by: &str) -> Result<String> {
    ensure!(hub::is_id(by), "invalid override id");
    Ok(format!("doc.lander.renewal.{}.{by}", queue::token(repo)?))
}

/// The kit's lease needs an object. This one cannot be read either.
fn holdable(raw: &Value) -> Value {
    match raw.is_object() {
        true => raw.clone(),
        false => json!({"unreadable": raw}),
    }
}

fn lost_body(ask: &LandAsk) -> Value {
    let end = End {
        failure: "blocked",
        kind: "BLOCKED",
    };
    refused(ask, end, LOST, None)
}

/// The rows of a queue that name their request.
fn named(asks: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let rows = asks.as_array().into_iter().flatten();
    rows.filter_map(|row| {
        let id = row["request"].as_str().filter(|id| hub::is_id(id))?;
        Some((id, row))
    })
}

/// The ask with this request, by the best of what reads.
fn ask_of(repo: &str, id: &str, raw: &Value, public: &Value, read: &Readable) -> Option<LandAsk> {
    if let Some(ask) = read.asks.iter().find(|a| a.request == id) {
        return Some(ask.clone());
    }
    let sent = read.accepted.get(id);
    if let Some(ask) = sent.and_then(|sent| sent.asked(repo, id)) {
        return Some(ask);
    }
    let rows = named(&public["asks"]).chain(named(&raw["asks"]));
    let own = &raw["attempt"]["ask"];
    let own = own["request"].as_str().map(|request| (request, own));
    rows.chain(own)
        .filter(|(request, _)| *request == id)
        .find_map(|(_, row)| LandAsk::named(repo, id, row))
}

/// The attempt is of an override, whose request is in no queue.
fn by_override(raw: &Value) -> bool {
    !raw["attempt"]["over"].is_null()
}

fn is_over(raw: &Value) -> bool {
    let state = raw["attempt"]["state"].as_str();
    matches!(state, Some("Missed" | "Finished"))
}

/// The rows of a list that read and are sound. The others go to `dropped`.
fn rows<T: DeserializeOwned>(
    raw: &Value,
    name: &str,
    sound: impl Fn(&T) -> bool,
    dropped: &mut Vec<String>,
) -> Vec<T> {
    let Some(list) = raw.get(name) else {
        return Vec::new();
    };
    let Some(list) = list.as_array() else {
        dropped.push(format!("{name}: it is not a list"));
        return Vec::new();
    };
    let mut read = Vec::new();
    for (i, row) in list.iter().enumerate() {
        match T::deserialize(row) {
            Ok(row) if sound(&row) => read.push(row),
            Ok(_) => dropped.push(format!("{name} row {}: it is not valid", i + 1)),
            Err(e) => dropped.push(format!("{name} row {}: {e}", i + 1)),
        }
    }
    read
}

/// [rows] of an object whose keys are the IDs of requests.
fn by_request<T: DeserializeOwned>(
    raw: &Value,
    name: &str,
    dropped: &mut Vec<String>,
) -> BTreeMap<String, T> {
    let Some(all) = raw.get(name) else {
        return BTreeMap::new();
    };
    let Some(all) = all.as_object() else {
        dropped.push(format!("{name}: it is not an object"));
        return BTreeMap::new();
    };
    let mut read = BTreeMap::new();
    for (id, row) in all {
        match T::deserialize(row) {
            Ok(row) if hub::is_id(id) => {
                read.insert(id.clone(), row);
            }
            Ok(_) => dropped.push(format!("{name}: a key is no ID of a request")),
            Err(e) => dropped.push(format!("{name} {id}: {e}")),
        }
    }
    read
}

/// `what` and each of these requests, on as many lines as they need.
fn listed(what: &str, requests: &[&str]) -> Vec<String> {
    let mut lines = Vec::<String>::new();
    for id in requests {
        match lines.last_mut() {
            Some(line) if line.len() + id.len() + 2 <= ENTRY => {
                line.push_str(", ");
                line.push_str(id);
            }
            _ => lines.push(format!("{what}: {id}")),
        }
    }
    lines
}

/// `first` is whole where it can be. What is left out is in the old document.
fn bounded(first: Vec<String>, parts: Vec<String>) -> Vec<String> {
    let mut lines: Vec<String> = first.into_iter().chain(parts).collect();
    if lines.len() > ENTRIES {
        let more = lines.len() - (ENTRIES - 1);
        lines.truncate(ENTRIES - 1);
        lines.push(format!("and {more} more, which the old document shows"));
    }
    let cut = |line: &String| redact(line).chars().take(ENTRY).collect();
    lines.iter().map(cut).collect()
}

impl Kept {
    /// Whether the next lander can read it.
    fn sound(&self, repo: &str) -> Result<()> {
        Journal::check_front(&self.queue, self.attempt.as_ref())?;
        Journal::restore(repo, &self.value()?).map(drop)
    }
}

impl Journal {
    /// Whether this renewal has written something. Then it goes on until it is done.
    pub(crate) async fn renewal_began(hub: &dyn Hub, repo: &str, by: &str) -> Result<bool> {
        Ok(hub.doc_get(&copy_key(repo, by)?).await?.is_some())
    }

    /// Whether the saved document is there and cannot be read.
    pub(crate) async fn is_unread(hub: &dyn Hub, repo: &str) -> Result<bool> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        match Self::readable(hub, &name, repo).await {
            Ok(()) => Ok(false),
            Err(e) if e.is::<Unread>() => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// The answer of the renewal `by`, if it is done, read without the lease.
    pub(crate) async fn renewed(hub: &dyn Hub, repo: &str, by: &str) -> Result<Option<Renewed>> {
        let Some(copy) = hub.doc_get(&copy_key(repo, by)?).await? else {
            return Ok(None);
        };
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(None);
        };
        let (doc, lease) = split(doc);
        let read = lease.and_then(|_| Self::restore(repo, &doc.value));
        Ok(read
            .ok()
            .and_then(|kept| Self::answer(repo, &kept, by, copy.value)))
    }

    /// The answer that a document which reads has for the renewal with this copy.
    fn answer(repo: &str, kept: &Kept, by: &str, copy: Value) -> Option<Renewed> {
        let set_aside = match kept.renewed.get(by) {
            Some(lines) => lines.clone(),
            // Only its lease was at fault. That went with the first write, and a crash
            // after it leaves nothing else to do.
            None if Self::restore(repo, &copy).is_ok() => vec![LEASE.into()],
            None => return None,
        };
        Some(Renewed {
            before: copy,
            set_aside,
        })
    }

    /// Get past the dispatch document of `repo`. `began`: whether something is written, by
    /// this try or by an earlier one of the same request.
    pub(crate) async fn renew(
        hub: Arc<dyn Hub>,
        repo: &str,
        r: &Renewal<'_>,
        began: &mut bool,
    ) -> Result<Renewed> {
        let name = format!("doc.lander.dispatch.{}", queue::token(repo)?);
        let key = copy_key(repo, r.by)?;
        let copy = hub.doc_get(&key).await?.map(|doc| doc.value);
        let doc = hub.doc_get(&name).await?;
        let doc = doc.with_context(|| NotRenewed(format!("there is no {name}")))?;
        let now = doc.revision;
        let (doc, lease) = split(doc);
        if lease.is_ok()
            && let Ok(kept) = Self::restore(repo, &doc.value)
        {
            let done = copy.and_then(|copy| Self::answer(repo, &kept, r.by, copy));
            return done.with_context(|| {
                NotRenewed(format!("the lander can read {name} at revision {now}"))
            });
        }
        // Taking the lease moves the revision, so a repeat goes by the copy.
        match &copy {
            Some(copy) => ensure!(
                doc.value == *copy || doc.value == holdable(copy),
                NotRenewed(CHANGED.into())
            ),
            None => ensure!(
                now.0 == r.at,
                NotRenewed(format!("{name} is at revision {now} now, not at {}", r.at))
            ),
        }
        if let Ok(Some(held)) = &lease
            && held.until > hub.clock().now()
        {
            let (holder, since) = (held.holder.clone(), held.acquired_at);
            return Err(LeaseError::Held {
                name,
                holder,
                since,
            }
            .into());
        }
        ensure!(
            r.remotes.identity().await? == r.receiver,
            NotRenewed("the forge does not have that receiver now".into())
        );
        (r.allowed)()?;
        let raw = match copy {
            Some(copy) => copy,
            None => {
                *began = true;
                write_once(hub.as_ref(), &key, doc.value.clone()).await?;
                doc.value.clone()
            }
        };
        let held = holdable(&raw);
        if lease.is_err() || doc.value != held {
            // At the revision that was read, so it fences an older holder.
            hub.doc_update(&name, held.clone(), now).await?;
        }
        let ttl = seconds(r.figures.lease_seconds);
        let mut journal = Self {
            lease: lock_acquire(hub.clone(), &name, r.holder, ttl).await?,
            hub,
            ttl,
            repo: repo.into(),
            kept: Kept::empty(repo)?,
            published: false,
            sent: Sent::Lost,
            count_first: r.figures.attempts_counted,
            reason_chars: r.figures.attempts_reason_chars,
        };
        let done = journal.rewrite(raw, &held, r).await;
        if let Err(e) = journal.release().await {
            tracing::warn!(repo, why = %redact(&e.to_string()), "lease not released");
        }
        done
    }

    async fn rewrite(&mut self, raw: Value, held: &Value, r: &Renewal<'_>) -> Result<Renewed> {
        ensure!(self.lease.value() == held, NotRenewed(CHANGED.into()));
        // No push of an earlier attempt can land after this.
        r.remotes.advance_mark_if(r.allowed).await?;
        self.lease.refresh().await?;
        let public = self.hub.doc_get(&queue::public_key(&self.repo)?).await?;
        let public = public.map(|doc| doc.value).unwrap_or_default();
        let mut plan = self.sort(&raw, &public, r, true).await?;
        if let Err(e) = plan.kept.sound(&self.repo) {
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo = self.repo, %why, "the rows do not fit together: none is kept");
            plan = self.sort(&raw, &public, r, false).await?;
        }
        let Plan {
            mut kept,
            landed,
            lost,
            set_aside,
        } = plan;
        self.lease.refresh().await?;
        (r.allowed)()?;
        if let Some(landed) = &landed {
            if let Some(event) = &landed.event {
                state_once(self.hub.as_ref(), event.clone()).await?;
            }
            self.end_fences(landed.ask.pr).await?;
        }
        for ask in &lost {
            let event = Draft::new("evt.lander.refused", lost_body(ask))
                .id(refused_id(&ask.request))
                .about(ask.about());
            state_once(self.hub.as_ref(), event).await?;
        }
        kept.renewed.insert(r.by.into(), set_aside.clone());
        self.lease.refresh().await?;
        self.save_if(kept, r.allowed).await?;
        if let Some(landed) = landed
            && let Err(e) = r.remotes.mirror_main(&landed.merge, r.receiver).await
        {
            // The next landing brings it.
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo = self.repo, %why, "the second host lacks the last landing");
        }
        Ok(Renewed {
            before: raw,
            set_aside,
        })
    }

    /// What stays, what landed and what is lost. A repeat gives the same, but that what it
    /// has stated is found stated. `whole`: as much as reads. Else no ask and no attempt.
    async fn sort(
        &self,
        raw: &Value,
        public: &Value,
        r: &Renewal<'_>,
        whole: bool,
    ) -> Result<Plan> {
        let repo = self.repo.as_str();
        let read = Readable::of(repo, raw);
        let known = self.known(raw, public, &read).await?;
        let mut parts = read.dropped.clone();
        let mut kept = self.beside(raw, &mut parts)?;
        let first = self.count_first;

        let stays = |a: &LandAsk| whole && known.get(&a.request).is_some_and(|k| !k.refused);
        let attempt = &raw["attempt"];
        let record = Record::deserialize(attempt).ok().filter(|record| {
            let own = !record.outstanding()
                || record.over.is_some()
                || read.asks.contains(&record.ask) && stays(&record.ask);
            whole
                && own
                && record.validate(repo).is_ok()
                && serde_json::to_value(record).is_ok_and(|same| same == *attempt)
        });
        let none = raw.get("attempt").is_some_and(Value::is_null);
        let settled = record.is_some() || none || is_over(raw);
        let landed = match settled {
            true => None,
            false => self.landed_last(raw, &known, r).await?,
        };
        let mut lines = vec![match Self::restore(repo, raw) {
            Ok(_) => LEASE.into(),
            Err(e) => format!("{e:#}"),
        }];
        lines.extend(match (&record, &landed) {
            (Some(record), _) => Some(format!("the attempt {} stays as it was", record.nonce)),
            (None, Some(landed)) => Some(format!("the attempt landed as {}", landed.merge)),
            _ if none => None,
            _ if is_over(raw) => Some("the attempt was over, and its record is dropped".into()),
            _ => Some("the attempt did not land, and its record is dropped".into()),
        });
        if let Some(landed) = &landed {
            kept.counted.add(&landed.nonce, Fate::Landed, first);
            kept.fences.retain(|f| f.pr != landed.ask.pr);
            kept.ends.extend(landed.ended.clone());
        } else if !settled && let Some(nonce) = attempt["nonce"].as_str().filter(|n| hub::is_id(n))
        {
            kept.counted.add(nonce, Fate::Lost, first);
        }

        // Where a pending drop cannot be read, the operator may have dropped the attempt's
        // ask, and a dropped ask never comes back.
        let no_drop = raw.get("dropping").is_some_and(Value::is_null);
        let active = record.as_ref().filter(|r| r.outstanding());
        let active = active.filter(|r| r.over.is_none()).map(|r| r.ask.clone());
        let is_active = |id: &str| active.as_ref().is_some_and(|a| a.request == id);
        let is_dropped = |id: &str, k: &Known| {
            let of_lost = record.is_none() && k.own && !no_drop;
            !is_active(id) && (of_lost || raw["dropping"]["request"] == id)
        };
        let has_landed = |k: &Known| {
            let ask = k.ask.as_ref();
            landed.as_ref().is_some_and(|landed| {
                ask.is_some_and(|a| a.pr == landed.ask.pr && a.head == landed.ask.head)
            })
        };
        let mut asks = Vec::new();
        for ask in &read.asks {
            let over = known
                .get(&ask.request)
                .is_none_or(|k| has_landed(k) || is_dropped(&ask.request, k));
            if over || !stays(ask) {
                continue;
            }
            if !ask.under_way || is_active(&ask.request) {
                asks.push(ask.clone());
            } else if let Ok(ask) = ask.clone().waits_again() {
                asks.push(ask);
            }
        }

        let (mut lost, mut untold) = (Vec::new(), Vec::new());
        let (mut gone, mut withdrawn) = (Vec::new(), Vec::new());
        for (id, k) in &known {
            if asks.iter().any(|a| a.request == *id) {
                continue;
            }
            if k.refused {
                gone.push(id.as_str());
            } else if has_landed(k) {
                // The attempt's own line has it.
            } else if is_dropped(id, k) {
                withdrawn.push(id.as_str());
            } else if let Some(ask) = &k.ask {
                if k.open || !self.is_closed(ask, k, &read, &kept, r).await? {
                    lost.push(ask.clone());
                }
            } else {
                untold.push(id.as_str());
            }
        }
        let told: Vec<_> = lost.iter().map(|a| a.request.as_str()).collect();
        lines.extend(listed("lost asks, each refused", &told));
        let what = "lost asks of no known pull request, so nobody is told";
        lines.extend(listed(what, &untold));
        lines.extend(listed(
            "left the queue, as the operator's drop waited",
            &withdrawn,
        ));
        lines.extend(listed("left the queue, as refused before", &gone));

        let accepted = match whole {
            true => read.accepted,
            false => BTreeMap::new(),
        };
        let dropping = active.clone().filter(|_| !no_drop);
        kept.queue = Queue::of(repo, asks, accepted, dropping);
        kept.attempt = record;
        if let Some(refusal) = raw.get("refusal").filter(|refusal| !refusal.is_null()) {
            let refusal = Refusal::deserialize(refusal).ok();
            kept.refusal = refusal.filter(|r| kept.queue.refusable(&r.ask).is_ok());
            if kept.refusal.is_none() {
                parts.push("refusal: it does not read, or its ask left".into());
            }
        }
        if !whole {
            parts.insert(
                0,
                "the queue: its rows do not fit together, so none stays".into(),
            );
        }
        Ok(Plan {
            kept,
            landed,
            lost,
            set_aside: bounded(lines, parts),
        })
    }

    /// The rows beside the queue and the attempt. What does not read is dropped.
    fn beside(&self, raw: &Value, dropped: &mut Vec<String>) -> Result<Kept> {
        let mut kept = Kept::empty(&self.repo)?;
        // Each names a document later on.
        let sound = |f: &Fence| f.pr > 0 && f.task > 0 && crate::git::full_head(&f.head);
        kept.fences = rows(raw, "fences", sound, dropped);
        kept.drops = rows(raw, "drops", |d: &Dropped| hub::is_id(&d.by), dropped);
        // Saved when only the last one was kept.
        if raw.get("drops").is_none()
            && let Some(last) = raw.get("dropped").filter(|last| !last.is_null())
        {
            match Dropped::deserialize(last) {
                Ok(last) if hub::is_id(&last.by) => kept.drops.push(last),
                Ok(_) => dropped.push("dropped: it is not valid".into()),
                Err(e) => dropped.push(format!("dropped: {e}")),
            }
        }
        kept.ends = by_request(raw, "ends", dropped);
        kept.renewed = by_request(raw, "renewed", dropped);
        kept.counted = Counted::of(rows(raw, "counted", |_| true, dropped));
        kept.gates = rows(raw, "gates", |_| true, dropped);
        Ok(kept)
    }

    /// Each ask that can have been open.
    async fn known(
        &self,
        raw: &Value,
        public: &Value,
        read: &Readable,
    ) -> Result<BTreeMap<String, Known>> {
        let mut all = BTreeMap::<String, Known>::new();
        for (id, row) in named(&raw["asks"]) {
            let k = all.entry(id.into()).or_default();
            k.open = true;
            k.own |= row["under_way"] == true;
        }
        let rows = raw["asks"].as_array();
        for (id, row) in named(&public["asks"]) {
            let k = all.entry(id.into()).or_default();
            k.public = true;
            k.own |= rows.is_none() && row["under_way"] == true;
        }
        // A row that names no request can be of any that was accepted.
        if rows.is_none_or(|rows| named(&raw["asks"]).count() < rows.len()) {
            for (id, _) in read.accepted.iter().filter(|(_, a)| a.opened()) {
                all.entry(id.clone()).or_default();
            }
        }
        let own = &raw["attempt"]["ask"];
        if !by_override(raw)
            && let Some(id) = own["request"].as_str().filter(|id| hub::is_id(id))
        {
            if !is_over(raw) {
                all.entry(id.into()).or_default().own = true;
            } else if let Some(k) = all.get_mut(id) {
                // The ask of an attempt that is over can be long gone.
                k.own = true;
            }
        }
        for (id, k) in &mut all {
            k.ask = ask_of(&self.repo, id, raw, public, read);
            let told = self.hub.fetch(&refused_id(id)).await?;
            let told = told.filter(|m| m.place.stream == hub::EVENTS);
            let ours = k.ask.as_ref().map(lost_body);
            k.refused = told.is_some_and(|m| Some(m.body) != ours);
        }
        Ok(all)
    }

    /// Whether an ask that the old queue does not show as open had ended before. Each end
    /// leaves something: a landing, a drop or a newer ask. A refusal is looked for before.
    async fn is_closed(
        &self,
        ask: &LandAsk,
        k: &Known,
        read: &Readable,
        kept: &Kept,
        r: &Renewal<'_>,
    ) -> Result<bool> {
        let place = read.accepted.get(&ask.request).map(Accepted::seq);
        let newer = |a: &Accepted| {
            a.opened() && a.pr() == Some(ask.pr) && place.is_some_and(|place| a.seq() > place)
        };
        let other = |a: &LandAsk| a.pr == ask.pr && a.request != ask.request;
        if read.asks.iter().any(other)
            || read.accepted.values().any(newer)
            || kept.drops.iter().any(|d| d.ask.request == ask.request)
        {
            return Ok(true);
        }
        // A person can ask for a dropped head again, and the public queue shows that.
        if !k.public {
            let (pr, task, head) = (ask.pr, ask.task(), ask.head.as_str());
            let fenced = |f: &Fence| (f.pr, f.task, f.head.as_str()) == (pr, task, head);
            let key = format!("{}{task}.{head}", fences_key(&self.repo, pr)?);
            if kept.fences.iter().any(fenced) || self.hub.doc_get(&key).await?.is_some() {
                return Ok(true);
            }
        }
        r.remotes.on_main(&ask.head).await
    }

    /// The last landing on the forge, if it is the lost attempt's: one that is not stated,
    /// or that what is left of the attempt names.
    async fn landed_last(
        &self,
        raw: &Value,
        known: &BTreeMap<String, Known>,
        r: &Renewal<'_>,
    ) -> Result<Option<Landed>> {
        let Some((made, merge)) = r.remotes.last_landing().await? else {
            return Ok(None);
        };
        let Some(land) = made.land else {
            return Ok(None);
        };
        let repo = self.repo.as_str();
        let id = landed_id(repo, land.pr, &merge);
        let stated = self.hub.fetch(&id).await?;
        let stated = stated.is_some_and(|m| m.place.stream == hub::EVENTS);
        let attempt = &raw["attempt"];
        let named = attempt["ask"]["pr"] == land.pr && attempt["ask"]["head"] == land.head;
        let of_land = |a: &&LandAsk| a.pr == land.pr && a.head == land.head;
        let own = known.values().filter(|k| k.own);
        let own = own.filter_map(|k| k.ask.as_ref()).any(|a| of_land(&a));
        if stated && !named && !own && attempt["nonce"] != made.nonce {
            return Ok(None);
        }
        let ask = known.values().filter_map(|k| k.ask.as_ref()).find(of_land);
        let ask = match ask.cloned() {
            Some(ask) => Some(ask),
            None if named => LandAsk::named(repo, &id, &attempt["ask"]),
            None => {
                let task = r.history.lock().await.task_of(repo, land.pr).await;
                let task = match task {
                    Err(e) if !e.is::<HubError>() => {
                        let why = redact(&format!("{e:#}"));
                        tracing::warn!(repo, pr = land.pr, %why, "task not known");
                        None
                    }
                    task => task?,
                };
                let about = json!({"pr":land.pr,"head":land.head,"issue":task});
                LandAsk::named(repo, &id, &about)
            }
        };
        let ask = ask.context("the mark names no change")?;
        // What an override saved, where the attempt that it is in is this one.
        let request = attempt["ask"]["request"].as_str();
        let request = request.filter(|id| named && land.by == By::Override && hub::is_id(id));
        let over = request.and_then(|_| Over::deserialize(&attempt["over"]).ok());
        let ended = request.map(|request| {
            let unmet = over.as_ref().map(|over| over.unmet.clone());
            let merged = Merged {
                merge: merge.clone(),
                previous_main: land.base.clone(),
                unmet: unmet.unwrap_or_default(),
            };
            (request.to_owned(), Ended::Landed(merged))
        });
        let event = match stated {
            true => None,
            false => {
                let moved = (land.base.as_str(), merge.as_str());
                let units = follow::touched(&r.remotes.ws, r.file, repo, moved).await?;
                let mark = match land.by {
                    By::Rules => "rules",
                    By::Override => "owner",
                };
                let body = json!({
                    "merge": {
                        "merge_commit": merge,
                        "resulting_main": merge,
                        "previous_main": land.base
                    },
                    "units": units,
                    "mark": mark
                });
                let forced = request.zip(over).map(|(request, over)| {
                    let mut body = body.clone();
                    body["mark"] = json!("override");
                    body["override"] = json!({
                        "request": request,
                        "by": over.by,
                        "reason": over.reason,
                        "unmet": over.unmet
                    });
                    body
                });
                let valid = |body: &Value| schema::accepts("evt.lander.landed.v1", body);
                let body = forced.filter(valid).unwrap_or(body);
                ensure!(valid(&body), "invalid landed event");
                Some(
                    Draft::new("evt.lander.landed", body)
                        .id(id)
                        .about(ask.about()),
                )
            }
        };
        Ok(Some(Landed {
            ask,
            merge,
            nonce: made.nonce,
            event,
            ended,
        }))
    }
}

/// The old document as the override's record has it.
pub(crate) fn shown(repo: &str, by: &str, before: Value) -> Result<Value> {
    if before.to_string().len() <= INLINE {
        return Ok(before);
    }
    Ok(json!({"kept_in": copy_key(repo, by)?}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_set_aside_keeps_to_the_bounds_of_the_record() {
        let ids: Vec<String> = (0..9).map(|n| format!("{n}{}", "i".repeat(99))).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let lines = listed("lost asks", &ids);
        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|line| line.len() <= ENTRY), "{lines:?}");
        assert!(ids.iter().all(|id| lines.iter().any(|l| l.contains(id))));
        let parts = vec!["\u{e9}".repeat(2 * ENTRY); 2 * ENTRIES];
        let all = bounded(lines.clone(), parts);
        assert_eq!(all[..5], lines);
        assert_eq!(all.len(), ENTRIES);
        assert!(all.iter().all(|line| line.chars().count() <= ENTRY));
        let more = 5 + 2 * ENTRIES - (ENTRIES - 1);
        assert!(all[ENTRIES - 1].starts_with(&format!("and {more} more")));
    }
}
