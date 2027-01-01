//! The way `queue-renew` (hgl-ai#4581): past a dispatch document that cannot be read. What
//! still reads is kept row by row, git says what became of a lost attempt, and the asker of
//! each lost ask is told. Nothing lands by it. What was decided is saved before any of it is
//! done, so that a repeat does the same.
use super::*;
use crate::{
    evidence::carry,
    follow,
    history::{self, History, Remade},
    queue::Readable,
    redact::redact,
    schema,
    settings::seconds,
    standing::{End, refused, refused_id},
};
use hgl_ai_kit::{
    Changed, Claim, EventStep, Override, Place, clock::utc_stamp, hub::nats::MAX_MESSAGE_BYTES, way,
};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

mod confirmation;
mod forge;
use forge::Told;

/// The bounds that `override-record.v1` gives for what a way set aside.
const ENTRIES: usize = 64;
const ENTRY: usize = 256;
const SHORTENED: &str = " (cut: the old document has the part)";
const TOO_LARGE: &str = "the old document is too large for this record: the lander's private \
                         copy under this request has it whole";
/// The kit's first write for each override (`way::Claim`).
const CLAIM: &str = "doc.lander.override-claim.";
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
    /// Who sent the request, and its body: the override's record repeats them.
    pub sender: &'a str,
    pub over: &'a Override,
    pub remotes: &'a Remotes,
    /// The landing settings.
    pub file: &'a Value,
    pub history: &'a Mutex<History>,
    pub mended: &'a Arc<Mended>,
    pub figures: &'a Figures,
    pub holder: &'a str,
    /// Asked last before the mark moves, before an event is stated and before the save. Its
    /// error is a [NotRenewed].
    pub allowed: &'a Allowed<'a>,
}

/// The answer.
#[derive(Debug)]
pub(crate) struct Renewed {
    /// The old document without its lease. `None`: the override's record has no room for it,
    /// as what was set aside says.
    pub before: Option<Value>,
    pub set_aside: Vec<String>,
}

impl Renewed {
    fn new(before: Value, set_aside: Vec<String>) -> Self {
        let whole = set_aside.iter().all(|line| line != TOO_LARGE);
        Self {
            before: whole.then_some(before),
            set_aside,
        }
    }
}

impl Renewal<'_> {
    /// Whether it is still as the operator said, and still allowed.
    async fn holds(&self) -> Result<()> {
        ensure!(
            self.remotes.identity().await? == self.receiver,
            NotRenewed("the forge does not have that receiver now".into())
        );
        (self.allowed)()
    }

    /// Whether the event of the override's record has room for the old document beside these
    /// lines.
    fn fits(&self, raw: &Value, set_aside: &[String]) -> bool {
        let record = way::Record {
            request: self.by.into(),
            by: self.sender.into(),
            way: self.over.way.clone(),
            item: self.over.item.clone(),
            reason: self.over.reason.clone(),
            thread: self.over.thread.clone(),
            outcome: way::Outcome::Done,
            refusal: None,
            changed: Changed {
                set_aside: set_aside.to_vec(),
                before: Some(raw.clone()),
                ..Default::default()
            },
        };
        event_size(&record) <= MAX_MESSAGE_BYTES
    }

    /// No push of an earlier attempt can land after this. Only the forge that the operator
    /// named takes it.
    async fn fence(&self) -> Result<()> {
        self.remotes.fence_for(self.receiver, self.allowed).await
    }
}

/// An ask that the old document or the public queue names.
#[derive(Default)]
struct Known {
    /// `None`: nothing that reads says which head of which pull request it is for.
    ask: Option<LandAsk>,
    /// It is the ask of the last attempt.
    own: bool,
    /// Only what is left of the attempt itself says so.
    by_attempt: bool,
    /// The pull request that something names, also where nothing names a head.
    pr: Option<u64>,
    /// The old queue has it as open.
    open: bool,
    /// It was refused, by whatever way. Where that is still to be stated, it is owed.
    refused: bool,
    /// The head is the one that Forge last named, and it is not certain that the ask is of it.
    latest: bool,
    /// It is here only because its refusal is still owed. So it does not say what landed.
    owed_only: bool,
}

/// By each head that came onto `main`, the merges that joined it.
type Merges = BTreeMap<String, Vec<String>>;

/// Give the ask the task that the mark says the landing was judged for. An event
/// that states the landing has to be about the same. `false`: the mark names none.
fn take_marked_task(land: &Land, ask: &mut LandAsk, event: Option<&Message>) -> Result<bool> {
    let Some(task) = land.issue else {
        return Ok(false);
    };
    ask.issue = Some(task).filter(|task| *task != land.pr);
    ensure!(
        event.is_none_or(|m| {
            m.env.sender == "lander"
                && m.env.kind == "evt.lander.landed"
                && m.env.v == 1
                && m.env.about == Some(ask.about())
        }),
        "conflicting event for the landing of #{}",
        land.pr
    );
    Ok(true)
}

/// The lost attempt, which landed.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Settled {
    /// The pull request, head and task that the event is about.
    ask: LandAsk,
    merge: String,
    /// The body of the event. `None`: it was stated before.
    event: Option<Value>,
}

struct Landed {
    prefix: Option<Vec<Settled>>,
    settled: Settled,
    nonce: String,
    /// Of an override: its request, and what the kit is to hear.
    ended: Option<(String, Ended)>,
}

impl Landed {
    fn members(&self) -> impl Iterator<Item = &Settled> {
        self.prefix.iter().flatten().chain([&self.settled])
    }
}

/// What was decided. It is saved once, before any of it is done.
#[derive(Debug, Serialize, Deserialize)]
struct Plan {
    /// The name of the document that has the new queue.
    queue: String,
    /// Earlier members in landing order. Empty for a train of one.
    /// Absent for a single landing and for plans predating trains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix: Option<Vec<Settled>>,
    landed: Option<Settled>,
    /// The pages of the asks to refuse, each a [LandAsk].
    lost: Vec<String>,
    /// The fences that the landing ends, each at its revision: a later one stays.
    fences: BTreeMap<String, Revision>,
    /// The old document's own fences that the landing ends ([Journal::end_fences]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ended: Vec<Fence>,
    /// The pages of all that was set aside, of which the answer has as much as it can.
    listed: Vec<String>,
}

impl Plan {
    fn members(&self) -> impl Iterator<Item = &Settled> {
        self.prefix.iter().flatten().chain(&self.landed)
    }

    async fn publish(&self, hub: &dyn Hub, repo: &str) -> Result<()> {
        for landed in self.members() {
            let Some(body) = &landed.event else { continue };
            let id = landed_id(repo, landed.ask.pr, &landed.merge);
            let event = Draft::new("evt.lander.landed", body.clone());
            state_once(hub, event.id(id).about(landed.ask.about())).await?;
        }
        if self.prefix.is_some() {
            let tip = &self.landed.as_ref().context("missing train tip")?.merge;
            let rows = self
                .members()
                .map(|m| (m.ask.pr, m.ask.head.as_str(), m.merge.as_str()));
            train::published(hub, repo, tip, rows).await?;
        }
        Ok(())
    }
}

struct Sorted {
    kept: Kept,
    landed: Option<Landed>,
    /// The old document's fences that the landing ends, and those that were over.
    ended: Vec<Fence>,
    lost: Vec<LandAsk>,
    /// The fault, the attempt and the asks.
    first: Vec<String>,
    /// Each part that is dropped.
    parts: Vec<String>,
}

/// Decides, and carries out. It needs no lease: [Journal::while_held] keeps that.
struct Sorter<'a> {
    hub: Arc<dyn Hub>,
    repo: &'a str,
    r: &'a Renewal<'a>,
    /// The document of the old value.
    copy: String,
}

fn copy_key(repo: &str, by: &str) -> Result<String> {
    ensure!(hub::is_id(by), "invalid override id");
    Ok(format!("doc.lander.renewal.{}.{by}", queue::token(repo)?))
}

/// The kit's lease needs an object. This one cannot be read either. It is small, as the old
/// value can be as large as a document can be, and the copy has that.
fn holdable(raw: &Value) -> Value {
    match raw.is_object() {
        true => raw.clone(),
        false => json!({"unreadable": digest(raw)}),
    }
}

fn digest(value: &Value) -> String {
    let digest = format!("{:x}", Sha256::digest(value.to_string()));
    digest[..16].into()
}

/// The most page keys kept directly in one directory (the plan or a directory page).
/// Even with maximum-length repo and override IDs, 128 keys stay well inside a hub document.
const DIR_PAGES: usize = 128;
/// Deepest nested directory tree accepted when reading a plan (`128^8` pages).
const MAX_DIR_DEPTH: usize = 8;

/// Write this list in documents under `name`, as it can be too long for one. If there are more
/// than [DIR_PAGES] pages, group their keys into directory pages so the plan itself stays small
/// regardless of `page_bytes`.
async fn write_pages<T: Serialize>(
    hub: &dyn Hub,
    name: &str,
    all: &[T],
    page_bytes: usize,
) -> Result<Vec<String>> {
    let mut pages: Vec<Vec<Value>> = Vec::new();
    let mut size = 0;
    for one in all {
        let one = json!(one);
        let len = one.to_string().len();
        match pages.last_mut() {
            Some(page) if size + 1 + len <= page_bytes => {
                page.push(one);
                size += 1 + len;
            }
            _ => {
                pages.push(vec![one]);
                size = 2 + len;
            }
        }
    }
    let mut names = Vec::new();
    for page in pages {
        let page = Value::Array(page);
        let key = format!("{name}-{}", digest(&page));
        write_once(hub, &key, page).await?;
        names.push(key);
    }
    while names.len() > DIR_PAGES {
        let mut next = Vec::new();
        for chunk in names.chunks(DIR_PAGES) {
            let dir = json!({"pages": chunk});
            let key = format!("{name}-dir-{}", digest(&dir));
            write_once(hub, &key, dir).await?;
            next.push(key);
        }
        names = next;
    }
    Ok(names)
}

async fn read_pages<T: DeserializeOwned>(hub: &dyn Hub, names: &[String]) -> Result<Vec<T>> {
    let mut all = Vec::new();
    let mut open: Vec<(String, usize)> = names.iter().rev().cloned().map(|n| (n, 0)).collect();
    while let Some((name, depth)) = open.pop() {
        ensure!(
            depth <= MAX_DIR_DEPTH,
            "the plan directory is too deep at {name}"
        );
        let page = hub.doc_get(&name).await?;
        let page = page.with_context(|| format!("the plan has lost {name}"))?;
        let (stem, want) = name
            .rsplit_once('-')
            .with_context(|| format!("invalid plan page name {name}"))?;
        ensure!(
            digest(&page.value) == want,
            "the plan page {name} was changed"
        );
        if let Some(base) = stem.strip_suffix("-dir") {
            let obj = page
                .value
                .as_object()
                .filter(|obj| obj.len() == 1 && obj.contains_key("pages"))
                .with_context(|| format!("invalid plan directory {name}"))?;
            let children: Vec<String> = serde_json::from_value(obj["pages"].clone())?;
            ensure!(!children.is_empty(), "empty plan directory {name}");
            let prefix = format!("{base}-");
            for child in &children {
                ensure!(
                    child != &name && child.starts_with(&prefix),
                    "invalid plan directory entry {child} in {name}"
                );
            }
            open.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
        } else {
            ensure!(page.value.is_array(), "invalid plan page {name}");
            all.extend(serde_json::from_value::<Vec<T>>(page.value)?);
        }
    }
    Ok(all)
}

/// The refusal of an ask that is lost.
pub(super) fn lost_event(ask: &LandAsk) -> Draft {
    let end = End {
        failure: "blocked",
        kind: "BLOCKED",
    };
    Draft::new("evt.lander.refused", refused(ask, end, LOST, None))
        .id(refused_id(&ask.request))
        .about(ask.about())
}

/// The rows of a queue that name their request.
fn named(asks: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let rows = asks.as_array().into_iter().flatten();
    rows.filter_map(|row| {
        let id = row["request"].as_str().filter(|id| hub::is_id(id))?;
        Some((id, row))
    })
}

/// Each part of the old documents that says what this request asked for.
fn abouts<'a>(id: &str, raw: &'a Value, public: &'a Value) -> Vec<&'a Value> {
    let sent = &raw["accepted"][id]["fixed"]["about"];
    let rows = named(&public["asks"]).chain(named(&raw["asks"]));
    let rows = rows.filter(|(request, _)| *request == id);
    let own = &raw["attempt"]["ask"];
    let own = (own["request"] == id).then_some(own);
    let shown = rows.map(|(_, row)| row).chain(own);
    std::iter::once(sent).chain(shown).collect()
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
    let all = abouts(id, raw, public);
    let whole = all.iter().find_map(|about| LandAsk::named(repo, id, about));
    // One can have the pull request and another the head.
    whole.or_else(|| {
        let first = |name: &str, sound: fn(&Value) -> bool| {
            let mut values = all.iter().map(|about| &about[name]);
            values.find(|value| sound(value)).cloned()
        };
        let head = |head: &Value| head.as_str().is_some_and(crate::git::full_head);
        let about = json!({
            "pr": first("pr", Value::is_u64),
            "head": first("head", head),
            "issue": first("issue", Value::is_u64)
        });
        LandAsk::named(repo, id, &about)
    })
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

/// One row of each gate, the last one: they are in the order asked for.
fn last_of_each(gates: Vec<AskedOn>, dropped: &mut Vec<String>) -> Vec<AskedOn> {
    let mut kept = Vec::<AskedOn>::new();
    for gate in gates {
        let AskedOn {
            request,
            unit,
            platform,
            ..
        } = &gate;
        let known = kept.len();
        kept.retain(|old| !old.is_of(request, unit, platform));
        if kept.len() < known {
            let why = "a later row is of the same gate";
            dropped.push(format!("gates {request} {unit} {platform}: {why}"));
        }
        kept.push(gate);
    }
    kept
}

/// One fence of each head, the newest one.
fn newest_of_each(fences: Vec<Fence>, dropped: &mut Vec<String>) -> Vec<Fence> {
    let mut kept = Vec::<Fence>::new();
    for fence in fences {
        let Some(i) = kept.iter().position(|old| old.same(&fence)) else {
            kept.push(fence);
            continue;
        };
        let Fence { pr, task, head, .. } = &fence;
        let why = "a newer row is of the same head";
        dropped.push(format!("fences {pr} {task} {head}: {why}"));
        if kept[i].at() < fence.at() {
            kept[i] = fence;
        }
    }
    kept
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

/// Everything that was set aside. The asks are first, and the parts can be too many.
/// The first lines (fault, attempt and lost asks) keep at least [ENTRY] characters so the
/// public record keeps every lost-ask line whole.
fn inventory(
    first: Vec<String>,
    parts: Vec<String>,
    max_bytes: usize,
    line_chars: usize,
) -> Vec<String> {
    let cut = |line: &String, limit: usize| -> String {
        let line = redact(line);
        if line.chars().count() <= limit {
            return line;
        }
        let kept: String = line.chars().take(limit).collect();
        kept + SHORTENED
    };
    let first_limit = line_chars.max(ENTRY);
    let mut lines: Vec<String> = first.iter().map(|line| cut(line, first_limit)).collect();
    let mut room = max_bytes;
    for (i, part) in parts.iter().enumerate() {
        let part = cut(part, line_chars);
        if room < part.len() {
            let more = parts.len() - i;
            lines.push(format!(
                "{more} more parts, which only the old document shows"
            ));
            break;
        }
        room -= part.len();
        lines.push(part);
    }
    lines
}

/// As much of it as the record can have. The last line says what is left out, and what is cut.
fn bounded(listed: &[String]) -> Vec<String> {
    let short = |line: &String| line.chars().count() > ENTRY;
    if listed.len() <= ENTRIES && !listed.iter().any(short) {
        return listed.to_vec();
    }
    let shown = &listed[..listed.len().min(ENTRIES - 1)];
    let (left, cut) = (
        listed.len() - shown.len(),
        shown.iter().filter(|l| short(l)).count(),
    );
    let mut lines: Vec<String> = shown
        .iter()
        .map(|line| line.chars().take(ENTRY).collect())
        .collect();
    lines.push(format!(
        "{left} more lines, and {cut} cut here: the lander's private plan under this request has \
         more"
    ));
    lines
}

/// The length of the event that the kit makes of this record. Its ID and its time are always
/// as long as these.
fn event_size(record: &way::Record) -> usize {
    let env = json!({
        "id": "0".repeat(32),
        "kind": "evt.lander.override",
        "v": 1,
        "time": utc_stamp(Time::UNIX_EPOCH),
        "sender": "lander"
    });
    json!({"env": env, "body": record}).to_string().len()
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
            .and_then(|kept| Self::answer(&kept, by, &copy.value)))
    }

    /// The answer that a document which reads has for this renewal. Only the renewal's own
    /// write put it there.
    fn answer(kept: &Kept, by: &str, before: &Value) -> Option<Renewed> {
        let set_aside = kept.renewed.get(by)?.clone();
        Some(Renewed::new(before.clone(), set_aside))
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
        let bad = doc.value.get("_lease").cloned();
        let (doc, lease) = split(doc);
        if let Ok(kept) = Self::restore(repo, &doc.value) {
            if let Some(done) = copy
                .as_ref()
                .and_then(|copy| Self::answer(&kept, r.by, copy))
            {
                // The answer was saved. If the lease broke again, wait for its repair
                // before taking the journal and publishing the queue.
                return lease.map(|_| done);
            }
            if lease.is_ok() {
                let reason = NotRenewed(format!("the lander can read {name} at revision {now}"));
                return Err(anyhow::Error::msg(reason));
            }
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
        r.holds().await?;
        let raw = match copy {
            Some(copy) => copy,
            None => {
                *began = true;
                write_once(hub.as_ref(), &key, doc.value.clone()).await?;
                doc.value.clone()
            }
        };
        if let Some(bad) = bad.filter(|_| lease.is_err()) {
            if let Ok(mut kept) = Self::restore(repo, &raw) {
                // Nothing else is at fault. One write drops the lease and has the answer. It
                // is at the revision that was read, so it fences an older holder.
                r.fence().await?;
                let mut set_aside = vec![LEASE.to_owned()];
                if !r.fits(&raw, &set_aside) {
                    set_aside.push(TOO_LARGE.into());
                }
                kept.renewed.insert(r.by.into(), set_aside.clone());
                r.holds().await?;
                hub.doc_update(&name, kept.value()?, now).await?;
                return Ok(Renewed::new(raw, set_aside));
            }
            // The next write drops it.
            write_once(hub.as_ref(), &format!("{key}.lease"), bad).await?;
        }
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
            owes: true,
            compact_batch: r.figures.dispatch_compact_batch.max(1),
            mended: r.mended.clone(),
        };
        let done = journal.rewrite(raw, &held, r, key).await;
        if let Err(e) = journal.release().await {
            tracing::warn!(repo, why = %redact(&e.to_string()), "lease not released");
        }
        done
    }

    async fn rewrite(
        &mut self,
        raw: Value,
        held: &Value,
        r: &Renewal<'_>,
        copy: String,
    ) -> Result<Renewed> {
        ensure!(self.lease.value() == held, NotRenewed(CHANGED.into()));
        let (hub, repo) = (self.hub.clone(), self.repo.clone());
        let sorter = Sorter {
            hub: hub.clone(),
            repo: &repo,
            r,
            copy,
        };
        self.while_held(r.fence()).await?;
        let key = format!("{}.plan", sorter.copy);
        let plan = match hub.doc_get(&key).await? {
            Some(saved) => serde_json::from_value(saved.value)
                .map_err(|_| anyhow::Error::msg(NotRenewed(CHANGED.into())))?,
            None => {
                let plan = self.while_held(sorter.plan(&raw)).await?;
                // Git was read between the fence and this, so it was that forge's.
                self.while_held(r.holds()).await?;
                // So were the events of one EVT, that of the lander's copy.
                let made = r.history.lock().await.made();
                history::same_evt(hub.as_ref(), made).await?;
                self.lease.refresh().await?;
                write_once(hub.as_ref(), &key, json!(plan)).await?;
                plan
            }
        };
        let queue = hub.doc_get(&plan.queue).await?;
        let queue = queue.context("the plan has lost its queue")?;
        let kept = Self::restore(&repo, &queue.value)?;
        let set_aside = kept.renewed.get(r.by).cloned();
        let set_aside = set_aside.context("the plan has no answer")?;
        self.while_held(r.holds()).await?;
        self.while_held(sorter.carry_out(&plan, &raw)).await?;
        self.while_held(r.holds()).await?;
        self.lease.refresh().await?;
        self.save_if(kept, r.allowed).await?;
        if let Some(landed) = plan.landed
            && let Err(e) = r.remotes.mirror_main(&landed.merge, r.receiver).await
        {
            // The next landing brings it.
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo, %why, "the second host lacks the last landing");
        }
        Ok(Renewed::new(raw, set_aside))
    }

    /// Do this work, and refresh the lease each time that half of it is over. Without the
    /// lease the work ends where it stands.
    pub(super) async fn while_held<T>(
        &mut self,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let clock = self.hub.clock();
        tokio::pin!(work);
        loop {
            let half = self.lease.record().until - self.ttl / 2;
            tokio::select! {
                biased;
                done = &mut work => return done,
                () = clock.until(half) => self.lease.refresh().await?,
            }
        }
    }
}

/// The rows of the old document that name the override whose drop they hold, also where the rest
/// of the row does not read.
fn drop_rows(raw: &Value) -> Vec<(&str, &Value)> {
    let rows = raw["drops"].as_array().into_iter().flatten();
    let rows = rows.chain([&raw["dropped"]]);
    let named = rows.filter_map(|row| Some((row["by"].as_str()?, row)));
    named.filter(|(by, _)| hub::is_id(by)).collect()
}

/// A v5 mark names the task even when all linked issues and queue rows
/// are gone. The event ID stands in for a lost request only in the plan.
fn mark_ask(repo: &str, member: &attempt::Member) -> Result<LandAsk> {
    let id = landed_id(repo, member.pr, &member.merge);
    let about = json!({"pr":member.pr,"head":member.head,"issue":member.issue});
    LandAsk::named(repo, &id, &about).context("invalid train member")
}

fn restore_judgement(member: &attempt::Member, body: &mut Value, existing: bool) -> Result<()> {
    if let Some(audit) = member.audit()? {
        if existing {
            ensure!(
                body["judged"] == audit,
                "conflicting flow decision for #{}",
                member.pr
            );
        } else {
            body["judged"] = audit;
        }
    }
    Ok(())
}

/// Reviews identify the subject but the mark has no request IDs. A
/// published suffix is independent proof even after losing an acceptance.
/// Its identity and bound are checked against the whole mark before use.
fn saved_entry(
    original: &LandAsk,
    member: &attempt::Member,
    pinned: Option<&str>,
    published: Option<&Value>,
    read: &Readable,
) -> Result<(LandAsk, Option<String>)> {
    let stated = published.and_then(|row| row["request"].as_str());
    if member.issue.is_some() && pinned.is_none() {
        ensure!(
            stated.is_none_or(|id| id == original.request),
            "conflicting saved train request for #{}",
            member.pr
        );
        // A verified v5 decision binds the task independently of the
        // optional request. Never put a synthetic ID into the suffix.
        if stated.is_none() && !read.accepted.contains_key(&original.request) {
            return Ok((mark_ask(&original.repo, member)?, None));
        }
    }
    let id = pinned.or(stated).unwrap_or(&original.request);
    let accepted = read.accepted.get(id);
    let proved = match accepted {
        Some(a) => {
            a.opened()
                && a.asked(&original.repo, id).is_some_and(|sent| {
                    sent.about() == original.about()
                        && sent.asked_at.timestamp() == original.asked_at.timestamp()
                })
        }
        None => pinned == Some(&original.request) || stated == Some(id),
    };
    ensure!(
        proved && stated.is_none_or(|prior| prior == id),
        "unproved saved train request for #{}",
        original.pr
    );
    let mut ask = original.clone();
    ask.request = id.to_owned();
    // Replaying a suffix must not add an optional request that it omitted.
    let request = (published.is_none() || stated.is_some()).then(|| id.to_owned());
    Ok((ask, request))
}

impl Sorter<'_> {
    async fn plan(&self, raw: &Value) -> Result<Plan> {
        let hub = self.hub.as_ref();
        let public = hub.doc_get(&queue::public_key(self.repo)?).await?;
        let public = public.map(|doc| doc.value).unwrap_or_default();
        let read = Readable::of(self.repo, raw);
        let known = self.known(raw, &public, &read).await?;
        let mut sorted = self.sort(raw, &read, &known, true).await?;
        if let Err(e) = sorted.kept.sound(self.repo) {
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo = self.repo, %why, "the rows do not fit together: none is kept");
            sorted = self.sort(raw, &read, &known, false).await?;
        }
        let Sorted {
            mut kept,
            landed,
            ended,
            lost,
            first,
            mut parts,
        } = sorted;
        // carry_out archives every row before installing this queue. A
        // split train answer is kept beside its other half. Retrying the
        // same move on the next save would conflict with that archive.
        kept.drops.retain(|drop| {
            let decision = drop
                .aside
                .as_ref()
                .is_some_and(|a| a.get("decision").is_some());
            decision == drop.confirmed.is_some()
        });
        let mut fences = BTreeMap::new();
        for member in landed.iter().flat_map(Landed::members) {
            let under = fences_key(self.repo, member.ask.pr)?;
            for key in hub.doc_keys(&under).await? {
                if let Some(doc) = hub.doc_get(&key).await? {
                    fences.insert(key, doc.revision);
                }
            }
        }
        let bad_lease = hub.doc_get(&format!("{}.lease", self.copy)).await?;
        if bad_lease.is_some() {
            parts.insert(0, LEASE.into());
        }
        let figures = self.r.figures;
        let mut listed = inventory(
            first,
            parts,
            figures.renew_listed_bytes,
            figures.renew_listed_line_chars,
        );
        if !self.r.fits(raw, &bounded(&listed)) {
            listed.insert(1, TOO_LARGE.into());
        }
        kept.renewed.insert(self.r.by.into(), bounded(&listed));
        let value = kept.value()?;
        let queue = format!("{}.queue-{}", self.copy, digest(&value));
        write_once(hub, &queue, value).await?;
        let lost = write_pages(
            hub,
            &format!("{}.lost", self.copy),
            &lost,
            figures.page_bytes,
        )
        .await?;
        let listed = write_pages(
            hub,
            &format!("{}.listed", self.copy),
            &listed,
            figures.page_bytes,
        )
        .await?;
        let (prefix, landed) = match landed {
            Some(landed) => (landed.prefix, Some(landed.settled)),
            None => (None, None),
        };
        Ok(Plan {
            queue,
            prefix,
            landed,
            lost,
            fences,
            ended,
            listed,
        })
    }

    /// State what landed and what is lost, and end the fences of the landing. A repeat finds
    /// what is done. A refusal that cannot be stated, as where its event's ID is taken, stays
    /// owed, and the landing loop tries it again.
    async fn carry_out(&self, plan: &Plan, raw: &Value) -> Result<()> {
        let hub = self.hub.as_ref();
        self.keep_drops(raw).await?;
        plan.publish(hub, self.repo).await?;
        for fence in &plan.ended {
            self.end_fence(fence).await?;
        }
        for (key, revision) in &plan.fences {
            let doc = hub.doc_get(key).await?;
            let Some(doc) = doc.filter(|doc| doc.revision == *revision) else {
                continue;
            };
            let done = match Fence::deserialize(&doc.value) {
                Ok(fence) if fence.ended => continue,
                Ok(fence) => {
                    let end = json!(fence.end());
                    let done = hub.doc_update(key, end, *revision).await;
                    done.map(drop).map_err(Into::into)
                }
                Err(_) => {
                    let how = "a landing ended the fence";
                    unread::mend(hub, self.r.mended, &doc, None, how).await
                }
            };
            match done {
                // A later drop made it.
                Err(e) if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) => {}
                done => done?,
            }
        }
        for Settled { ask, .. } in plan.members() {
            // No ask for this head is among the lost ones.
            let (landed, request) = ((ask.pr, ask.head.as_str()), [ask.request.clone()]);
            let read = Readable::of(self.repo, raw);
            let asked = |id: &str| read.accepted.get(id)?.asked(self.repo, id);
            end_owed(hub, self.repo, landed, &request, asked).await?;
        }
        for ask in read_pages::<LandAsk>(hub, &plan.lost).await? {
            let id = ask.request.as_str();
            // Nothing where a try before this one has told it.
            owe(hub, self.repo, &ask, true).await?;
            for doc in find_owed(hub, self.repo, id).await?.docs {
                if let Some(why) = state_lost(hub, self.repo, id, doc).await? {
                    tracing::warn!(repo = self.repo, why = %redact(&why), "refusal owed");
                }
            }
        }
        Ok(())
    }

    /// Give each drop the document that it would move to. A row that does not read goes there as
    /// it is: the new queue has no row of it. So its override, which acted, waits and is not
    /// refused, and a later renewal still finds what a `set-aside` decided, also where the new
    /// queue loses the row.
    async fn keep_drops(&self, raw: &Value) -> Result<()> {
        let hub = self.hub.as_ref();
        for (by, row) in drop_rows(raw) {
            let known = Dropped::known(row, self.repo, by);
            // As a later save would move it.
            let value = known
                .as_ref()
                .map_or_else(|| row.clone(), |drop| json!(drop));
            let key = Dropped::key(self.repo, by)?;
            match hub.doc_create(&key, value.clone()).await {
                Err(HubError::Conflict { .. }) => {}
                created => {
                    created?;
                    continue;
                }
            }
            let old = match hub.doc_get(&key).await {
                Ok(old) => Some(old.with_context(|| format!("lost document {key}"))?),
                // Not JSON, so it has no revision to write over.
                Err(HubError::Invalid(_)) => None,
                Err(e) => return Err(e.into()),
            };
            if old.as_ref().is_some_and(|old| old.value == value) {
                continue;
            }
            let how = "it has the answer that the row of the queue had";
            match (old, &known) {
                (Some(old), Some(drop)) => match drop.beside(&old.value, self.repo) {
                    Beside::Enough => continue,
                    Beside::Less(new) => {
                        unread::mend(hub, self.r.mended, &old, Some(new), how).await?;
                        continue;
                    }
                    Beside::Other => {}
                },
                // One that says less gives a wrong answer or none, so it gets the row's,
                // unless what still reads of the row is of another ask.
                (Some(old), None) => {
                    let drop = Dropped::known(&old.value, self.repo, by);
                    let less = |d: &Dropped| {
                        says(&row["aside"]) > d.says()
                            && !names_another(&row["ask"], &json!(d.ask))
                            && !d
                                .aside
                                .as_ref()
                                .is_some_and(|a| contradicts(&row["aside"], a))
                    };
                    if let Some(mut drop) = drop.filter(less) {
                        drop.aside = Some(row["aside"].clone());
                        unread::mend(hub, self.r.mended, &old, Some(json!(drop)), how).await?;
                    }
                }
                _ => {}
            }
            // Whatever that document says, a later renewal finds the row too.
            unread::keep_value(hub, &key, row).await?;
        }
        Ok(())
    }

    /// End a fence that the old document had. A former holder can have written its document
    /// since the plan, or an earlier drop's can be there: that one ends at this place. Only a
    /// later drop stays. After a conflict the kit asks again.
    async fn end_fence(&self, fence: &Fence) -> Result<()> {
        let hub = self.hub.as_ref();
        let (key, end) = (fence.key(self.repo)?, fence.end());
        let Some(doc) = hub.doc_get(&key).await? else {
            hub.doc_create(&key, json!(end)).await?;
            return Ok(());
        };
        let Ok(known) = Fence::deserialize(&doc.value) else {
            let how = "a landing ended the fence";
            return unread::mend(hub, self.r.mended, &doc, Some(json!(end)), how).await;
        };
        if known.at() < end.at() {
            hub.doc_update(&key, json!(end), doc.revision).await?;
        }
        Ok(())
    }

    /// What stays, what landed and what is lost. `whole`: as much as reads. Else no ask and
    /// no attempt.
    async fn sort(
        &self,
        raw: &Value,
        read: &Readable,
        known: &BTreeMap<String, Known>,
        whole: bool,
    ) -> Result<Sorted> {
        let repo = self.repo;
        let mut parts = read.dropped.clone();
        let mut kept = self.beside(raw, &mut parts)?;
        let first = self.r.figures.attempts_counted;
        if raw["repo"] != repo {
            parts.push(format!("repo: it does not name {repo}"));
        }
        if raw["through"].as_u64()
            != Some(read.accepted.values().map(Accepted::seq).max().unwrap_or(0))
        {
            parts.push("through: it is not the last place of accepted".into());
        }
        let target = Queue::drop_target(raw, &read.asks);
        if let Err(e) = &target {
            parts.push(format!("dropping: {e:#}"));
        }
        let target = target.ok().flatten().map(|ask| ask.request);
        let untold = raw.get("untold");
        if untold.is_some_and(|id| target.as_ref().is_none_or(|target| id != target)) {
            parts.push("untold: no drop of it is pending".into());
        }
        // Where an earlier renewal wrote the drop, it does not show that of an operator.
        let proven = target.filter(|_| untold.is_none());

        // A saved refusal is a decision: from then on its ask only ends. Where the decision
        // does not read, the ask is lost.
        let refusal = raw.get("refusal").filter(|refusal| !refusal.is_null());
        let decided = refusal.and_then(|refusal| {
            let decided = Refusal::deserialize(refusal).ok()?;
            let ask = &decided.ask;
            let same =
                |a: &&LandAsk| (&a.request, a.pr, &a.head) == (&ask.request, ask.pr, &ask.head);
            let sound = schema::accepts("evt.lander.refused.v1", &decided.body)
                && decided.body["request"] == ask.request
                && read.asks.iter().any(|a| same(&a));
            sound.then_some(decided)
        });
        // An operator's drop is saved here in the same write as `dropping`.
        let (drops, asides) = self.drops(raw, &mut parts).await?;
        // It is of the same change too, as far as that is known.
        let recorded = |id: &str| {
            let k = known.get(id);
            let same = |ask: &LandAsk| {
                let head = |k: &Known, own: &LandAsk| k.latest || own.head == ask.head;
                let own = k.and_then(|k| Some((k, k.ask.as_ref()?)));
                own.is_none_or(|(k, own)| own.pr == ask.pr && head(k, own))
            };
            let mut asks = drops.iter().map(|drop| &drop.ask);
            asks.any(|ask| ask.request == id && same(ask))
        };
        let undecided = |id: &str| {
            let names = |refusal: &Value| {
                refusal["ask"]["request"] == id || refusal["body"]["request"] == id
            };
            decided.is_none() && refusal.is_some_and(names)
        };
        let is_decided = |id: &str| decided.as_ref().is_some_and(|d| d.ask.request == id);
        let stays = |a: &LandAsk| {
            let open = known.get(&a.request).is_some_and(|k| !k.refused);
            whole && open && !undecided(&a.request)
        };

        let attempt = &raw["attempt"];
        let shared = kept
            .train_gate
            .as_ref()
            .filter(|g| g.unit_train() || g.members.len() > 1);
        let pending = shared.is_some_and(|g| {
            g.members.iter().any(|m| {
                known
                    .get(&m.request)
                    .is_some_and(|k| k.own && !k.by_attempt)
                    || raw["dropping"]["request"] == m.request
            })
        });
        let none = raw.get("attempt").is_some_and(Value::is_null) && !known.values().any(|k| k.own);
        let over = !pending && (none || is_over(raw));
        let confirmed = if over {
            None
        } else {
            self.confirmed_train(attempt, known, &kept, &drops, &asides)
                .await?
        };
        // A prior receiver's confirmation can repair the queue so the
        // operator can set it aside again. It cannot authorize publication.
        let prior = confirmed.as_ref().filter(|c| c.primary != self.r.receiver);
        let candidate = match prior {
            Some(record) => Ok(record.clone()),
            None => self.attempt(attempt),
        };
        let record = candidate.and_then(|record| {
            // Do not salvage a singleton from a damaged train. Resolve
            // the entire fenced mark below before releasing any entry.
            record.check_train_gate(kept.train_gate.as_ref())?;
            ensure!(!pending || record.outstanding(), "train still active");
            // Even a structurally valid attempt can have lost its pointer
            // or changed a review. Retain it only if the decision agrees.
            ensure!(
                confirmed.as_ref().is_none_or(|c| c == &record),
                "different train set-aside"
            );
            let own = !record.outstanding()
                || record.over.is_some()
                || record.asks().all(|a| read.asks.contains(a) && stays(a));
            ensure!(whole && own, "its ask does not stay as it was");
            Ok(record)
        });
        ensure!(
            prior.is_none() || record.is_ok(),
            "cannot retain prior train set-aside"
        );
        if let Err(e) = &record
            && !none
        {
            parts.push(format!("attempt: {e:#}"));
        }
        let record = record.ok();
        let settled = record.is_some() || over;
        let landed = match settled {
            true => None,
            false => {
                self.landed_last(raw, known, confirmed.as_ref(), &asides, read, &kept)
                    .await?
            }
        };
        if let Some(gate) = shared
            && record.is_none()
            && landed
                .as_ref()
                .is_none_or(|l| l.settled.merge != gate.tip().merge || l.prefix.is_none())
        {
            self.check_unstated(gate, pending, &drops).await?;
        }
        let mut lines = vec![match Journal::restore(repo, raw) {
            Ok(_) => LEASE.into(),
            Err(e) => format!("{e:#}"),
        }];
        lines.extend(match (&record, &landed) {
            (Some(record), _) => Some(format!("the attempt {} stays as it was", record.nonce)),
            (None, Some(landed)) => Some(format!("the attempt landed as {}", landed.settled.merge)),
            _ if none => None,
            _ if is_over(raw) => Some("the attempt was over, and its record is dropped".into()),
            _ => Some("the attempt did not land, and its record is dropped".into()),
        });
        // One that is over only has its document left to write.
        let mut ended: Vec<_> = kept.fences.extract_if(.., |f| f.ended).collect();
        if let Some(landed) = &landed {
            kept.counted.add(&landed.nonce, Fate::Landed, first);
            let of = |f: &mut Fence| landed.members().any(|m| f.pr == m.ask.pr);
            ended.extend(kept.fences.extract_if(.., of));
            kept.ends.extend(landed.ended.clone());
        } else if !settled && let Some(nonce) = attempt["nonce"].as_str().filter(|n| hub::is_id(n))
        {
            kept.counted.add(nonce, Fate::Lost, first);
        }

        // Where a pending drop cannot be read, the operator may have dropped the attempt's
        // ask, and a dropped ask never comes back. Only where the drop is known does the
        // operator's record tell of it. Else the ask is refused (hgl-ai#5258).
        let no_drop = raw.get("dropping").is_some_and(Value::is_null);
        let active = record.as_ref().filter(|r| r.outstanding());
        let active = active.filter(|r| r.over.is_none()).map(|r| r.ask.clone());
        let is_active = |id: &str| active.as_ref().is_some_and(|a| a.request == id);
        let any_own = known.values().any(|k| k.own);
        let is_known_drop = |id: &str| proven.as_deref() == Some(id) || recorded(id);
        let may_be_dropped = |id: &str, k: &Known| {
            // Only the ask of an attempt can have a pending drop.
            let named = raw["dropping"]["request"] == id && (!any_own || is_known_drop(id));
            !no_drop && !is_active(id) && (named || record.is_none() && k.own)
        };
        let is_dropped = |id: &str, k: &Known| whole && may_be_dropped(id, k) && is_known_drop(id);
        // One that is decided ends by its own refusal, also where an override landed the head.
        let has_landed = |id: &str, k: &Known| {
            let ask = k.ask.as_ref().filter(|_| !is_decided(id));
            landed.as_ref().is_some_and(|landed| {
                ask.is_some_and(|a| {
                    landed
                        .members()
                        .any(|m| a.pr == m.ask.pr && a.head == m.ask.head)
                })
            })
        };
        let mut asks = Vec::new();
        for ask in &read.asks {
            let id = ask.request.as_str();
            let Some(k) = known.get(id) else { continue };
            if has_landed(id, k) || may_be_dropped(id, k) || !stays(ask) {
                continue;
            }
            // Its attempt is lost, also where its row does not show one under way.
            let tried = ask.under_way || k.own && !is_over(raw);
            if !tried || is_active(id) {
                asks.push(ask.clone());
                continue;
            }
            let own = &attempt["ask"];
            let at = own["revision"].as_u64().filter(|_| own["request"] == id);
            if let Ok(ask) = ask.clone().waits_again(at.unwrap_or(0)) {
                asks.push(ask);
            }
        }

        let (mut lost, mut untold) = (Vec::new(), Vec::new());
        let (mut gone, mut withdrawn) = (Vec::new(), Vec::new());
        let mut latest = Vec::new();
        let mut merges: Option<Merges> = None;
        for (id, k) in known {
            if asks.iter().any(|a| a.request == *id) {
                continue;
            }
            if k.refused {
                gone.push(id.as_str());
            } else if has_landed(id, k) {
                // The attempt's own line has it.
            } else if is_dropped(id, k) {
                withdrawn.push(id.as_str());
            } else if let Some(ask) = &k.ask {
                if !k.open {
                    if recorded(id) {
                        continue;
                    }
                    let known = match merges.take() {
                        Some(known) => known,
                        None => self.r.remotes.merges().await?,
                    };
                    let closed = self.is_closed(ask, read, &known).await?;
                    merges = Some(known);
                    if closed {
                        continue;
                    }
                }
                if k.latest {
                    latest.push(id.as_str());
                }
                lost.push(ask.clone());
            } else {
                untold.push(id.as_str());
            }
        }
        let told: Vec<_> = lost.iter().map(|a| a.request.as_str()).collect();
        lines.extend(listed("lost asks, each refused", &told));
        let what = "of these the head is not known, so the refusal has the newest one. An ask \
                    for an earlier head ended with the push. If none follows: push anew, or merge";
        lines.extend(listed(what, &latest));
        let what = "lost asks of no known pull request, so nobody is told: push anew, or merge";
        lines.extend(listed(what, &untold));
        lines.extend(listed(
            "left the queue, as the operator's drop waited",
            &withdrawn,
        ));
        lines.extend(listed("left the queue, as refused before", &gone));

        let accepted = match whole {
            true => read.accepted.clone(),
            false => BTreeMap::new(),
        };
        let dropping = active.clone().filter(|_| !no_drop);
        let untold = dropping.as_ref().map(|ask| ask.request.clone());
        kept.untold = untold.filter(|id| !is_known_drop(id));
        if refusal.is_some() {
            // The row can have another revision than the decision.
            kept.refusal = decided.as_ref().and_then(|decided| {
                let mut same = asks.iter().filter(|a| a.request == decided.ask.request);
                let ask = same.find(|a| !a.under_way)?.clone();
                let body = decided.body.clone();
                let aside = decided.aside.clone();
                Some(Refusal { ask, body, aside })
            });
            if kept.refusal.is_none() {
                parts.push("refusal: it does not read, or its ask left".into());
            }
        }
        kept.gates
            .retain(|gate| asks.iter().any(|ask| ask.request == gate.request));
        kept.train
            .retain(|member| asks.iter().any(|ask| ask.request == member.request));
        if landed.is_some() {
            kept.replace_gate(None);
        }
        kept.queue = Queue::of(repo, asks, accepted, dropping);
        kept.attempt = record;
        if !whole {
            parts.insert(
                0,
                "the queue: its rows do not fit together, so none stays".into(),
            );
        }
        Ok(Sorted {
            kept,
            landed,
            ended,
            lost,
            first: lines,
            parts,
        })
    }

    /// The saved attempt, if it passes today's checks as it is.
    fn attempt(&self, attempt: &Value) -> Result<Record> {
        let record = Record::deserialize(attempt)?;
        record.validate(self.repo)?;
        let same = serde_json::to_value(&record)? == *attempt;
        ensure!(same, "invalid journal shape");
        Ok(record)
    }

    /// The rows beside the queue and the attempt. What does not read is dropped.
    fn beside(&self, raw: &Value, dropped: &mut Vec<String>) -> Result<Kept> {
        let mut kept = Kept::empty(self.repo)?;
        // Each names a document later on.
        let sound = |f: &Fence| f.pr > 0 && f.task > 0 && crate::git::full_head(&f.head);
        kept.fences = newest_of_each(rows(raw, "fences", sound, dropped), dropped);
        kept.drops = rows(
            raw,
            "drops",
            |d: &Dropped| d.is_of(self.repo, &d.by) && d.is_whole(),
            dropped,
        );
        // Saved when only the last one was kept.
        if raw.get("drops").is_none()
            && let Some(last) = raw.get("dropped").filter(|last| !last.is_null())
        {
            match Dropped::deserialize(last) {
                Ok(last) if last.is_of(self.repo, &last.by) && last.is_whole() => {
                    kept.drops.push(last)
                }
                Ok(_) => dropped.push("dropped: it is not valid".into()),
                Err(e) => dropped.push(format!("dropped: {e}")),
            }
        }
        kept.ends = by_request(raw, "ends", dropped);
        kept.renewed = by_request(raw, "renewed", dropped);
        kept.counted = Counted::of(rows(raw, "counted", |_| true, dropped));
        // Without its row the gate is asked for again.
        let sound = |gate: &AskedOn| crate::git::full_head(&gate.main);
        kept.gates = last_of_each(rows(raw, "gates", sound, dropped), dropped);
        // Without its row a new head cannot stop a build that is not recorded yet.
        kept.sent = rows(raw, "sent", SentGate::is_sound, dropped);
        kept.ahead = part(raw, "compile_ahead")?.unwrap_or_default();
        kept.train = rows(
            raw,
            "train",
            |m: &Admission| hub::is_id(&m.request),
            dropped,
        );
        // A pinned gate can still own work even if one of its asks was lost.
        // Keep the whole decision until it is settled.
        (kept.train_gate, kept.train_jobs) = match train::ownership(raw) {
            Ok(pair) => pair,
            Err(e) => {
                dropped.push(format!("train_gate: {e:#}"));
                train::repair_ownership(raw)?
            }
        };
        // A gate owns its place in the roster, whichever copy it came from.
        kept.train_place = match part(raw, "train_place") {
            Ok(mark) => mark.unwrap_or(false) || kept.train_gate.is_some(),
            // It is only ever saved as set. A release of a place that is not there does no harm.
            Err(e) => {
                dropped.push(format!("train_place: {e:#}. It counts as set"));
                true
            }
        };
        match part::<crate::plan::Asked>(raw, "train_answers") {
            Ok(Some(mut replies)) => {
                let original = replies.len();
                let owner = kept
                    .train_gate
                    .as_ref()
                    .map(TrainGate::request)
                    .transpose()?;
                replies.retain(|id, (request, _)| {
                    kept.train_jobs.contains_key(id) && owner.as_ref() == Some(request)
                });
                if original != replies.len() {
                    dropped.push("train_answers: no matching request".into());
                }
                kept.train_answers = replies;
            }
            Ok(None) => {}
            Err(e) => dropped.push(format!("train_answers: {e:#}")),
        }
        kept.unstage = part(raw, "unstage")
            .unwrap_or_else(|e| {
                dropped.push(format!(
                    "unstage: {e:#}. Staged refs may remain on the mirror"
                ));
                None
            })
            .unwrap_or_default();
        kept.train_refusals = part(raw, "train_refusals")
            .unwrap_or_else(|e| {
                dropped.push(format!("train_refusals: {e:#}. The count begins anew"));
                None
            })
            .unwrap_or_default();
        kept.train_red = Red::saved(raw, &kept.train_jobs, &kept.ahead).unwrap_or_else(|e| {
            dropped.push(format!("train_red: {e:#}. The count begins anew"));
            None
        });
        kept.review_wait = part(raw, "review_wait")
            .unwrap_or_else(|e| {
                dropped.push(format!("review_wait: {e:#}"));
                None
            })
            .unwrap_or_default();
        kept.train_wait = part(raw, "train_wait").unwrap_or_else(|e| {
            dropped.push(format!("train_wait: {e:#}"));
            None
        });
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
            // The ID itself can be the damage, and then it can be of another request.
            let sent = read
                .accepted
                .get(id)
                .and_then(|sent| sent.asked(self.repo, id));
            k.open |= sent.is_none_or(|sent| row["pr"] == sent.pr || row["head"] == sent.head);
            k.own |= row["under_way"] == true;
        }
        let rows = raw["asks"].as_array();
        for (id, row) in named(&public["asks"]) {
            let k = all.entry(id.into()).or_default();
            k.own |= rows.is_none() && row["under_way"] == true;
        }
        // A row that does not read can be of any request that was accepted, whatever ID it
        // names.
        if rows.is_none_or(|rows| read.asks.len() < rows.len()) {
            let sent = raw["accepted"].as_object().into_iter().flatten();
            for (id, _) in sent.filter(|(id, row)| hub::is_id(id) && row["joined"].is_null()) {
                all.entry(id.clone()).or_default();
            }
        }
        // One whose refusal was not told is in no list any more. Its request says what is owed.
        let sent = |id: &str| read.accepted.contains_key(id);
        for id in untold(self.hub.as_ref(), self.repo, sent).await? {
            all.entry(id).or_insert_with(|| Known {
                owed_only: true,
                ..Known::default()
            });
        }
        let own = &raw["attempt"]["ask"];
        if !by_override(raw)
            && let Some(id) = own["request"].as_str().filter(|id| hub::is_id(id))
        {
            // The ask of an attempt that is over can be long gone. So can one that has no row,
            // where all rows read and another one is under way: that is of an earlier attempt.
            let other = |a: &LandAsk| a.under_way && a.request != id;
            let whole = rows.is_some_and(|rows| read.asks.len() == rows.len());
            let gone = is_over(raw) || whole && read.asks.iter().any(other);
            let k = match gone {
                true => all.get_mut(id),
                false => Some(all.entry(id.into()).or_default()),
            };
            if let Some(k) = k
                && !k.own
            {
                (k.own, k.by_attempt) = (true, true);
            }
        }
        for (id, k) in &mut all {
            k.ask = ask_of(self.repo, id, raw, public, read);
            let mut abouts = abouts(id, raw, public).into_iter();
            k.pr = abouts.find_map(|about| about["pr"].as_u64().filter(|pr| *pr > 0));
        }
        if all.values().any(|k| k.ask.is_none()) {
            self.find(&mut all, raw, public).await?;
        }
        for (id, k) in &mut all {
            let (hub, repo) = (self.hub.as_ref(), self.repo);
            let owed = find_owed(hub, repo, id).await?;
            let mark = mark_of(hub, repo, id).await?;
            let told = mark == Some(true) || told_refused(hub, id).await?;
            // The request as it was accepted says best what is owed.
            let sent = read.accepted.get(id);
            let sent = sent.and_then(|sent| sent.asked(repo, id));
            // Where a document cannot be read, nobody may have been told. Then it is owed anew,
            // if the target is known.
            let known = owed.unread.is_none() || sent.is_some() || k.ask.is_some();
            k.refused = told || !owed.docs.is_empty() || mark.is_some() && known;
            if !k.refused {
                continue;
            }
            let sure = sent.is_some();
            match sent.as_ref().or(k.ask.as_ref()) {
                // Also where only the mark is left: else nobody would tell its asker.
                Some(ask) if !told => owe(hub, repo, ask, sure).await?,
                _ => mark_lost(hub, repo, id, told).await?,
            }
        }
        Ok(all)
    }

    /// What the events say of the asks that no document tells the target of. Each status of
    /// an ask names it. Of one that has none, the pull request can still be known: then it is
    /// told at the head that Forge last named. The events are read to their end, as the asker
    /// can have read further than the lander's own copy. That reaches a coordinator that still
    /// waits: after a push it waits for the ask of an earlier head no more, and sends another.
    async fn find(
        &self,
        all: &mut BTreeMap<String, Known>,
        raw: &Value,
        public: &Value,
    ) -> Result<()> {
        let kinds = ["evt.lander.status".to_owned(), "evt.forge.pr".to_owned()];
        let mut heads = BTreeMap::<u64, BTreeMap<u64, Told>>::new();
        let tail = self.hub.events_tail().await?;
        let mut at = Place::new(hub::EVENTS, 0);
        loop {
            let step = self.hub.event_next(&kinds, &at, &tail).await?;
            let Some(place) = step.place().cloned() else {
                break;
            };
            at = place;
            let EventStep::Event(m) = step else { continue };
            if m.env.kind == "evt.forge.pr" {
                if let Some((pr, told)) = Told::of(&m, self.repo) {
                    heads.entry(pr).or_default().insert(m.place.seq, told);
                }
                continue;
            }
            let about = m.env.about.as_ref().map(|about| json!(about));
            let about = about.filter(|about| about["repo"] == self.repo);
            let id = m.body["request"].as_str().unwrap_or_default();
            if let Some(about) = about
                && let Some(k) = all.get_mut(id).filter(|k| k.ask.is_none())
            {
                k.ask = LandAsk::named(self.repo, id, &about);
            }
        }
        for (id, k) in all.iter_mut() {
            if k.ask.is_some() {
                continue;
            }
            let abouts = abouts(id, raw, public);
            let pr = abouts.iter().find_map(|about| about["pr"].as_u64());
            let Some(pr) = pr.filter(|pr| *pr > 0) else {
                continue;
            };
            let mut told = self.kept_heads(pr).await?;
            told.extend(heads.get(&pr).cloned().unwrap_or_default());
            let head = Told::newest(told.values());
            k.latest = true;
            let issue = abouts.iter().find_map(|about| about["issue"].as_u64());
            let about = json!({"pr": pr, "head": head, "issue": issue});
            k.ask = LandAsk::named(self.repo, id, &about);
        }
        Ok(())
    }

    /// What the lander's own copy of the events has of a pull request's head, each at its
    /// place: a newer push can have left EVT before an older one that was told late.
    async fn kept_heads(&self, pr: u64) -> Result<BTreeMap<u64, Told>> {
        let facts = {
            let mut history = self.r.history.lock().await;
            history.configure(self.r.figures);
            history.of_pull(self.repo, pr).await
        };
        let facts = match facts {
            Err(e) if !e.is::<HubError>() => {
                let why = redact(&format!("{e:#}"));
                tracing::warn!(repo = self.repo, pr, %why, "head not known");
                Vec::new()
            }
            facts => facts?,
        };
        let told = facts.iter().filter_map(|m| {
            let (of, told) = Told::of(m, self.repo)?;
            (of == pr).then_some((m.place.seq, told))
        });
        Ok(told.collect())
    }

    /// What operators dropped, and what each `set-aside` answered. A document that does not
    /// read shows no drop: it stays, and `unread` names it. Its answer counts all the same where
    /// the override is named, as that names the attempt and needs nothing of the ask. An old
    /// value which was kept beside such a document shows both in the same way.
    async fn drops(
        &self,
        raw: &Value,
        unread: &mut Vec<String>,
    ) -> Result<(Vec<Dropped>, Vec<Value>)> {
        // That an ask was dropped also counts where the answer to it does not read.
        let known = |value: &Value, by: &str| Dropped::known(value, self.repo, by);
        let rows = drop_rows(raw);
        let mut drops: Vec<_> = rows.iter().filter_map(|(by, row)| known(row, by)).collect();
        let mut asides: Vec<_> = rows.iter().map(|(_, row)| row["aside"].clone()).collect();
        let under = format!("doc.lander.dropped.{}.", queue::token(self.repo)?);
        for key in self.hub.doc_keys(&under).await? {
            let by = key.strip_prefix(&under).unwrap_or_default();
            let mut shows = "no drop".to_owned();
            let read = match self.hub.doc_get(&key).await {
                Ok(None) => continue,
                Ok(Some(doc)) => {
                    // Only the override that the key names can have written it.
                    let own = hub::is_id(by) && doc.value["by"] == by;
                    asides.extend(own.then(|| doc.value["aside"].clone()));
                    if let Some(drop) = known(&doc.value, by) {
                        let ask = &drop.ask.request;
                        shows = format!("that {ask} was dropped, and not the whole answer");
                        drops.push(drop);
                    }
                    Dropped::read(&doc.value, self.repo, by)
                }
                Err(HubError::Invalid(why)) => Err(why),
                Err(e) => return Err(e.into()),
            };
            if let Err(why) = read {
                let why = redact(&why);
                tracing::warn!(repo = self.repo, document = key, %why, "saved drop not read");
                unread.push(format!("{key}, which shows {shows}: {why}"));
            }
        }
        let under = format!("{}dropped.{}.", unread::KEPT, queue::token(self.repo)?);
        for key in self.hub.doc_keys(&under).await? {
            let name = key.strip_prefix(&under).unwrap_or_default();
            let by = name.split_once('.').map_or("", |(by, _)| by);
            let why = match self.hub.doc_get(&key).await {
                Ok(None) => continue,
                Ok(Some(doc)) => {
                    // The name shows that the value is still the one that was kept.
                    let of = Dropped::key(self.repo, by);
                    if of.is_ok_and(|of| unread::is_kept(&key, &of, &doc.value)) {
                        let own = doc.value["by"] == by;
                        asides.extend(own.then(|| doc.value["aside"].clone()));
                        drops.extend(known(&doc.value, by));
                        continue;
                    }
                    "its name is not that of its value".to_owned()
                }
                Err(HubError::Invalid(why)) => redact(&why),
                Err(e) => return Err(e.into()),
            };
            tracing::warn!(repo = self.repo, document = key, %why, "old copy not read");
            unread.push(format!(
                "{key}, an old copy which shows no drop and no decision: {why}"
            ));
        }
        Ok((drops, asides))
    }

    /// Whether an ask that the old queue does not show as open had ended before: by a newer
    /// ask or a landing that its asker has heard of. That `main` holds its head does not say
    /// so. A refusal and a drop are looked for before.
    async fn is_closed(&self, ask: &LandAsk, read: &Readable, merges: &Merges) -> Result<bool> {
        let place = read.accepted.get(&ask.request).map(Accepted::seq);
        let newer = |a: &Accepted| {
            a.opened() && a.pr() == Some(ask.pr) && place.is_some_and(|place| a.seq() > place)
        };
        let other = |a: &LandAsk| a.pr == ask.pr && a.request != ask.request;
        if read.asks.iter().any(other) || read.accepted.values().any(newer) {
            return Ok(true);
        }
        // The same head can be asked for again after its landing. Both times are of whole
        // seconds, so within one it is not known which came first, nor where the time of the
        // ask is lost. A refusal too many does less harm than one too few.
        if ask.asked_at == Time::UNIX_EPOCH {
            return Ok(false);
        }
        for merge in merges.get(&ask.head).into_iter().flatten() {
            let landed = self.hub.fetch(&landed_id(self.repo, ask.pr, merge)).await?;
            let landed = landed.filter(|m| m.place.stream == hub::EVENTS);
            if landed.is_some_and(|m| m.env.time.timestamp() > ask.asked_at.timestamp()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The request of the override that made this landing. The verified mark names it
    /// (hgl-ai#5283). That of an older lander does not: then it is what the attempt names, if
    /// the kit saved a claim of it. Nothing else says whose push it was.
    async fn override_of(
        &self,
        attempt: &Value,
        land: &Land,
        nonce: &str,
        ends: &BTreeMap<String, Ended>,
    ) -> Result<Option<String>> {
        if land.by != By::Override {
            return Ok(None);
        }
        let Some(named) = nonce_request(nonce) else {
            let Some(id) = attempt["ask"]["request"].as_str() else {
                return Ok(None);
            };
            let claim = self.claim_of(id, land).await?;
            return Ok(claim.map(|_| id.to_owned()));
        };
        let claims = self.hub.doc_keys(CLAIM).await?;
        let mut ids = claims.iter().filter_map(|key| key.strip_prefix(CLAIM));
        let Some(id) = ids.find(|id| request_digest(id) == named) else {
            return Ok(None);
        };
        let owed = self.is_unanswered(id, land, ends).await?;
        Ok(owed.then(|| id.to_owned()))
    }

    /// The claim of this request, if it is of a `merge` of the head that landed. The kit goes
    /// on with none that does not read or that names another request.
    async fn claim_of(&self, id: &str, land: &Land) -> Result<Option<Claim>> {
        if !hub::is_id(id) {
            return Ok(None);
        }
        let doc = match self.hub.doc_get(&format!("{CLAIM}{id}")).await {
            Err(HubError::Invalid(_)) => None,
            doc => doc?,
        };
        let read = doc.and_then(|doc| Claim::deserialize(&doc.value).ok());
        Ok(read.filter(|claim| {
            let item = &claim.body["item"];
            claim.request == id
                && claim.env["id"] == id
                && claim.body["way"] == "merge"
                && item["repo"] == self.repo
                && item["pr"] == land.pr
                && item["head"] == land.head
        }))
    }

    /// Whether this override is of the head that landed and still has no answer. Where its
    /// record does not read, the kit can give it none.
    async fn is_unanswered(
        &self,
        id: &str,
        land: &Land,
        ends: &BTreeMap<String, Ended>,
    ) -> Result<bool> {
        let claim = self.claim_of(id, land).await?;
        let open = claim.is_some_and(|claim| claim.refusal.is_none() && !claim.published);
        if !open || ends.contains_key(id) {
            return Ok(false);
        }
        match self.hub.doc_get(&format!("doc.lander.override.{id}")).await {
            Err(HubError::Invalid(_)) => Ok(false),
            record => Ok(record?.is_none()),
        }
    }

    /// Reconstruct one decision from the verified mark or set-aside. The entire plan is
    /// saved before the first missing event can be published.
    async fn landed_train(
        &self,
        attempt: &Value,
        known: &BTreeMap<String, Known>,
        asides: &[Value],
        read: &Readable,
        gate: Option<&TrainGate>,
        (primary, train): (&str, &attempt::Train),
    ) -> Result<Option<Landed>> {
        let (repo, r) = (self.repo, self.r);
        train.check_repo(repo)?;
        let tip = &train.land.tip;
        let exact = attempt["nonce"] == train.nonce || attempt["staged"]["merge"] == *tip;
        let missed = asides.iter().any(|a| {
            a["attempt"] == train.nonce
                && a["merge"].as_str().is_none_or(|m| m == tip)
                && (a["outcome"] == Said::Missed.word()
                    || a["outcome"].is_null() && a["state"] == json!(State::Missed))
        });
        if missed {
            return Ok(None);
        }
        // What is left names another attempt than this train's.
        let other = !exact
            && (attempt["nonce"].as_str().is_some_and(hub::is_id)
                || attempt["staged"]["merge"]
                    .as_str()
                    .is_some_and(crate::git::full_head)
                || known.values().filter(|k| k.own).any(|k| {
                    k.ask.as_ref().is_some_and(|a| {
                        !train
                            .land
                            .members
                            .iter()
                            .any(|m| a.pr == m.pr && a.head == m.head)
                    })
                }));
        let pin = gate.filter(|gate| gate.matches_mark(train));
        let active = pin.and_then(|p| p.members.last()).is_some_and(|last| {
            known.get(&last.request).is_some_and(|k| {
                k.own
                    && k.ask
                        .as_ref()
                        .is_some_and(|a| a.pr == last.staged.pr && a.head == last.staged.head)
            })
        });
        // Losing a queue row does not invalidate the saved judgements.
        // Use them only for the exact accepted mark, including its evidence.
        let saved = self.attempt(attempt).ok().filter(|record| {
            record.outstanding() && record.train.as_ref().is_some_and(|t| &t.attempt == train)
        });
        let events = saved.as_ref().map(Record::events).transpose()?;
        let mut prior = Vec::new();
        for m in &train.land.members {
            prior.push(self.hub.fetch(&landed_id(repo, m.pr, &m.merge)).await?);
        }
        // Such a train states nothing more and retires no ask. Only its
        // receipt can be owed, and only the whole set of events proves that.
        if other
            && (prior.iter().any(Option::is_none)
                || train::is_published(self.hub.as_ref(), repo, train).await?)
        {
            return Ok(None);
        }
        // An already published suffix proves the original entry even
        // after the queue and decision have gone. Check the whole suffix
        // against the mark below before carrying out any part of the plan.
        let published = prior
            .iter()
            .enumerate()
            .find_map(|(i, m)| m.as_ref()?.body.get("train_remaining").map(|v| (i, v)));
        let legacy = train.v == 2
            && prior
                .first()
                .and_then(Option::as_ref)
                .is_some_and(|m| m.body.get("train_remaining").is_none());
        let remaining = saved
            .as_ref()
            .and_then(|r| r.train.as_ref())
            .map_or(!legacy, |s| s.remaining);
        let mut entries = Vec::new();
        for (i, member) in train.land.members.iter().enumerate() {
            let row = published
                .filter(|(start, _)| i > *start)
                .map(|(start, suffix)| &suffix["members"][i - start - 1]);
            if let Some(record) = &saved {
                let ask = record.asks().nth(i).context("missing saved member")?;
                // Finish compacts the first acceptance and releases the
                // gate. The verified set-aside also binds every request.
                let pinned = pin.map(|p| p.members[i].request.as_str()).or_else(|| {
                    record.train.as_ref()?.aside.as_ref()?;
                    Some(ask.request.as_str())
                });
                entries.push(saved_entry(ask, member, pinned, row, read)?);
                continue;
            }
            let pr = member.pr;
            let mut ask = mark_ask(repo, member)?;
            let mut request = None;
            if let Some(row) = row {
                ask.issue = row["issue"].as_u64();
                request = row["request"].as_str().map(str::to_owned);
            } else if let Some(event) = &prior[i] {
                ask.issue = event.env.about.as_ref().and_then(|a| a.issue);
            } else if member.issue.is_none() {
                // Never take the current queue's task or request. Even the
                // same head may have returned in another task lifetime.
                let bound = train.visit_bound()?;
                r.history.lock().await.configure(r.figures);
                let facts =
                    history::train_pulls(self.hub.as_ref(), r.history, repo, pr, bound).await?;
                let heads: Vec<_> = facts
                    .iter()
                    .filter_map(|m| Told::of(m, repo))
                    .filter_map(|(n, told)| (n == pr).then_some(told))
                    .collect();
                let (head, pull) = Told::visit(&heads);
                ensure!(
                    head == Some(member.head.as_str()),
                    "unproved head for train member #{pr}"
                );
                let task = pull
                    .visit_task()
                    .with_context(|| format!("unproved task for train member #{pr}"))?;
                ask.issue = (task != pr).then_some(task);
            }
            ensure!(
                member
                    .issue
                    .is_none_or(|task| ask.issue == (task != pr).then_some(task)),
                "different task for train member #{pr}"
            );
            entries.push((ask, request));
        }

        let mut prefix = Vec::new();
        let mut paths: Vec<(u64, BTreeSet<String>)> = Vec::new();
        let mut pairs = Vec::new();
        for (i, (base, member)) in train.steps().enumerate() {
            let (pr, merge) = (member.pr, &member.merge);
            let id = landed_id(repo, pr, merge);
            let ask = &entries[i].0;
            // Both callers verified every clean merge. Deployment follows just
            // the first-parent change. Overlap also includes the branch paths.
            let ws = &r.remotes.ws;
            let changed = carry::files(ws, base, merge, false).await?;
            let deployed = landed::changed(train, &changed)?;
            let ungated = if train.needs_gate() {
                None
            } else {
                Some(landed::deployable(ws, merge, &changed).await?)
            };
            let (_, mut files) = carry::comparison(ws, base, &member.head).await?;
            files.extend(changed);
            pairs.extend(
                paths
                    .iter()
                    .filter(|(_, earlier)| !earlier.is_disjoint(&files))
                    .map(|(earlier, _)| [*earlier, pr]),
            );
            paths.push((pr, files));

            let moved = json!({"previous_main":base,"merge_commit":merge,"resulting_main":tip});
            let mut body = if let Some(events) = &events {
                events[i].body.clone()
            } else if let Some(m) = &prior[i] {
                m.body.clone()
            } else {
                let units = match (&deployed, &ungated) {
                    (Some(units), _) => json!(units),
                    (None, Some(names)) => json!(landed::ungated(ws, merge, pr, names).await?),
                    (None, None) if merge == tip => {
                        json!(follow::touched(ws, r.file, repo, (&train.land.base, tip)).await?)
                    }
                    (None, None) => json!([]),
                };
                json!({"merge":moved,"units":units,"mark":"rules"})
            };
            restore_judgement(member, &mut body, events.is_some() || prior[i].is_some())?;
            if let Some(names) = &ungated {
                let units: Vec<GateUnit> = serde_json::from_value(body["units"].clone())?;
                landed::check_deployment(pr, names, &units)?;
            }
            if let Some(units) = deployed {
                ensure!(
                    body["units"] == json!(units),
                    "conflicting train units {id}"
                );
            }
            body.as_object_mut()
                .context("invalid train event")?
                .remove("train_remaining");
            if remaining && merge != tip {
                let later = entries[i + 1..]
                    .iter()
                    .map(|(a, request)| (a.issue, request.as_deref()));
                body["train_remaining"] = landed::remaining(train, i, later)?;
            }
            ensure!(
                body["merge"] == moved
                    && body["mark"] == "rules"
                    && schema::accepts("evt.lander.landed.v1", &body),
                "invalid train event {id}"
            );
            let event = if let Some(m) = &prior[i] {
                ensure!(
                    m.place.stream == hub::EVENTS
                        && m.env.sender == "lander"
                        && m.env.kind == "evt.lander.landed"
                        && m.env.v == 1
                        && m.env.about == Some(ask.about())
                        && m.body == body,
                    "conflicting train event {id}"
                );
                None
            } else {
                Some(body)
            };
            prefix.push(Settled {
                ask: ask.clone(),
                merge: merge.clone(),
                event,
            });
        }
        if other || !exact && !active && prefix.iter().all(|m| m.event.is_none()) {
            // It is not certain whose ask is under way, so none is retired. But
            // each member's event was checked above. The lander can have stopped
            // before the receipt, without which a late report of Forge finds no
            // landing once an event has expired (hgl-ai#6540).
            train::archive_published(self.hub.as_ref(), repo, train, &pairs).await?;
            return Ok(None);
        }
        ensure!(primary == r.receiver, "train mark is from another receiver");
        ensure!(
            gate.is_none() || pin.is_some(),
            "another gate owns the train work"
        );
        if let Some(pin) = pin {
            ensure!(
                pin.overlaps() == pairs,
                "train overlap evidence differs from the gate"
            );
        }
        train::archive_overlaps(self.hub.as_ref(), repo, train, &pairs).await?;
        let settled = prefix.pop().context("empty train")?;
        Ok(Some(Landed {
            prefix: Some(prefix),
            settled,
            nonce: train.nonce.clone(),
            ended: None,
        }))
    }

    /// The last landing on the forge, if it is the lost attempt's: one that what is left of
    /// the attempt names, or that is not stated where nothing names another. An older one can
    /// be unstated for good, as after a `set-aside` as missed (hgl-ai#5258).
    async fn landed_last(
        &self,
        raw: &Value,
        known: &BTreeMap<String, Known>,
        confirmed: Option<&Record>,
        asides: &[Value],
        read: &Readable,
        kept: &Kept,
    ) -> Result<Option<Landed>> {
        let r = self.r;
        let gate = kept.train_gate.as_ref();
        // A replacement can hold only its new fence or have inherited the
        // old primary's marks. Neither supersedes the operator's decision.
        let attempt = &raw["attempt"];
        if let Some(record) = confirmed {
            record
                .verify_landed(r.remotes, kept, self.hub.as_ref())
                .await?;
            let saved = record.train.as_ref().context("missing train set-aside")?;
            return self
                .landed_train(
                    &json!(record),
                    known,
                    asides,
                    read,
                    gate,
                    (&record.primary, &saved.attempt),
                )
                .await;
        }
        let Some((made, merge)) = r.remotes.last_landing().await? else {
            return Ok(None);
        };
        let made = match made {
            attempt::Mark::Single(made) => made,
            attempt::Mark::Train(train) => {
                return self
                    .landed_train(
                        attempt,
                        known,
                        asides,
                        read,
                        gate,
                        (&train.receiver, &train),
                    )
                    .await;
            }
        };
        let Some(land) = made.land else {
            return Ok(None);
        };
        // An operator set it aside as missed, or it was known to have missed: its landing is not
        // to be stated. An outcome that does not read says neither. Nor does an answer that
        // names another merge.
        let missed = |aside: &Value| {
            let named = aside["merge"].as_str();
            let named = named.filter(|named| crate::git::full_head(named));
            aside["attempt"] == made.nonce
                && named.is_none_or(|named| named == merge)
                && (aside["outcome"] == Said::Missed.word()
                    || aside["outcome"].is_null() && aside["state"] == json!(State::Missed))
        };
        if asides.iter().any(missed) {
            return Ok(None);
        }
        let repo = self.repo;
        ensure!(land.is_of(repo), "wrong landing repository");
        let id = landed_id(repo, land.pr, &merge);
        let event = self.hub.fetch(&id).await?;
        let event = event.filter(|m| m.place.stream == hub::EVENTS);
        let stated = event.is_some();
        let attempt = &raw["attempt"];
        let named = attempt["ask"]["pr"] == land.pr && attempt["ask"]["head"] == land.head;
        let of_land = |a: &&LandAsk| a.pr == land.pr && a.head == land.head;
        // Any one part of the attempt can be the damaged one.
        let staged = &attempt["staged"];
        let certain = attempt["nonce"] == made.nonce || staged["merge"] == merge;
        let owned = || known.values().filter(|k| k.own);
        // Whether what is left names another attempt than the one that landed.
        // Each part counts alone, as the others can be the damaged ones.
        let other_pr = |pr: Option<u64>| pr.is_some_and(|pr| pr > 0 && pr != land.pr);
        let other_commit = |commit: &Value, landed: &str| {
            let commit = commit.as_str().filter(|c| crate::git::full_head(c));
            commit.is_some_and(|commit| commit != landed)
        };
        let other = attempt["nonce"].as_str().is_some_and(hub::is_id)
            || other_pr(attempt["ask"]["pr"].as_u64())
            || other_pr(staged["pr"].as_u64())
            || other_commit(&attempt["ask"]["head"], &land.head)
            || other_commit(&staged["head"], &land.head)
            || other_commit(&staged["main"], &land.base)
            || other_commit(&staged["merge"], &merge)
            || owned().any(|k| match &k.ask {
                // A head that is a guess names none.
                Some(ask) => !of_land(&ask) && (ask.pr != land.pr || !k.latest),
                None => other_pr(k.pr),
            });
        // Either pair can be left of an earlier attempt, so it counts only where nothing names
        // another one.
        let paired = staged["pr"] == land.pr && staged["head"] == land.head;
        let same = certain || (named || paired) && !other;
        // So does an ask that only the attempt itself names as its own.
        let mut of_own = owned().filter(|k| k.ask.as_ref().is_some_and(|a| of_land(&a)));
        let own = of_own.any(|k| !k.by_attempt || !other);
        // It can be stated and its override still have no answer. The event says for certain
        // whose merge it is, whatever is left of the attempt.
        let forced = event.as_ref().map(|m| &m.body["override"]);
        let by_event = forced.and_then(|forced| forced["request"].as_str());
        let owed = match by_event {
            Some(id) if land.by == By::Override && (same || !other) => {
                let owed = self.is_unanswered(id, &land, &kept.ends).await?;
                owed.then(|| id.to_owned())
            }
            _ => None,
        };
        if !same && !own && owed.is_none() && (stated || other) {
            return Ok(None);
        }
        // The attempt's own ask says best what landed: another can name the same head with
        // another issue.
        let others = known.values().filter(|k| !k.own && !k.owed_only);
        let mut asks = owned().chain(others).filter_map(|k| k.ask.as_ref());
        let ask = match asks.find(of_land).cloned() {
            Some(ask) => Some(ask),
            None if named => LandAsk::named(repo, &id, &attempt["ask"]),
            None => {
                let issue = attempt["ask"]["issue"].as_u64().filter(|_| same);
                let about = json!({"pr":land.pr,"head":land.head,"issue":issue});
                LandAsk::named(repo, &id, &about)
            }
        };
        let mut ask = ask.context("the mark names no change")?;
        let marked = take_marked_task(&land, &mut ask, event.as_ref())?;
        if !marked && !stated {
            // The event is for good. So it has the task that Forge names now, and what was
            // saved only where that is not known.
            r.history.lock().await.configure(r.figures);
            let task = history::task_now(self.hub.as_ref(), r.history, repo, land.pr);
            match task.await {
                Err(e) if !e.is::<HubError>() && !e.is::<Remade>() => {
                    let why = redact(&format!("{e:#}"));
                    tracing::warn!(repo, pr = land.pr, %why, "task not known");
                }
                task => {
                    if let Some(task) = task? {
                        ask.issue = Some(task).filter(|task| *task != land.pr);
                    }
                }
            }
        }
        // What an override saved, where the attempt that it is in is this one. An attempt of
        // which nothing reads names no other.
        let request = match owed {
            Some(id) => Some(id),
            None if by_event.is_none() && (same || !stated && !other) => {
                self.override_of(attempt, &land, &made.nonce, &kept.ends)
                    .await?
            }
            None => None,
        };
        let over = request.as_ref();
        let over = over.and_then(|_| Over::deserialize(&attempt["over"]).ok());
        let ended = request.clone().map(|request| {
            let unmet = over.as_ref().map(|over| over.unmet.clone());
            let unmet = unmet.or_else(|| forced?["unmet"].as_array().cloned());
            let merged = Merged {
                merge: merge.clone(),
                previous_main: land.base.clone(),
                unmet: unmet.unwrap_or_default(),
            };
            (request, Ended::Landed(merged))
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
                let by_override = request.zip(over).map(|(request, over)| {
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
                let body = by_override.filter(valid).unwrap_or(body);
                ensure!(valid(&body), "invalid landed event");
                Some(body)
            }
        };
        let settled = Settled { ask, merge, event };
        Ok(Some(Landed {
            prefix: None,
            settled,
            nonce: made.nonce,
            ended,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_acceptance_leaves_only_the_proved_request_in_the_suffix() -> Result<()> {
        let train = attempt::Train::read(fixture!(
            "lander/landing-attempt.v5.examples/ok/train-tested-waiver"
        ))?;
        let member = &train.land.members[1];
        let mut original = mark_ask("demo", member)?;
        original.request = "land-14".into();
        let read = Readable::default();
        let entry = |row| saved_entry(&original, member, None, row, &read);
        let (ask, id) = entry(None)?;
        assert_eq!(ask.about(), original.about());
        assert_eq!(id, None);
        let suffix = json!({"request":"land-14"});
        let conflict = json!({"request":"another"});
        assert_eq!(entry(Some(&suffix))?.1.as_deref(), Some("land-14"));
        assert!(entry(Some(&conflict)).is_err());
        Ok(())
    }

    #[test]
    fn a_scoped_single_keeps_the_task_of_its_mark_beside_any_event() -> Result<()> {
        let mark = fixture!("lander/landing-attempt.v6.examples/ok/rules");
        let made = Attempt::of_message(&format!("lander mark\n\n{mark}\n"))?;
        let mut land = made.land.unwrap();
        let head = land.head.clone();
        let event = |about: Value| {
            let mut event = fixture!("lander/evt.lander.landed.v1.examples/ok/by-rules");
            event["env"]["about"] = about;
            Message::decode(&serde_json::to_vec(&event)?, Place::new("EVT", 1))
                .map_err(anyhow::Error::msg)
        };
        let seven = event(json!({"repo":"demo","pr":12,"issue":7,"head":head}))?;
        let own = event(json!({"repo":"demo","pr":12,"head":head}))?;
        let mut bare = event(json!({"repo":"demo"}))?;
        bare.env.about = None;
        let others = [
            event(json!({"repo":"demo","pr":12,"issue":99,"head":head}))?,
            event(json!({"repo":"demo","pr":99,"head":head}))?,
            event(json!({"repo":"other","pr":12,"head":head}))?,
            event(json!({"repo":"demo","pr":12,"head":"7".repeat(40)}))?,
            bare,
        ];
        // An ask for the same head that survived under another issue.
        let about = json!({"pr":12,"head":head,"issue":99});
        let left = LandAsk::named("demo", "land-12", &about).unwrap();
        let take = |land: &Land, event: Option<&Message>| {
            let mut ask = left.clone();
            take_marked_task(land, &mut ask, event).map(|marked| (marked, ask.issue))
        };
        assert_eq!(take(&land, None)?, (true, Some(7)));
        assert_eq!(take(&land, Some(&seven))?, (true, Some(7)));
        assert!(take(&land, Some(&own)).is_err());
        for other in &others {
            assert!(take(&land, Some(other)).is_err(), "{other:?}");
        }
        // The pull request was its own task.
        land.issue = Some(12);
        assert_eq!(take(&land, None)?, (true, None));
        assert_eq!(take(&land, Some(&own))?, (true, None));
        assert!(take(&land, Some(&seven)).is_err());
        for other in &others {
            assert!(take(&land, Some(other)).is_err(), "{other:?}");
        }
        // A mark of before says nothing.
        land.issue = None;
        assert_eq!(take(&land, Some(&others[0]))?, (false, Some(99)));
        Ok(())
    }

    #[test]
    fn a_flow_mark_can_name_the_pr_itself_despite_linked_issues() -> Result<()> {
        let mut mark = fixture!("lander/landing-attempt.v5.examples/ok/units-gate");
        mark["land"]["members"][0]["issue"] = json!(12);
        let train = attempt::Train::read(mark)?;
        let member = &train.land.members[0];
        assert_eq!(member.issues, [7]);
        let ask = mark_ask("demo", member)?;
        assert_eq!(ask.task(), 12);
        assert_eq!(ask.about().issue, None);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_from_a_flow_mark_replays_each_task_and_waiver_once() -> Result<()> {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("lander");
        let mut train = attempt::Train::read(serde_json::from_str(include_str!(
            "../../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
        ))?)?;
        let evt = hub.stream_state("evt.forge.pr").await?;
        for b in &mut train.land.evidence.hub {
            if b.stream == "EVT" {
                b.created = evt.created;
                b.after = evt.last;
            }
        }
        let mut entries = Vec::new();
        for (i, (base, member)) in train.steps().enumerate() {
            let ask = mark_ask("demo", member)?;
            let mut body = json!({"units":[],"mark":"rules","merge":{"previous_main":base,
                "merge_commit":member.merge,"resulting_main":train.land.tip}});
            if i == 0 {
                body["train_remaining"] =
                    landed::remaining(&train, i, [(Some(13), None)].into_iter())?;
            }
            restore_judgement(member, &mut body, false)?;
            entries.push(Settled {
                ask,
                merge: member.merge.clone(),
                event: Some(body),
            });
        }
        let plan = Plan {
            queue: "q".into(),
            landed: entries.pop(),
            prefix: Some(entries),
            lost: vec![],
            fences: BTreeMap::new(),
            ended: vec![],
            listed: vec![],
        };
        let saved = json!(plan);
        for _ in 0..2 {
            let replay: Plan = serde_json::from_value(saved.clone())?;
            replay.publish(&hub, "demo").await?;
        }
        assert_eq!(memory.stored().len(), 2);
        for (m, task) in train.land.members.iter().zip([7, 13]) {
            let id = landed_id("demo", m.pr, &m.merge);
            let sent = hub.fetch(&id).await?.unwrap();
            assert_eq!(sent.env.about.as_ref().unwrap().issue, Some(task));
            let mut body = sent.body.clone();
            restore_judgement(m, &mut body, true)?;
            let exceptions = body["judged"]["exceptions"].as_array_mut().unwrap();
            let waiver = exceptions.pop().unwrap();
            assert_eq!(waiver["proof"], "tested");
            assert_eq!(waiver["by"], "operator");
            assert_eq!(waiver["until"], "20261230T120000Z");
            assert_eq!(
                waiver["reason"],
                "Gate service is unavailable during restoration"
            );
            assert!(restore_judgement(m, &mut body, true).is_err());
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_keeps_a_train_of_one_through_publication_and_retry() -> Result<()> {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("lander");
        let train = attempt::Train::read(serde_json::from_str(include_str!(
            "../../../../contracts/lander/landing-attempt.v4.examples/ok/one-member.json"
        ))?)?;
        let member = &train.land.members[0];
        let ask = LandAsk::named("demo", "ask-12", &json!(member)).unwrap();
        let units = landed::changed(&train, &["units/alpha/lib.rs".into()].into())?;
        let merge = &member.merge;
        let event = json!({"units":units, "mark":"rules", "merge":{
            "previous_main":train.land.base, "merge_commit":merge, "resulting_main":merge
        }});
        let mut raw = json!({"queue":"q", "lost":[], "fences":{}, "listed":[],
            "landed":{"ask":ask,"merge":merge,"event":event}});
        let old: Plan = serde_json::from_value(raw.clone())?;
        assert!(old.prefix.is_none());
        assert_eq!(json!(old), raw);
        raw["prefix"] = json!([]);
        let plan: Plan = serde_json::from_value(raw.clone())?;
        assert_eq!(json!(plan), raw);
        let key = train::publication_key("demo", merge)?;
        for _ in 0..2 {
            plan.publish(&hub, "demo").await?;
            let doc = hub.doc_get(&key).await?.unwrap();
            assert_eq!(
                doc.value["members"],
                json!([{"pr":12,"head":member.head,"merge":merge}])
            );
        }
        assert_eq!(memory.stored().len(), 1);
        raw["landed"]["event"]["units"] = json!([]);
        let conflict: Plan = serde_json::from_value(raw)?;
        assert!(conflict.publish(&hub, "demo").await.is_err());
        Ok(())
    }

    #[test]
    fn a_drop_cannot_replace_a_confirmed_decision_with_less_or_another() {
        let ask = LandAsk::named("demo", "ask", &json!({"pr":34,"head":"a".repeat(40)})).unwrap();
        let mut row = Dropped {
            by: "aside".into(),
            ask,
            aside: Some(json!({"attempt":"train","outcome":"landed"})),
            confirmed: Some(json!({"mark":"first"})),
        };
        let archived = json!(row);
        row.confirmed = None;
        assert!(matches!(row.beside(&archived, "demo"), Beside::Enough));
        let answer_only = row.clone();
        row.confirmed = Some(json!({"mark":"second"}));
        assert!(matches!(row.beside(&archived, "demo"), Beside::Other));
        for aside in [None, Some(json!({"attempt":"train"}))] {
            row.aside = aside;
            assert!(matches!(
                row.beside(&json!(answer_only), "demo"),
                Beside::Other
            ));
            assert!(matches!(
                answer_only.beside(&json!(row), "demo"),
                Beside::Other
            ));
        }
    }

    #[test]
    fn the_newest_fence_of_each_head_stays() {
        let row = |head: &str, after, over, ended| Fence {
            pr: 34,
            task: 12,
            head: head.into(),
            after,
            made: None,
            over,
            ended,
        };
        let newer = row("a", 5, 9, false);
        let other = row("b", 1, 0, false);
        let rows = vec![
            row("a", 5, 2, true),
            newer.clone(),
            other.clone(),
            row("a", 5, 2, false),
        ];
        let mut dropped = Vec::new();
        assert_eq!(newest_of_each(rows, &mut dropped), [newer, other]);
        let line = "fences 34 12 a: a newer row is of the same head";
        assert_eq!(dropped, [line, line]);
    }

    #[test]
    fn what_was_set_aside_keeps_to_the_bounds_of_the_record() {
        let defaults = Figures::default();
        let (max_bytes, line_chars) = (
            defaults.renew_listed_bytes,
            defaults.renew_listed_line_chars,
        );
        let ids: Vec<String> = (0..9).map(|n| format!("{n}{}", "i".repeat(99))).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let lines = listed("lost asks", &ids);
        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|line| line.len() <= ENTRY), "{lines:?}");
        assert!(ids.iter().all(|id| lines.iter().any(|l| l.contains(id))));
        let parts = vec!["\u{e9}".repeat(2 * ENTRY); 2 * ENTRIES];
        let all = inventory(lines.clone(), parts.clone(), max_bytes, line_chars);
        assert_eq!(all.len(), 5 + parts.len());
        assert_eq!(all[5..], parts);
        let shown = bounded(&all);
        assert_eq!(shown[..5], lines);
        assert_eq!(shown.len(), ENTRIES);
        assert!(shown.iter().all(|line| line.chars().count() <= ENTRY));
        let more = all.len() - (ENTRIES - 1);
        let last = format!("{more} more lines, and {} cut here", ENTRIES - 1 - 5);
        assert!(shown[ENTRIES - 1].starts_with(&last), "{shown:?}");
        // One long line hides none.
        let one = bounded(&["y".repeat(ENTRY + 1)]);
        assert_eq!(one[0], "y".repeat(ENTRY));
        assert!(one[1].starts_with("0 more lines, and 1 cut here"));
        let long = inventory(
            vec!["z".repeat(line_chars + 1)],
            Vec::new(),
            max_bytes,
            line_chars,
        );
        assert!(long[0].ends_with(SHORTENED));
        assert_eq!(bounded(&lines), lines);
        // However many parts there are, the plan has room for them.
        let many = inventory(
            lines,
            vec!["x".repeat(line_chars); max_bytes / 256],
            max_bytes,
            line_chars,
        );
        assert!(many.iter().map(String::len).sum::<usize>() < 2 * max_bytes);
        // Even with a small line limit, first lines (such as lost asks) keep at least `ENTRY`
        // characters so the public audit record never loses an ID, while parts honor the limit.
        let lost_line = "lost asks, each refused: req-1".to_owned();
        let tight = inventory(
            vec![lost_line.clone(), "a".repeat(ENTRY + 25)],
            vec!["b".repeat(12), "c".repeat(12), "d".repeat(12)],
            24,
            10,
        );
        assert_eq!(tight[0], lost_line);
        assert_eq!(tight[1], format!("{}{SHORTENED}", "a".repeat(ENTRY)));
        assert_eq!(tight[2], "3 more parts, which only the old document shows");
        let fit = inventory(
            Vec::new(),
            vec!["b".repeat(8), "c".repeat(8), "d".repeat(8)],
            16,
            10,
        );
        assert_eq!(
            fit,
            [
                "b".repeat(8),
                "c".repeat(8),
                "1 more parts, which only the old document shows".into()
            ]
        );
    }

    #[test]
    fn the_nonce_of_an_override_names_its_request_and_no_other() {
        let longest = "r".repeat(160);
        for request in ["merge-1", &longest] {
            let nonce = override_nonce(request);
            assert!(hub::is_id(&nonce), "{nonce}");
            assert_eq!(nonce.len(), hub::new_id().len(), "{nonce}");
            assert_ne!(nonce, override_nonce(request));
            let named = nonce_request(&nonce).unwrap();
            assert_eq!(named, request_digest(request));
            assert_ne!(named, request_digest("merge-2"));
        }
        assert!(nonce_request(&hub::new_id()).is_none());
    }

    #[test]
    fn a_gate_with_two_rows_keeps_the_later_one() {
        let gate = |unit: &str, main: &str| AskedOn {
            request: "ask-1".into(),
            unit: unit.into(),
            platform: "linux-x86_64".into(),
            main: main.repeat(40),
            on: Vec::new(),
            pending: false,
        };
        let mut dropped = Vec::new();
        let rows = vec![gate("a", "1"), gate("b", "1"), gate("a", "2")];
        let kept = last_of_each(rows, &mut dropped);
        assert_eq!(kept, [gate("b", "1"), gate("a", "2")]);
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].starts_with("gates ask-1 a linux-x86_64: "));
    }

    /// To the byte, by the event as the kit sends it.
    #[tokio::test]
    async fn the_size_of_the_record_is_that_of_the_event() -> Result<()> {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("lander");
        let body = json!({"way":"queue-renew","reason":"a \"b\" \u{e9}","thread":"q-1",
            "item":{"repo":"demo","at":7,"receiver":"r-1"}});
        let over: Override = serde_json::from_value(body)?;
        let record = way::Record {
            request: "renew-1".into(),
            by: "operator".into(),
            way: over.way,
            item: over.item,
            reason: over.reason,
            thread: over.thread,
            outcome: way::Outcome::Done,
            refusal: None,
            changed: Changed {
                set_aside: vec![LEASE.into()],
                before: Some(json!({"asks":"text"})),
                ..Default::default()
            },
        };
        let event = Draft::new("evt.lander.override", json!(record)).id(hub::new_id());
        hub.publish(event).await?;
        assert_eq!(event_size(&record), memory.stored()[0].bytes.len());
        // The text of a value counts as it is, so the rest of the room is the document's.
        let mut record = record;
        record.changed.before = Some(json!(""));
        let room = MAX_MESSAGE_BYTES - event_size(&record);
        record.changed.before = Some(json!("d".repeat(room)));
        assert_eq!(event_size(&record), MAX_MESSAGE_BYTES);
        let lines = vec![LEASE.to_owned(), TOO_LARGE.to_owned()];
        assert!(Renewed::new(json!(1), lines).before.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_list_as_long_as_a_queue_is_in_pages_that_the_hub_takes() -> Result<()> {
        use hgl_ai_kit::hub::{memory::MemoryHub, nats::MAX_DOC_BYTES};
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("lander");
        let ask = |n: u64| {
            let about = json!({"pr": n, "head": "a".repeat(40)});
            LandAsk::named("demo", &format!("{n:0>160}"), &about).unwrap()
        };
        let all: Vec<_> = (1..=5000).map(ask).collect();
        let page_bytes = Figures::default().page_bytes;
        let names = write_pages(&hub, "doc.lander.renewal.demo.r.lost", &all, page_bytes).await?;
        assert!(json!(all).to_string().len() > MAX_DOC_BYTES && names.len() > 4);
        let sizes = memory
            .writes()
            .into_iter()
            .map(|w| w.value.to_string().len());
        assert!(sizes.max() <= Some(page_bytes));
        assert_eq!(read_pages::<LandAsk>(&hub, &names).await?, all);
        // A smaller configured `page_bytes` produces smaller pages.
        let small: Vec<_> = (1..=20).map(ask).collect();
        let before = memory.writes().len();
        let names = write_pages(&hub, "doc.lander.renewal.demo.r.small", &small, 2048).await?;
        assert!(names.len() > 1);
        let sizes = memory
            .writes()
            .into_iter()
            .skip(before)
            .map(|w| w.value.to_string().len());
        assert!(sizes.max() <= Some(2048));
        assert_eq!(read_pages::<LandAsk>(&hub, &names).await?, small);
        // Even with `page_bytes = 1` and more than `DIR_PAGES` pages, the returned directory
        // stays bounded to `DIR_PAGES` keys and round-trips in order.
        let many: Vec<String> = (0..DIR_PAGES + 50).map(|n| format!("part {n}")).collect();
        let before = memory.writes().len();
        let names = write_pages(&hub, "doc.lander.renewal.demo.r.many", &many, 1).await?;
        assert!(names.len() <= DIR_PAGES && names.len() == 2);
        let dir_sizes = memory
            .writes()
            .into_iter()
            .skip(before)
            .filter(|w| w.value.get("pages").is_some())
            .map(|w| w.value.to_string().len());
        assert!(dir_sizes.max().is_some_and(|n| n < MAX_DOC_BYTES));
        assert_eq!(read_pages::<String>(&hub, &names).await?, many);
        // A damaged directory document is rejected rather than silently dropping entries.
        let damaged = &names[0];
        let rev = hub.doc_get(damaged).await?.unwrap().revision;
        hub.doc_update(damaged, json!({"pages": []}), rev).await?;
        let err = read_pages::<String>(&hub, &names).await.unwrap_err();
        assert!(err.to_string().contains("was changed"), "{err}");
        // Even with matching digests, empty or malformed directory shapes and leaf non-arrays fail.
        for (prefix, value, expected) in [
            (
                "doc.lander.renewal.demo.r.bad-dir",
                json!({"pages": []}),
                "empty plan directory",
            ),
            (
                "doc.lander.renewal.demo.r.bad-dir",
                json!({"pages": ["doc.lander.renewal.demo.r.bad-0"], "extra": 1}),
                "invalid plan directory",
            ),
            (
                "doc.lander.renewal.demo.r.bad-dir",
                json!({"pages": ["doc.lander.renewal.other.r.bad-0"]}),
                "invalid plan directory entry",
            ),
            (
                "doc.lander.renewal.demo.r.leaf",
                json!({"pages": []}),
                "invalid plan page",
            ),
        ] {
            let key = format!("{prefix}-{}", digest(&value));
            write_once(&hub, &key, value).await?;
            let err = read_pages::<String>(&hub, &[key]).await.unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
        // A repository name containing `-dir-` does not confuse leaf and directory keys.
        let dir_repo = write_pages(
            &hub,
            "doc.lander.renewal.my-dir-repo.r.lost",
            &["only".to_owned()],
            page_bytes,
        )
        .await?;
        assert_eq!(read_pages::<String>(&hub, &dir_repo).await?, ["only"]);
        assert!(
            write_pages::<LandAsk>(&hub, "doc.x.y", &[], page_bytes)
                .await?
                .is_empty()
        );
        Ok(())
    }
}
