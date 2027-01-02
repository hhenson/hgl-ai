//! The picture as it was after some event, so that a restart folds only what
//! came later. It is a copy: where it does not fit the index, the whole index
//! is read again.
//!
//! Each fold has its own, so that a way back to an earlier build finds the
//! picture of that build. `doc.state.picture.head.<fold>` names the parts of one
//! picture in order, with the digest of each. A part is in a numbered slot of its
//! fold, `doc.state.picture.<fold>.<n>`. A part that did not change stays in its
//! slot. One that did goes into a slot that the last head does not name, so the
//! last whole picture can be read until the next head is written. Then the slots that
//! only the last head names are emptied. So between two saves a fold has one picture in
//! the hub, and during one at most two.
//!
//! The hub keeps the last revisions of a key, but a removal takes them all. So no text is
//! written over: it is removed, and the empty slot has [`vacant`] in its place. A text only
//! ever goes over that, at a revision that was known before a look at the head. A save that
//! follows one that did not end gives all free slots new revisions first, so that the other
//! one can write a text in none of them any more.
//!
//! A point (`late::Point`) is saved as what differs from the next later one, and the last
//! point from the picture: what they share is there once, as in memory.
//!
//! `doc.state.picture.folds` says which folds have slots, and how many. So nothing
//! is listed, but once after a build that named a part by its digest, when that build
//! can no longer write.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::Revision;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
};

const HEADS: &str = "doc.state.picture.head.";
const PARTS: &str = "doc.state.picture.";
const FOLDS: &str = "doc.state.picture.folds";
/// Documents that name what earlier builds left: [`Names`].
const LEFT: &str = "doc.state.picture.left.";
/// A document has room for as many names, each a digest.
const NAMES: usize = 10_000;
/// In seconds. What a save of a dropped fold still wrote is looked for after this. Such a
/// save looks at its head each [`CHECK`], and no answer is waited for as long as the rest.
const LATE: i64 = 60 * 60;
const CHECK: i64 = 60;
/// In seconds, from the claim that follows an earlier build's to the one list. Such a
/// build looks at nothing while it writes its parts. But its process has ended by then:
/// it is stopped before the next one starts, and killed if it does not end.
const SETTLED: i64 = 24 * 60 * 60;
/// Of the text. What cannot be compressed takes a third more in the hub, below its limit.
const PART_BYTES: usize = 500 * 1024;
/// A part is written more often than it is read.
const LEVEL: i32 = 3;
/// The most that a head has as JSON, below the hub's limit for a document.
const HEAD_BYTES: usize = 1_000_000;
/// The issues whose tasks are saved together. Work is mostly on issues with
/// near numbers, so the parts of old ones stay as they are.
const GROUP: u64 = 50;
/// The sources and schemas that decide what a fold gives (build.rs). A build
/// that folds differently must fold the stored events again.
#[derive(Clone)]
pub(super) struct Fold(pub String);
impl Default for Fold {
    fn default() -> Self {
        Self(env!("HGL_STATE_FOLD").into())
    }
}
impl Fold {
    fn head(&self) -> String {
        head_key(&self.0)
    }
    /// The name of the slot `n`, as a head has it.
    fn slot(&self, n: u64) -> String {
        format!("{}.{n}", self.0)
    }
}
fn head_key(fold: &str) -> String {
    format!("{HEADS}{fold}")
}

#[derive(Serialize, Deserialize)]
struct Head {
    /// Of the writer's document when it was saved: `rebuild::Claim`.
    epoch: String,
    through: u64,
    entries: u64,
    /// Another fold can have written documents since: `compare_next`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    compare: bool,
    /// A save began after this one, and has not ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    saving: bool,
    /// Of the text in each slot that `sections` name. An earlier build has none: there
    /// the name of a part is its digest.
    #[serde(default)]
    digests: BTreeMap<String, String>,
    /// The bytes of the text in each of those slots, as it is stored.
    #[serde(default)]
    sizes: BTreeMap<String, u64>,
    sections: Vec<Section>,
}
impl Head {
    /// None: it is no head. Serde would also take a list of the fields for one.
    fn read(doc: Value) -> Option<Self> {
        let object = Some(doc).filter(Value::is_object)?;
        serde_json::from_value(object).ok()
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Section {
    name: String,
    /// Each is a key after [`PARTS`], also in an earlier build. So that build keeps
    /// the parts of this one's picture, and the other way round.
    parts: Vec<String>,
}

/// What there is under [`PARTS`] beside the heads.
#[derive(Serialize, Deserialize)]
struct Folds {
    /// How many slots of each fold can be there, from 0 on. A fold is in here before
    /// its head is, and the number is raised before a slot is written.
    slots: BTreeMap<String, u64>,
    /// When the head and the slots of a fold were removed. It stays in `slots` until it
    /// is looked at again, [`LATE`] after that.
    gone: BTreeMap<String, i64>,
    /// An earlier build wrote here, and from this time on a save lists what there is.
    list_from: Option<i64>,
    /// What that list found in no slot, and is not all removed yet.
    left: Option<Left>,
}

/// The documents of one list.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Left {
    /// The writer that made it, as in each of its documents.
    by: u64,
    documents: u64,
}

/// Keys after [`PARTS`]. One that is done stays, with no names: so a writer that was
/// replaced cannot make it again.
#[derive(Serialize, Deserialize)]
struct Names {
    by: u64,
    names: BTreeSet<String>,
}

impl Folds {
    async fn read(hub: &dyn Hub) -> Result<(Self, Revision)> {
        loop {
            let mut at = None;
            if let Some(doc) = hub.doc_get(FOLDS).await? {
                if let Ok(known) = serde_json::from_value(doc.value) {
                    return Ok((known, doc.revision));
                }
                at = Some(doc.revision);
            }
            // An earlier build removes it, as it knows no such key.
            let folds = Self {
                slots: BTreeMap::new(),
                gone: BTreeMap::new(),
                list_from: Some(hub.clock().now().timestamp() + SETTLED),
                left: None,
            };
            if let Some(at) = folds.write(hub, at).await? {
                return Ok((folds, at));
            }
        }
    }
    async fn write(&self, hub: &dyn Hub, at: Option<Revision>) -> Result<Option<Revision>> {
        write_at(hub, FOLDS, serde_json::to_value(self)?, at).await
    }
    fn raise(&mut self, fold: &str, slots: u64) {
        let most = self.slots.entry(fold.to_owned()).or_default();
        *most = slots.max(*most);
    }
}

/// An earlier build wrote here, and knows no [`FOLDS`]. What an earlier list named is not
/// removed any more: such a build can use it again, for a head that is in no [`FOLDS`]. The
/// next list finds both.
pub(super) async fn list_later(hub: &dyn Hub) -> Result<()> {
    loop {
        let (mut folds, at) = Folds::read(hub).await?;
        folds.list_from = Some(hub.clock().now().timestamp() + SETTLED);
        folds.left = None;
        if folds.write(hub, Some(at)).await?.is_some() {
            return Ok(());
        }
    }
}

/// Have `fold` in [`FOLDS`] with at least `slots`, and not as gone. Gives how many it had.
async fn register(hub: &dyn Hub, fold: &Fold, slots: u64) -> Result<u64> {
    loop {
        let (mut folds, at) = Folds::read(hub).await?;
        let had = folds.slots.get(&fold.0).copied();
        let known = had.is_some_and(|n| n >= slots);
        let had = had.unwrap_or(0);
        if known && !folds.gone.contains_key(&fold.0) {
            return Ok(had);
        }
        folds.raise(&fold.0, slots);
        folds.gone.remove(&fold.0);
        if folds.write(hub, Some(at)).await?.is_some() {
            return Ok(had);
        }
    }
}

/// The saved picture with the entries after it, up to `before`, or why the
/// whole index must be read.
pub(super) async fn resume(
    hub: &dyn Hub,
    delivering: Option<u64>,
    before: Option<u64>,
    defer_tail: bool,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    loop {
        let head = reading.fold.head();
        let Some(doc) = hub.doc_get(&head).await? else {
            return Ok(Err("no picture of this fold is saved".into()));
        };
        let at = doc.revision;
        let found = resume_at(hub, doc.value, delivering, before, defer_tail, reading).await?;
        // A save that ended meanwhile has emptied slots that this head names.
        if found.is_ok() || revision_of(hub, &head).await? == Some(at) {
            return Ok(found);
        }
        reading.anew();
    }
}

async fn resume_at(
    hub: &dyn Hub,
    head: Value,
    delivering: Option<u64>,
    before: Option<u64>,
    defer_tail: bool,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    let no = |why: &str| Ok(Err(why.to_owned()));
    let Some(head) = Head::read(head) else {
        return no("the saved picture was set aside");
    };
    let writer = hub.doc_get(WRITER).await?;
    if writer.is_none_or(|writer| writer.value["epoch"] != head.epoch.as_str()) {
        return no("a skip, an unskip or a rebuild came after the saved picture");
    }
    let is_covered = |seq: Option<u64>| seq.is_some_and(|seq| seq <= head.through);
    if is_covered(delivering) || is_covered(before) {
        return no("the event comes before the end of the saved picture");
    }
    let past = past::History::list(hub, reading).await?;
    // Another writer can have added an earlier entry since.
    if past.count(head.through).await? != head.entries {
        return no("the index has another event before the end of the saved picture");
    }
    // After a late event some written parts can be obsolete, which only the
    // whole read finds.
    if delivering.is_some() && past.last() != delivering {
        return no("the event comes before others that are folded");
    }
    let Some(mut picture) = load(hub, &head, reading).await? else {
        return no("the saved picture cannot be read");
    };
    if given_again(hub, &picture, reading).await?.is_some() {
        return no("an unskip gave an event again that the saved picture leaves out");
    }
    picture.compare = head.compare;
    let end = before.unwrap_or(u64::MAX);
    reading.began(format!(
        " from the picture saved at place {} and {} later events",
        head.through,
        past.len(head.through + 1..end).await?
    ));
    follow(hub, picture, &past, end, delivering, defer_tail, reading).await
}

/// `picture` with those entries of `past` that come after it and before `end`, or why the
/// whole history must be read.
pub(super) async fn follow(
    hub: &dyn Hub,
    mut picture: Picture,
    past: &past::History<'_>,
    end: u64,
    delivering: Option<u64>,
    defer_tail: bool,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    picture.trim_points(reading.policy.points);
    let next = picture.through + 1;
    let mut entries = past.read(next..end, "later events read").await?;
    let pending_tail = if defer_tail && entries.last().is_some_and(Entry::can_defer) {
        entries
            .pop()
            .map(|entry| (entry.msg.place.seq, entry.msg.env.id))
    } else {
        None
    };
    if let Some((at, owners)) = late::rewind(&picture, &entries, delivering) {
        let count = picture.entries + entries.len() as u64;
        let compare = picture.compare;
        let from = picture.points[at].place;
        let mut suffix = past.read(from..next, "later events read").await?;
        suffix.append(&mut entries);
        if let Some(mut relinked) = late::refold(
            hub,
            picture,
            (at, owners),
            &suffix,
            delivering,
            count,
            reading,
        )
        .await?
            && (relinked.whole || !relinked.table.moved)
        {
            relinked.pending_tail = pending_tail;
            relinked.compare = compare;
            return Ok(Ok(relinked));
        }
        reading.began(String::new());
        return Ok(Err(
            "a late link could not be folded from its saved point".into()
        ));
    }
    let mut why = picture
        .fold_later(hub, &entries, delivering, reading)
        .await?;
    // The task that had the event before can have documents that only the
    // whole read finds.
    if why.is_none() && !picture.whole && picture.table.moved {
        why = Some("a later link moves an event from one task to another".into());
    }
    picture.pending_tail = pending_tail;
    Ok(match why {
        Some(why) => {
            reading.began(String::new());
            Err(why)
        }
        None => Ok(picture),
    })
}

async fn load(hub: &dyn Hub, head: &Head, reading: &Reading) -> Result<Option<Picture>> {
    use futures::{StreamExt, stream};

    let parts: BTreeSet<_> = head
        .sections
        .iter()
        .flat_map(|section| section.parts.iter().map(String::as_str))
        .collect();
    let total = parts.len();
    let mut reads = stream::iter(
        parts
            .into_iter()
            .map(|part| read_named_doc(hub, format!("{PARTS}{part}"), part)),
    )
    .buffer_unordered(reading.policy.index_reads)
    .boxed();
    let mut texts = BTreeMap::new();
    reading.restoring();
    reading
        .step("parts of the saved picture read", 0, total)
        .await;
    while let Some(read) = reads.next().await {
        let (part, _, Some(doc)) = read? else {
            return Ok(None);
        };
        // In an earlier build's picture the name is the digest.
        let known = head.digests.get(part).map_or(part, String::as_str);
        let piece = expand(super::text(&doc.value["zstd"])).ok();
        let Some(piece) = piece.filter(|piece| digest(piece) == known) else {
            return Ok(None);
        };
        texts.insert(part, piece);
        reading
            .step("parts of the saved picture read", texts.len(), total)
            .await;
    }
    // A damaged picture falls back to the index.
    let mut picture = join(&head.sections, &texts)
        .ok()
        .filter(|p| p.through == head.through && p.entries == head.entries);
    if let Some(picture) = &mut picture {
        picture.trim_points(reading.policy.points);
        // The documents in it can be of another `usual_durations`.
        picture.show_usual_again(reading.policy);
        for point in &mut picture.points {
            point.picture.show_usual_again(reading.policy);
        }
    }
    Ok(picture)
}

/// Write `picture`, whose documents and index entries are all written. Of the
/// other folds' pictures, the one that reaches furthest stays.
pub(super) async fn save(hub: &dyn Hub, picture: &Picture, reading: &Reading) -> Result<()> {
    write(hub, picture, false, reading).await?;
    // A writer of another fold can have taken over and left this head alone.
    if !owns(hub, picture.writer).await? {
        return discard(hub, &reading.fold).await;
    }
    match reclaim(hub, picture, reading).await {
        // Another writer took over and uses it. The next save removes the rest.
        Err(e) if is_conflict(&e) => Ok(()),
        done => done,
    }
}

/// Write `picture`, folded beside the writer, for the next start of its fold. False:
/// it is not for this one to save, or another write came first. The next round tries
/// again.
///
/// The writer goes on saving its own picture, in slots of its own fold. It can find
/// this one not worth keeping: then it removes the head first, and the save fails.
/// Nothing is removed here.
pub(super) async fn save_beside(
    hub: &dyn Hub,
    picture: &Picture,
    reading: &Reading,
) -> Result<bool> {
    if !is_beside(hub, picture, reading).await? {
        return Ok(false);
    }
    match write(hub, picture, true, reading).await {
        Err(e) if is_conflict(&e) => Ok(false),
        done => done,
    }
}

fn is_conflict(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(HubError::Conflict { .. }))
}

/// Write the changed parts of `picture`, and then its head. False: it is saved `beside`
/// the writer, and that one has the same fold now, or began an epoch.
async fn write(hub: &dyn Hub, picture: &Picture, beside: bool, reading: &Reading) -> Result<bool> {
    let fold = &reading.fold;
    // Read before the check of the writer. If one that takes over later discards it, or
    // makes it, the write below fails.
    let own = fold.head();
    let old = hub.doc_get(&own).await?;
    if !beside {
        check_writer(hub, picture.writer).await?;
    }
    let last = old.as_ref().and_then(|doc| Head::read(doc.value.clone()));
    let held = last.as_ref().map(Held::of).unwrap_or_default();
    // Nothing is written of a picture that does not fit.
    let (packed, left_out) = fit(picture, fold, &held, beside, reading).await?;
    let placed = place(fold, &packed, &held);
    let head = placed.head(picture, beside)?;
    let Placed { changed, slots, .. } = &placed;
    // Before the head, so that what is cut short here is found.
    let had = register(hub, fold, *slots).await?;
    // Another save may still write. It had its slots registered before it wrote the head
    // that was read here, so `had` has them all.
    let open = last.as_ref().is_none_or(|head| head.saving);
    // Still of use. A save of this fold that began before can no longer write its head.
    let revision = match old {
        Some(mut doc) => {
            if last.is_none() {
                // It can be anything.
                discarded(&mut doc.value);
            }
            doc.value["saving"] = json!(true);
            hub.doc_update(&own, doc.value, doc.revision).await?
        }
        None => {
            let mut head = Value::Null;
            discarded(&mut head);
            hub.doc_create(&own, head).await?
        }
    };
    // Also what saves that were cut short left, or a discarded head named. Before the new
    // parts, so that there is never more than the last picture and this one.
    let reads = reading.policy.index_reads;
    let named = last.map(|head| head.digests).unwrap_or_default();
    let free = (0..had.max(*slots)).map(|n| fold.slot(n));
    let free = free.filter(|slot| !named.contains_key(slot)).collect();
    let free = vacate(hub, free, &own, revision, open, reads).await?;
    put_parts(hub, changed, &free, &own, revision, reading).await?;
    if beside && !is_beside(hub, picture, reading).await? {
        return Ok(false);
    }
    let revision = hub.doc_update(&own, head, revision).await?;
    let (bytes, points) = (placed.bytes(), packed.points());
    let wrote: usize = changed.iter().map(|(_, data)| data.len()).sum();
    if left_out > 0 {
        tracing::warn!(
            bytes,
            limit = reading.policy.picture_bytes,
            left_out,
            points,
            "the saved picture is too large, and its oldest points are left out"
        );
    }
    tracing::info!(bytes, wrote, points, "saved the picture");
    let freed = named.into_keys();
    let freed = freed.filter(|slot| !placed.digests.contains_key(slot));
    match vacate(hub, freed.collect(), &own, revision, false, reads).await {
        // The picture is saved. The next save empties what stays.
        Err(e) if !is_conflict(&e) => {
            tracing::warn!(error = %e, "old parts of the saved picture stay for now");
        }
        _ => {}
    }
    Ok(true)
}

/// What an empty slot has. A write into it has to know its revision.
fn vacant() -> Value {
    json!({})
}

/// The key of each of `slots`, and what is there: its revision, and whether it is empty. The
/// revisions are read before the look at the head, which has to be at `expected`. So
/// where another program came after this one, which writes the head first, and then uses a
/// slot, a change of the slot at the revision given here fails.
async fn look(
    hub: &dyn Hub,
    slots: Vec<String>,
    own: &str,
    expected: Option<Revision>,
    reads: usize,
) -> Result<Vec<(String, Option<(Revision, bool)>)>> {
    use futures::{StreamExt, TryStreamExt, stream};

    let found = stream::iter(slots.into_iter().map(|slot| async move {
        let doc = hub.doc_get(&format!("{PARTS}{slot}")).await?;
        let found = doc.map(|doc| (doc.revision, doc.value == vacant()));
        Ok::<_, anyhow::Error>((slot, found))
    }))
    .buffered(reads)
    .try_collect()
    .await?;
    check_head(hub, own, expected).await?;
    Ok(found)
}

/// Empty `slots`, also those that were never there, and give the revision of each, while the
/// head `own` is at `revision`. With `anew` an empty one gets a new revision too, and no
/// write of a text that began before succeeds.
async fn vacate(
    hub: &dyn Hub,
    slots: Vec<String>,
    own: &str,
    revision: Revision,
    anew: bool,
    reads: usize,
) -> Result<BTreeMap<String, Revision>> {
    let mut free = BTreeMap::new();
    let mut checked = hub.clock().now().timestamp();
    for (slot, found) in look(hub, slots, own, Some(revision), reads).await? {
        check_in_time(hub, own, revision, &mut checked).await?;
        let at = match found {
            Some((at, true)) if !anew => at,
            found => {
                let (key, at) = (format!("{PARTS}{slot}"), found.map(|(at, _)| at));
                clear(hub, &key, at, own, revision).await?
            }
        };
        free.insert(slot, at);
    }
    // One that was replaced can have made an empty slot where the next one removed a text.
    // It must not write there, and the head tells it so.
    check_head(hub, own, Some(revision)).await?;
    Ok(free)
}

/// The parts of `picture`, and how many of its oldest points are left out so that it fits
/// `picture_bytes` and its head a document. An error: it does not fit without any.
async fn fit(
    picture: &Picture,
    fold: &Fold,
    held: &Held,
    beside: bool,
    reading: &Reading,
) -> Result<(Packed, usize)> {
    let limit = reading.policy.picture_bytes;
    let mut packed = Packed::default();
    packed.add(split(picture)?, held, reading).await?;
    for left_out in 0.. {
        packed
            .add(split_docs(picture, left_out)?, held, reading)
            .await?;
        let placed = place(fold, &packed, held);
        let (bytes, head) = (
            placed.bytes(),
            placed.head(picture, beside)?.to_string().len(),
        );
        if bytes <= limit && head <= HEAD_BYTES {
            return Ok((packed, left_out));
        }
        if left_out == picture.points.len() {
            ensure!(
                head <= HEAD_BYTES,
                "the picture has too many parts for one head, also without its points: {head} \
                 bytes of at most {HEAD_BYTES}; no setting changes that, so report it"
            );
            anyhow::bail!(
                "the picture is too large, also without its points: {bytes} bytes of at most \
                 {limit}; raise `state.picture_bytes`"
            );
        }
        packed.leave_out(left_out);
    }
    unreachable!("there are not so many points")
}

/// Whether another fold writes, in the epoch of `picture`. A writer of this fold saves
/// the same picture itself.
async fn is_beside(hub: &dyn Hub, picture: &Picture, reading: &Reading) -> Result<bool> {
    let writer = hub.doc_get(WRITER).await?;
    Ok(writer.is_some_and(|writer| {
        writer.value["fold"] != reading.fold.0.as_str()
            && writer.value["epoch"] == picture.epoch.as_str()
    }))
}

/// By the digest of its text, each slot that the last head names and the bytes in it.
#[derive(Default)]
struct Held(BTreeMap<String, (String, u64)>);
impl Held {
    fn of(head: &Head) -> Self {
        let slots = head.digests.iter();
        let known = slots.filter_map(|(slot, digest)| {
            let bytes = *head.sizes.get(slot)?;
            Some((digest.clone(), (slot.clone(), bytes)))
        });
        Self(known.collect())
    }
}

/// A picture in parts, each known by the digest of its text. Equal texts are one part.
#[derive(Default)]
struct Packed {
    /// The parts of each section, in order.
    sections: Vec<(String, Vec<String>)>,
    /// What is stored of each part that the last head has not.
    new: BTreeMap<String, String>,
}
impl Packed {
    async fn add(&mut self, texts: SectionTexts, held: &Held, reading: &Reading) -> Result<()> {
        let count = |text: &str| text.len().div_ceil(PART_BYTES).max(1);
        let total = texts.iter().map(|(_, text)| count(text)).sum();
        let mut done = 0;
        for (name, text) in texts {
            let mut parts = Vec::new();
            for piece in pieces(&text) {
                let what = "parts of the picture compressed";
                reading.step(what, done, total).await;
                done += 1;
                let digest = digest(piece);
                if !held.0.contains_key(&digest) && !self.new.contains_key(&digest) {
                    self.new.insert(digest.clone(), compress(piece)?);
                }
                parts.push(digest);
            }
            self.sections.push((name, parts));
        }
        Ok(())
    }
    /// The numbers of the points, the oldest first.
    fn numbers(&self) -> BTreeSet<usize> {
        let names = self.sections.iter();
        names.filter_map(|(name, _)| point_of(name)).collect()
    }
    fn points(&self) -> usize {
        self.numbers().len()
    }
    /// Take out the point `n`, the oldest: each rests on the later ones alone. All documents
    /// go too, as they are those of its points: [`split_docs`].
    fn leave_out(&mut self, n: usize) {
        self.sections.retain(|(name, _)| {
            point_of(name) != Some(n) && name != "docs" && !name.ends_with("/docs")
        });
        let parts = self.sections.iter().flat_map(|(_, parts)| parts);
        let named: BTreeSet<_> = parts.collect();
        self.new.retain(|digest, _| named.contains(digest));
    }
}
fn point_of(section: &str) -> Option<usize> {
    let (n, _) = section.strip_prefix("point/")?.split_once('/')?;
    n.parse().ok()
}

/// Where the parts of a picture go.
struct Placed<'a> {
    sections: Vec<Section>,
    digests: BTreeMap<String, String>,
    sizes: BTreeMap<String, u64>,
    /// The slots to write, and what is stored in each.
    changed: Vec<(String, &'a str)>,
    /// One more than the highest of those, or 0.
    slots: u64,
}
impl Placed<'_> {
    fn head(&self, picture: &Picture, beside: bool) -> Result<Value> {
        Ok(serde_json::to_value(Head {
            epoch: picture.epoch.clone(),
            through: picture.through,
            entries: picture.entries,
            // The documents in the hub are then the writer's.
            compare: beside,
            saving: false,
            digests: self.digests.clone(),
            sizes: self.sizes.clone(),
            sections: self.sections.clone(),
        })?)
    }
    fn bytes(&self) -> u64 {
        self.sizes.values().sum()
    }
}

/// A slot that the last head names keeps its text, and no other goes into it.
fn place<'a>(fold: &Fold, packed: &'a Packed, held: &Held) -> Placed<'a> {
    let taken: BTreeSet<_> = held.0.values().map(|(slot, _)| slot.as_str()).collect();
    let mut free = (0..).filter(|&n| !taken.contains(fold.slot(n).as_str()));
    let mut at = held.0.clone();
    let mut placed = Placed {
        sections: Vec::new(),
        digests: BTreeMap::new(),
        sizes: BTreeMap::new(),
        changed: Vec::new(),
        slots: 0,
    };
    for (name, digests) in &packed.sections {
        let mut parts = Vec::new();
        for digest in digests {
            let (slot, bytes) = at.entry(digest.clone()).or_insert_with(|| {
                let n = free.next().expect("there is always a higher number");
                let data = packed.new[digest].as_str();
                placed.slots = n + 1;
                placed.changed.push((fold.slot(n), data));
                (fold.slot(n), data.len() as u64)
            });
            placed.digests.insert(slot.clone(), digest.clone());
            placed.sizes.insert(slot.clone(), *bytes);
            parts.push(slot.clone());
        }
        let name = name.clone();
        placed.sections.push(Section { name, parts });
    }
    placed
}

/// Write each of `changed` into its slot, while the head `own` is at `revision`. `free` has
/// the revision of each of these slots, which are empty.
///
/// A program that was replaced can still be in here. The one after it wrote the head and then
/// gave each free slot another revision. What the old one knows is from before that, as it
/// looked at the head after it. So it can write no text, looks at the head and stops. The
/// most that it can leave is an empty slot, also where a fold was removed (`retire`): a
/// removal looks again after [`LATE`]. It stops within [`CHECK`] in any case.
async fn put_parts(
    hub: &dyn Hub,
    changed: &[(String, &str)],
    free: &BTreeMap<String, Revision>,
    own: &str,
    revision: Revision,
    reading: &Reading,
) -> Result<()> {
    let mut checked = hub.clock().now().timestamp();
    for (n, (slot, data)) in changed.iter().enumerate() {
        reading
            .step("parts of the picture saved", n, changed.len())
            .await;
        let (key, value) = (format!("{PARTS}{slot}"), json!({"zstd":data}));
        check_in_time(hub, own, revision, &mut checked).await?;
        let mut at = *free.get(slot).context("a slot was not emptied")?;
        // Never where no document is: nothing would tell a write that comes late.
        while write_at(hub, &key, value.clone(), Some(at))
            .await?
            .is_none()
        {
            let found = revision_of(hub, &key).await?;
            check_head(hub, own, Some(revision)).await?;
            at = clear(hub, &key, found, own, revision).await?;
            check_head(hub, own, Some(revision)).await?;
        }
    }
    Ok(())
}

/// Have [`vacant`] with no revision before it at `key`, where the document was at `at`, while
/// the head `own` is at `revision`. Only after another look at the head may a text go over it.
async fn clear(
    hub: &dyn Hub,
    key: &str,
    mut at: Option<Revision>,
    own: &str,
    revision: Revision,
) -> Result<Revision> {
    loop {
        let removed = match at {
            Some(at) => hub.doc_delete(key, at).await,
            None => Ok(()),
        };
        match removed {
            Err(HubError::Conflict { .. }) => {}
            removed => {
                removed?;
                if let Some(empty) = write_at(hub, key, vacant(), None).await? {
                    return Ok(empty);
                }
            }
        }
        at = revision_of(hub, key).await?;
        check_head(hub, own, Some(revision)).await?;
    }
}

async fn revision_of(hub: &dyn Hub, key: &str) -> Result<Option<Revision>> {
    Ok(hub.doc_get(key).await?.map(|doc| doc.revision))
}

/// A conflict where the head `key` is not at `expected`. None: where it is there.
async fn check_head(hub: &dyn Hub, key: &str, expected: Option<Revision>) -> Result<()> {
    if revision_of(hub, key).await? == expected {
        return Ok(());
    }
    let (key, expected) = (key.to_owned(), expected.map_or(0, |at| at.0));
    Err(HubError::Conflict { key, expected }.into())
}

/// [`check_head`], where the last time was [`CHECK`] ago: at `checked`.
async fn check_in_time(
    hub: &dyn Hub,
    own: &str,
    revision: Revision,
    checked: &mut i64,
) -> Result<()> {
    let now = hub.clock().now().timestamp();
    if now < *checked + CHECK {
        return Ok(());
    }
    // From before the look: that can take long too.
    *checked = now;
    check_head(hub, own, Some(revision)).await
}

/// Write `value` where the document is still at `at`. None: another write came first.
async fn write_at(
    hub: &dyn Hub,
    key: &str,
    value: Value,
    at: Option<Revision>,
) -> Result<Option<Revision>> {
    let written = match at {
        Some(at) => hub.doc_update(key, value, at).await,
        None => hub.doc_create(key, value).await,
    };
    match written {
        Err(HubError::Conflict { .. }) => Ok(None),
        written => Ok(Some(written?)),
    }
}

/// Remove the folds but `own` and the furthest of the others, and what earlier builds
/// left that this one does not name. The revisions are read before the check of the
/// writer. So one that takes over later and uses a head or a part has changed its
/// revision, and the removal fails.
async fn reclaim(hub: &dyn Hub, picture: &Picture, reading: &Reading) -> Result<()> {
    let own = &reading.fold;
    let (folds, at) = Folds::read(hub).await?;
    let now = hub.clock().now().timestamp();
    let mut others = Vec::new();
    for fold in folds.slots.keys().filter(|fold| **fold != own.0) {
        let doc = hub.doc_get(&head_key(fold)).await?;
        let at = doc.as_ref().map(|doc| doc.revision);
        // None: it was discarded, or no longer holds.
        let head = doc
            .and_then(|doc| Head::read(doc.value))
            .filter(|head| head.epoch == picture.epoch);
        let through = head.as_ref().map(|head| head.through);
        others.push((through, at, Fold(fold.clone()), head));
    }
    others.sort_by_key(|(through, at, ..)| (*through, at.map(|at| at.0)));
    let kept = others.pop_if(|(through, ..)| through.is_some());
    let kept = kept.and_then(|(.., head)| head);
    others.retain(|(_, at, fold, _)| {
        let gone = folds.gone.get(&fold.0);
        at.is_some() || gone.is_none_or(|gone| now >= gone + LATE)
    });
    let due = folds.list_from.is_some_and(|from| now >= from);
    if others.is_empty() && !due && folds.left.is_none() {
        return Ok(());
    }
    if !owns(hub, picture.writer).await? {
        return Ok(());
    }
    if due {
        // What it finds goes with the next save.
        return list(hub, picture, folds, at).await;
    }
    // A head goes before its parts, so that none is left without them.
    for (_, at, fold, _) in &others {
        retire(hub, fold, *at, now, reading.policy.index_reads).await?;
    }
    if let Some(left) = folds.left {
        let named = kept.into_iter().flat_map(|head| head.sections);
        let named = named.flat_map(|section| section.parts).collect();
        sweep(hub, picture, &named, &left).await?;
    }
    Ok(())
}

/// Remove the head of `fold`, which is at `at`, and then its slots. Where it was gone for
/// long enough and nothing is there, this was the last look, and nothing knows the fold
/// any more.
async fn retire(
    hub: &dyn Hub,
    fold: &Fold,
    at: Option<Revision>,
    now: i64,
    reads: usize,
) -> Result<()> {
    let head = fold.head();
    if let Some(at) = at {
        hub.doc_delete(&head, at).await?;
    }
    loop {
        // After the head: a save that ended before that can have added slots.
        let (mut folds, known) = Folds::read(hub).await?;
        let slots = folds.slots.get(&fold.0).copied().unwrap_or(0);
        let slots = (0..slots).map(|n| fold.slot(n)).collect();
        // One that saves this fold again makes the head first.
        let mut none = true;
        for (slot, found) in look(hub, slots, &head, None, reads).await? {
            if let Some((at, _)) = found {
                none = false;
                hub.doc_delete(&format!("{PARTS}{slot}"), at).await?;
            }
        }
        // One that was replaced can still make the head, or a slot that was not there.
        let gone = folds.gone.get(&fold.0);
        if at.is_none() && none && gone.is_some_and(|gone| now >= gone + LATE) {
            folds.slots.remove(&fold.0);
            folds.gone.remove(&fold.0);
        } else {
            // Not `now`: what came before this can have taken long.
            let gone = hub.clock().now().timestamp();
            folds.gone.insert(fold.0.clone(), gone);
        }
        if folds.write(hub, Some(known)).await?.is_some() {
            return Ok(());
        }
    }
}

/// Write down what there is, in `folds` as it is at `at` and in [`Names`]. The hub looks
/// through its whole store for this, so it is not made again for a removal that is cut
/// short. Of two writers the one that began later stops the other, at one of the
/// documents or at [`FOLDS`].
async fn list(hub: &dyn Hub, picture: &Picture, mut folds: Folds, at: Revision) -> Result<()> {
    let mut names = Vec::new();
    for key in hub.doc_keys(PARTS).await? {
        if key == FOLDS || key.starts_with(LEFT) {
            continue;
        }
        if let Some(fold) = key.strip_prefix(HEADS) {
            folds.raise(fold, 0);
            continue;
        }
        let name = key.strip_prefix(PARTS).unwrap_or(&key);
        let slot = name.rsplit_once('.');
        match slot.and_then(|(fold, n)| Some((fold, n.parse::<u64>().ok()?))) {
            Some((fold, n)) => folds.raise(fold, n + 1),
            None => names.push(name.to_owned()),
        }
    }
    let by = picture.writer;
    let mut documents = 0;
    for names in names.chunks(NAMES) {
        let key = format!("{LEFT}{documents}");
        let there = revision_of(hub, &key).await?;
        check_writer(hub, by).await?;
        let names = names.iter().cloned().collect();
        let value = serde_json::to_value(Names { by, names })?;
        if write_at(hub, &key, value, there).await?.is_none() {
            return Ok(());
        }
        documents += 1;
    }
    folds.list_from = None;
    folds.left = (documents > 0).then_some(Left { by, documents });
    // Where another write came first, the next save lists again.
    folds.write(hub, Some(at)).await.map(drop)
}

/// Remove what `left` names, but what is `named`. The names that are done are taken out
/// of each document, and `left` once all are.
async fn sweep(
    hub: &dyn Hub,
    picture: &Picture,
    named: &BTreeSet<String>,
    left: &Left,
) -> Result<()> {
    let mut done = true;
    for n in 0..left.documents {
        let key = format!("{LEFT}{n}");
        let doc = hub.doc_get(&key).await?;
        let known = doc.and_then(|doc| {
            let names: Names = serde_json::from_value(doc.value).ok()?;
            (names.by == left.by).then_some((names.names, doc.revision))
        });
        let Some((names, at)) = known else {
            // It is lost, or another writer's list was under way as this one ended.
            let now = hub.clock().now().timestamp();
            return end_list(hub, left, Some(now)).await;
        };
        let (stay, go): (BTreeSet<_>, BTreeSet<_>) =
            names.into_iter().partition(|name| named.contains(name));
        done &= stay.is_empty();
        if go.is_empty() {
            continue;
        }
        let mut there = Vec::new();
        for name in go {
            let key = format!("{PARTS}{name}");
            if let Some(at) = revision_of(hub, &key).await? {
                there.push((key, at));
            }
        }
        check_writer(hub, picture.writer).await?;
        for (key, at) in there {
            hub.doc_delete(&key, at).await?;
        }
        let (by, names) = (left.by, stay);
        let value = serde_json::to_value(Names { by, names })?;
        hub.doc_update(&key, value, at).await?;
    }
    if done {
        end_list(hub, left, None).await?;
    }
    Ok(())
}

/// Take `left` out of [`FOLDS`], and list again from `again` on. Another list stays as it
/// is: another writer can have made it since.
async fn end_list(hub: &dyn Hub, left: &Left, again: Option<i64>) -> Result<()> {
    loop {
        let (mut folds, at) = Folds::read(hub).await?;
        if folds.left.as_ref() != Some(left) {
            return Ok(());
        }
        folds.left = None;
        folds.list_from = folds.list_from.or(again);
        if folds.write(hub, Some(at)).await?.is_some() {
            return Ok(());
        }
    }
}

/// No start uses the saved picture of `fold` after this. The next save of this fold
/// writes over its parts, and the next one of another removes them.
pub(super) async fn discard(hub: &dyn Hub, fold: &Fold) -> Result<()> {
    rewrite(hub, &fold.head(), discarded).await
}

fn discarded(head: &mut Value) {
    *head = json!({"discarded":true});
}

/// Another build wrote documents after the saved picture of `fold`. Until the
/// next save, each start from it compares them all.
pub(super) async fn compare_next(hub: &dyn Hub, fold: &Fold) -> Result<()> {
    let compare = |head: &mut Value| {
        // Any other is no head, and no start uses it.
        if head.is_object() {
            head["compare"] = json!(true);
        }
    };
    rewrite(hub, &fold.head(), compare).await
}

async fn rewrite(hub: &dyn Hub, key: &str, change: fn(&mut Value)) -> Result<()> {
    while let Some(mut doc) = hub.doc_get(key).await? {
        change(&mut doc.value);
        // Written also where nothing changes: a save under way must fail.
        match hub.doc_update(key, doc.value, doc.revision).await {
            Err(HubError::Conflict { .. }) => {}
            written => return Ok(written.map(drop)?),
        }
    }
    Ok(())
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}
/// Of a document in the hub. Half a digest tells two of them apart.
pub(super) fn mark(doc: &Value) -> String {
    let mut mark = digest(&doc.to_string());
    mark.truncate(32);
    mark
}

fn pieces(mut text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while text.len() > PART_BYTES {
        let mut end = PART_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (piece, rest) = text.split_at(end);
        out.push(piece);
        text = rest;
    }
    out.push(text);
    out
}

/// As a part is stored.
fn compress(text: &str) -> Result<String> {
    Ok(STANDARD.encode(zstd::bulk::compress(text.as_bytes(), LEVEL)?))
}
fn expand(data: &str) -> Result<String> {
    let data = STANDARD.decode(data)?;
    Ok(String::from_utf8(zstd::stream::decode_all(
        data.as_slice(),
    )?)?)
}

/// `text`, compressed as if `newer` came before it: where the two are equal it takes next
/// to nothing, wherever that is.
fn patch(text: &str, newer: &str) -> Result<String> {
    use zstd::stream::write::Encoder;

    let mut to = Encoder::with_ref_prefix(Vec::new(), LEVEL, newer.as_bytes())?;
    let reach = (text.len() + newer.len()).max(1).ilog2() + 1;
    to.window_log(reach.clamp(10, WINDOW_LOG))?;
    to.long_distance_matching(true)?;
    to.write_all(text.as_bytes())?;
    Ok(STANDARD.encode(to.finish()?))
}
fn unpatch(data: &str, newer: &str) -> Result<String> {
    use zstd::stream::read::Decoder;

    let data = STANDARD.decode(data)?;
    let mut from = Decoder::with_ref_prefix(data.as_slice(), newer.as_bytes())?;
    from.window_log_max(WINDOW_LOG)?;
    let mut text = String::new();
    from.read_to_string(&mut text)?;
    Ok(text)
}
/// The most that zstd takes: it finds what is equal up to 2 GiB back.
const WINDOW_LOG: u32 = 31;

/// What an older map of shared values has otherwise than a `newer` one.
#[derive(Serialize, Deserialize)]
struct Changed<K, V> {
    set: Vec<(K, V)>,
    /// The keys that only the newer one has.
    gone: Vec<K>,
}
fn changed<'a, K: Ord, V>(
    old: &'a BTreeMap<K, Arc<V>>,
    newer: &'a BTreeMap<K, Arc<V>>,
) -> Changed<&'a K, &'a V> {
    let is_shared = |k: &K, v: &Arc<V>| newer.get(k).is_some_and(|new| Arc::ptr_eq(new, v));
    let set = old.iter().filter(|(k, v)| !is_shared(k, v));
    Changed {
        set: set.map(|(k, v)| (k, v.as_ref())).collect(),
        gone: newer.keys().filter(|k| !old.contains_key(k)).collect(),
    }
}
impl<K: Ord + Clone, V> Changed<K, V> {
    /// The older map. It shares with `newer` what did not change.
    fn from(self, newer: &BTreeMap<K, Arc<V>>) -> BTreeMap<K, Arc<V>> {
        let mut old = newer.clone();
        for k in &self.gone {
            old.remove(k);
        }
        old.extend(self.set.into_iter().map(|(k, v)| (k, Arc::new(v))));
        old
    }
}

type SectionTexts = Vec<(String, String)>;

/// All but the documents: [`split_docs`].
fn split(picture: &Picture) -> Result<SectionTexts> {
    let text = serde_json::to_string::<Picture>;
    let mut ids: Vec<_> = picture.ids.iter().map(|(id, seq)| (seq, id)).collect();
    // By place, so that a later event changes only the last part.
    ids.sort_unstable();
    let mut rest = text(picture)?;
    let mut days = serde_json::to_string(&picture.days)?;
    let mut out: SectionTexts = vec![
        ("rest".into(), rest.clone()),
        ("ids".into(), serde_json::to_string(&ids)?),
        ("days".into(), days.clone()),
        ("stored".into(), serde_json::to_string(&picture.stored)?),
    ];
    groups("work", &picture.work, &mut out)?;
    groups("threads", &picture.threads, &mut out)?;
    let mut newer = picture;
    // Each against the one after it, so that the older ones can be left out.
    for (n, point) in picture.points.iter().enumerate().rev() {
        let old = &point.picture;
        let (old_rest, old_days) = (text(old)?, serde_json::to_string(&old.days)?);
        for (name, text) in [
            ("link", serde_json::to_string(&(&point.link, point.place))?),
            ("rest", patch(&old_rest, &rest)?),
            ("days", patch(&old_days, &days)?),
            (
                "work",
                serde_json::to_string(&changed(&old.work, &newer.work))?,
            ),
            (
                "threads",
                serde_json::to_string(&changed(&old.threads, &newer.threads))?,
            ),
        ] {
            out.push((format!("point/{n}/{name}"), text));
        }
        (newer, rest, days) = (old, old_rest, old_days);
    }
    Ok(out)
}

/// The documents of `picture` and of its points from `first` on. Unchanged ones stay in the
/// hub. For a rewind, retain the values on both sides of each of these points for keys that
/// changed across any of them.
fn split_docs(picture: &Picture, first: usize) -> Result<SectionTexts> {
    let points = picture.points.get(first..).unwrap_or_default();
    let mut out = SectionTexts::new();
    if points.is_empty() {
        return Ok(out);
    }
    let mut keys = BTreeSet::new();
    for point in points {
        let old = &point.picture.docs;
        keys.extend(
            old.keys()
                .chain(picture.docs.keys())
                .filter(|&key| old.get(key) != picture.docs.get(key)),
        );
    }
    let docs_of = |p: &Picture| -> BTreeMap<String, Arc<Value>> {
        let docs = keys.iter().filter_map(|&key| p.docs.get_key_value(key));
        docs.map(|(key, doc)| (key.clone(), Arc::clone(doc)))
            .collect()
    };
    let mut newer = docs_of(picture);
    let rows: Vec<_> = newer.iter().map(|(key, doc)| (key, doc.as_ref())).collect();
    out.push(("docs".into(), serde_json::to_string(&rows)?));
    for (n, point) in points.iter().enumerate().rev() {
        let old = docs_of(&point.picture);
        let text = serde_json::to_string(&changed(&old, &newer))?;
        out.push((format!("point/{}/docs", first + n), text));
        newer = old;
    }
    Ok(out)
}

fn groups<T: Serialize>(
    kind: &str,
    of: &BTreeMap<Task, Arc<T>>,
    out: &mut SectionTexts,
) -> Result<()> {
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (task, v) in of {
        let group = (task.repo.as_str(), task.issue / GROUP);
        groups.entry(group).or_default().push((task, v.as_ref()));
    }
    for ((repo, n), rows) in groups {
        out.push((format!("{kind}/{repo}/{n}"), serde_json::to_string(&rows)?));
    }
    Ok(())
}

fn join(sections: &[Section], texts: &BTreeMap<&str, String>) -> Result<Picture> {
    let mut picture = Picture::default();
    let (mut rest, mut days) = (None, None);
    let mut points: BTreeMap<usize, BTreeMap<&str, String>> = BTreeMap::new();
    let mut others = Vec::new();
    for section in sections {
        let text: String = section
            .parts
            .iter()
            .map(|part| texts[part.as_str()].as_str())
            .collect();
        match section.name.as_str() {
            "rest" => {
                picture = serde_json::from_str(&text)?;
                rest = Some(text);
            }
            name if name.starts_with("point/") => {
                let n = point_of(name).context("invalid point section")?;
                let name = name.rsplit('/').next().unwrap_or_default();
                points.entry(n).or_default().insert(name, text);
            }
            name => others.push((name, text)),
        }
    }
    let mut rest = rest.context("no picture")?;
    for (name, text) in others {
        match name.split('/').next().unwrap_or_default() {
            "docs" => picture.docs = shared(&text)?,
            "ids" => {
                let ids: Vec<(u64, String)> = serde_json::from_str(&text)?;
                picture.ids = ids.into_iter().map(|(seq, id)| (id, seq)).collect();
            }
            "stored" => picture.stored = serde_json::from_str(&text)?,
            "days" => {
                picture.days = serde_json::from_str(&text)?;
                days = Some(text);
            }
            "work" => picture.work.extend(shared(&text)?),
            "threads" => picture.threads.extend(shared(&text)?),
            other => anyhow::bail!("unknown section {other}"),
        }
    }
    let mut days = days.context("no days")?;
    picture.saved = picture.entries;
    picture.saved_through = picture.through;
    let mut before: Vec<late::Point> = Vec::new();
    for texts in points.into_values().rev() {
        let text = |name: &str| texts.get(name).with_context(|| format!("no point {name}"));
        let newer = before.last().map_or(&picture, |point| &point.picture);
        rest = unpatch(text("rest")?, &rest)?;
        days = unpatch(text("days")?, &days)?;
        let mut old: Picture = serde_json::from_str(&rest)?;
        old.days = serde_json::from_str(&days)?;
        old.work = serde_json::from_str::<Changed<_, _>>(text("work")?)?.from(&newer.work);
        old.threads = serde_json::from_str::<Changed<_, _>>(text("threads")?)?.from(&newer.threads);
        old.docs = serde_json::from_str::<Changed<_, _>>(text("docs")?)?.from(&newer.docs);
        old.saved = old.entries;
        old.saved_through = old.through;
        let (link, place) = serde_json::from_str(text("link")?)?;
        before.push(late::Point {
            link,
            place,
            picture: old,
        });
    }
    before.reverse();
    picture.points = before;
    Ok(picture)
}

fn shared<K, V>(text: &str) -> Result<BTreeMap<K, Arc<V>>>
where
    K: serde::de::DeserializeOwned + Ord,
    V: serde::de::DeserializeOwned,
{
    let rows: Vec<(K, V)> = serde_json::from_str(text)?;
    Ok(rows.into_iter().map(|(k, v)| (k, Arc::new(v))).collect())
}

/// A map whose key is no string, as a list of pairs.
pub(super) mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(map)
    }
    pub fn deserialize<'de, K, V, D>(d: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Vec::<(K, V)>::deserialize(d)?.into_iter().collect())
    }
}

/// [`pairs`] of maps that are such maps themselves.
pub(super) mod nested {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    type Maps<A, K, V> = BTreeMap<A, BTreeMap<K, V>>;

    pub fn serialize<A: Serialize, K: Serialize, V: Serialize, S: Serializer>(
        maps: &Maps<A, K, V>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(maps.iter().map(|(a, m)| (a, m.iter().collect::<Vec<_>>())))
    }
    pub fn deserialize<'de, A, K, V, D>(d: D) -> Result<Maps<A, K, V>, D::Error>
    where
        A: Deserialize<'de> + Ord,
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let maps = Vec::<(A, Vec<(K, V)>)>::deserialize(d)?;
        Ok(maps
            .into_iter()
            .map(|(a, m)| (a, m.into_iter().collect()))
            .collect())
    }
}

/// A value that may be missing, as a list. A null is a value here, which
/// serde reads back as none.
pub(super) mod one {
    use serde::{Deserialize, Deserializer, Serializer};
    use serde_json::Value;

    pub fn serialize<S: Serializer>(v: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        Ok(Vec::<Value>::deserialize(d)?.pop())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_text_is_cut_between_characters_and_joins_again() {
        // The first cut would fall inside a character.
        let text = format!("x{}", "\u{e9}".repeat(PART_BYTES));
        let parts = pieces(&text);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.len() <= PART_BYTES));
        assert!(parts.concat() == text);
        assert_eq!(pieces(""), [""]);
    }

    /// A picture of `issues` tasks and then `points` points, each with 20 events of other
    /// tasks after it.
    async fn with_points(issues: u64, points: u64) -> Picture {
        let (bus, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let ctx = Ctx {
            unit: "state".into(),
            hub: Arc::new(bus.connect("state")),
        };
        let issue = include_str!(
            "../../../contracts/forge/evt.forge.issue.v1.examples/ok/opened-with-text.json"
        );
        let review = include_str!(
            "../../../contracts/forge/evt.forge.review.v1.examples/ok/changes-with-text.json"
        );
        let p = Projector::saving_every(u64::MAX);
        let mut seq = 0;
        let mut give = async |text: &str, of: &str, n: u64| {
            seq += 1;
            let mut v: Value = serde_json::from_str(text).unwrap();
            v["env"]["id"] = json!(format!("event-{seq}"));
            v["env"]["about"] = json!({"repo":"demo", of: n});
            if of == "issue" {
                v["body"]["number"] = json!(n);
                // Nothing here compresses well.
                v["body"]["title"] = json!(digest(&format!("{n} {seq}")));
                v["body"]["body"] = json!(digest(&format!("{seq}")).repeat(3));
            } else {
                v["env"]["about"]["head"] = json!("a".repeat(40));
            }
            let wire = serde_json::to_vec(&v).unwrap();
            let msg = Message::decode(&wire, Place::new(EVENTS, seq)).unwrap();
            assert_eq!(p.handle(&ctx, &msg).await, Handled::Done);
        };
        for n in 1..=issues {
            give(issue, "issue", n).await;
        }
        for point in 1..=points {
            give(review, "pr", 1_000_000 + point).await;
            for n in 1..=20 {
                give(issue, "issue", point * 31 % issues + n).await;
            }
        }
        p.0.slot.lock().await.take().unwrap()
    }

    async fn packed(picture: &Picture) -> (Vec<Section>, BTreeMap<String, u64>, Picture) {
        let (held, fold) = (Held::default(), Fold("a".into()));
        let reading = Reading::default();
        let (packed, _) = fit(picture, &fold, &held, false, &reading).await.unwrap();
        let placed = place(&fold, &packed, &held);
        let stored = placed.changed.iter();
        let texts = stored.map(|(slot, data)| (slot.as_str(), expand(data).unwrap()));
        let joined = join(&placed.sections, &texts.collect()).unwrap();
        (placed.sections, placed.sizes, joined)
    }

    #[tokio::test]
    async fn a_saved_point_has_only_what_changed_and_reads_back_shared() {
        let picture = with_points(600, 3).await;
        assert_eq!(picture.points.len(), 3);
        let (sections, sizes, joined) = packed(&picture).await;
        let bytes = |of: &dyn Fn(&str) -> bool| -> u64 {
            let slots: BTreeSet<_> = sections
                .iter()
                .filter(|section| of(&section.name))
                .flat_map(|section| &section.parts)
                .collect();
            slots.into_iter().map(|slot| sizes[slot]).sum()
        };
        let own = bytes(&|name| point_of(name).is_none());
        for n in 0..3 {
            let point = bytes(&|name| point_of(name) == Some(n));
            assert!(point * 8 < own, "point {n}: {point} of {own}");
        }

        let text = |v: &Picture| {
            let value = (v, &v.days, &v.stored, &v.ids);
            serde_json::to_string(&value).unwrap()
        };
        let rows = |v: &Picture| {
            let work: Vec<_> = v.work.iter().collect();
            let threads: Vec<_> = v.threads.iter().collect();
            let work = work.iter().map(|(t, w)| (t, w.as_ref()));
            let threads = threads.iter().map(|(t, w)| (t, w.as_ref()));
            serde_json::to_string(&(work.collect::<Vec<_>>(), threads.collect::<Vec<_>>())).unwrap()
        };
        assert!(text(&joined) == text(&picture) && rows(&joined) == rows(&picture));
        assert_eq!(joined.points.len(), 3);
        for (new, old) in joined.points.iter().zip(&picture.points) {
            assert!(new.link == old.link && new.place == old.place);
            let (new, old) = (&new.picture, &old.picture);
            assert!(text(new) == text(old) && rows(new) == rows(old));
            // Of the documents that differ between any two, each has the one of its time.
            for key in joined.docs.keys() {
                assert_eq!(new.docs.get(key), old.docs.get(key), "{key}");
            }
            let shared = |(task, work): (&Task, &Arc<tasks::Work>)| {
                joined.work.get(task).is_some_and(|w| Arc::ptr_eq(w, work))
            };
            let count = new.work.iter().filter(|row| shared(*row)).count();
            assert!(count >= 540, "{count} tasks are shared");
        }
    }

    #[tokio::test]
    async fn a_document_that_only_the_oldest_point_lacks_does_not_cost_the_newer_one() {
        let large: String = (0..5_000).map(|n| digest(&n.to_string())).collect();
        let large = BTreeMap::from([("doc.state.task.large".to_owned(), Arc::new(json!(large)))]);
        let of = |docs: &BTreeMap<String, Arc<Value>>, place: u64| late::Point {
            link: late::Link::Build(place.to_string()),
            place,
            picture: Picture {
                docs: docs.clone(),
                ..Picture::default()
            },
        };
        let mut picture = Picture {
            docs: large.clone(),
            points: vec![of(&large, 2)],
            ..Picture::default()
        };
        let (held, fold) = (Held::default(), Fold("a".into()));
        let mut reading = Reading::default();
        let (alone, _) = fit(&picture, &fold, &held, false, &reading).await.unwrap();
        reading.policy.picture_bytes = place(&fold, &alone, &held).bytes();
        picture.points.insert(0, of(&BTreeMap::new(), 1));
        let (packed, left_out) = fit(&picture, &fold, &held, false, &reading).await.unwrap();
        assert_eq!(left_out, 1);
        assert_eq!(packed.numbers(), [1].into());
        reading.policy.picture_bytes = 1;
        let why = fit(&picture, &fold, &held, false, &reading)
            .await
            .err()
            .unwrap();
        assert!(
            why.to_string().contains("raise `state.picture_bytes`"),
            "{why}"
        );
    }

    #[tokio::test]
    async fn what_is_left_out_is_not_kept_in_memory() {
        let doc = |n: u64| {
            let text: String = (0..3_000).map(|k| digest(&format!("{n} {k}"))).collect();
            (format!("doc.state.task.{n}"), Arc::new(json!(text)))
        };
        // Each point lacks the documents from its place to 5. Where the oldest goes, so does
        // the first key, and the cuts of the text after it move.
        let points = (1..=5).map(|place| late::Point {
            link: late::Link::Build(place.to_string()),
            place,
            picture: Picture {
                docs: (0..place).chain(6..=9).map(doc).collect(),
                ..Picture::default()
            },
        });
        let picture = Picture {
            docs: (0..=9).map(doc).collect(),
            points: points.collect(),
            ..Picture::default()
        };
        let (held, fold) = (Held::default(), Fold("a".into()));
        let mut packed = Packed::default();
        let reading = Reading::default();
        let texts = split(&picture).unwrap();
        packed.add(texts, &held, &reading).await.unwrap();
        let mut firsts = BTreeSet::new();
        for left_out in 0..=5 {
            let docs = split_docs(&picture, left_out).unwrap();
            packed.add(docs, &held, &reading).await.unwrap();
            let kept: usize = packed.new.values().map(String::len).sum();
            assert_eq!(
                kept as u64,
                place(&fold, &packed, &held).bytes(),
                "{left_out}"
            );
            let docs = packed.sections.iter().find(|(name, _)| name == "docs");
            firsts.extend(docs.map(|(_, parts)| parts[0].clone()));
            packed.leave_out(left_out);
        }
        assert_eq!(firsts.len(), 5, "each has another first part");
    }

    #[tokio::test]
    async fn a_head_that_is_too_large_is_told_from_a_picture_that_is() {
        let task = |n| Task {
            repo: "demo".into(),
            issue: n * GROUP,
        };
        let thread = || Arc::new(thread::Thread::default());
        let picture = Picture {
            threads: (0..8_000).map(|n| (task(n), thread())).collect(),
            ..Picture::default()
        };
        let (held, fold) = (Held::default(), Fold("0123456789abcdef".into()));
        let why = fit(&picture, &fold, &held, false, &Reading::default()).await;
        let why = why.err().unwrap().to_string();
        assert!(why.contains("no setting changes that"), "{why}");
        assert!(!why.contains("picture_bytes"), "{why}");
    }

    #[test]
    fn a_patch_gives_the_text_again_and_is_small_where_little_changed() {
        let newer: String = (0..40_000).map(|n| digest(&format!("{n}"))).collect();
        let old = format!("{}x{}", &newer[..1_000_000], &newer[1_000_100..]);
        for (text, from) in [(&*old, &*newer), (&*old, ""), ("", &*newer), ("", "")] {
            assert!(unpatch(&patch(text, from).unwrap(), from).unwrap() == text);
        }
        let bytes = patch(&old, &newer).unwrap().len();
        assert!(bytes < 1_000, "{bytes}");
    }

    #[test]
    fn a_null_value_is_not_read_back_as_none() {
        #[derive(Serialize, Deserialize)]
        struct Held {
            #[serde(with = "one")]
            v: Option<Value>,
        }
        for v in [None, Some(Value::Null), Some(json!("a"))] {
            let text = serde_json::to_string(&Held { v: v.clone() }).unwrap();
            assert_eq!(serde_json::from_str::<Held>(&text).unwrap().v, v);
        }
    }
}
