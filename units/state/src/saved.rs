//! The picture as it was after some event, so that a restart folds only what
//! came later. It is a copy: where it does not fit the index, the whole index
//! is read again.
//!
//! Each fold has its own, so that a way back to an earlier build finds the
//! picture of that build. `doc.state.picture.head.<fold>` names the parts of one
//! picture in order, with the digest of each. A part is in a numbered slot of its
//! fold, `doc.state.picture.<fold>.<n>`. A part that did not change stays in its
//! slot. One that did goes into a slot that the last head does not name, so the
//! last whole picture can be read until the next head is written. Slots are used
//! again and not removed, so their number does not grow with the saves.
//!
//! `doc.state.picture.folds` says which folds have slots, and how many. So nothing
//! is listed, but once after a build that named a part by its digest, when that build
//! can no longer write.
use super::*;
use hgl_ai_kit::Revision;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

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
// As a string in JSON a part can take twice its size, below the hub's limit.
const PART_BYTES: usize = 500 * 1024;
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

/// The events between two saves, and so about the most that a start reads.
pub(super) struct Every(pub u64);
impl Default for Every {
    fn default() -> Self {
        Self(1_000)
    }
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
    /// Of the text in each slot that `sections` name. An earlier build has none: there
    /// the name of a part is its digest.
    #[serde(default)]
    digests: BTreeMap<String, String>,
    sections: Vec<Section>,
}
#[derive(Serialize, Deserialize)]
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

/// Have `fold` in [`FOLDS`] with at least `slots`, and not as gone.
async fn register(hub: &dyn Hub, fold: &Fold, slots: u64) -> Result<()> {
    loop {
        let (mut folds, at) = Folds::read(hub).await?;
        let known = folds.slots.get(&fold.0).is_some_and(|&n| n >= slots);
        if known && !folds.gone.contains_key(&fold.0) {
            return Ok(());
        }
        folds.raise(&fold.0, slots);
        folds.gone.remove(&fold.0);
        if folds.write(hub, Some(at)).await?.is_some() {
            return Ok(());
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
    let no = |why: &str| Ok(Err(why.to_owned()));
    let Some(doc) = hub.doc_get(&reading.fold.head()).await? else {
        return no("no picture of this fold is saved");
    };
    let Ok(head) = serde_json::from_value::<Head>(doc.value) else {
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
    let mut later = places(hub).await?;
    let covered = later.partition_point(|&seq| seq <= head.through);
    // Another writer can have added an earlier entry since.
    if covered as u64 != head.entries {
        return no("the index has another event before the end of the saved picture");
    }
    later.retain(|&seq| before.is_none_or(|limit| seq < limit));
    // After a late event some written parts can be obsolete, which only the
    // whole read finds.
    if delivering.is_some() && later.last().copied() != delivering {
        return no("the event comes before others that are folded");
    }
    let Some(mut picture) = load(hub, &head, reading).await? else {
        return no("the saved picture cannot be read");
    };
    if given_again(hub, &picture, reading).await?.is_some() {
        return no("an unskip gave an event again that the saved picture leaves out");
    }
    picture.compare = head.compare;
    reading.began(format!(
        " from the picture saved at place {} and {} later events",
        head.through,
        later.len() - covered
    ));
    follow(hub, picture, &later, delivering, defer_tail, reading).await
}

/// `picture` with those entries of `later`, the index in order, that come after it, or
/// why the whole index must be read.
pub(super) async fn follow(
    hub: &dyn Hub,
    mut picture: Picture,
    later: &[u64],
    delivering: Option<u64>,
    defer_tail: bool,
    reading: &Reading,
) -> Result<Result<Picture, String>> {
    picture.trim_points(reading.policy.points);
    let covered = later.partition_point(|&seq| seq <= picture.through);
    let tail = &later[covered..];
    let mut entries = read_entries(hub, tail, "later events read", reading).await?;
    let pending_tail = if defer_tail && entries.last().is_some_and(Entry::can_defer) {
        entries
            .pop()
            .map(|entry| (entry.msg.place.seq, entry.msg.env.id))
    } else {
        None
    };
    if let Some(at) = late::rewind(&picture, &entries, delivering) {
        let count = picture.entries + entries.len() as u64;
        let compare = picture.compare;
        let from = picture.points[at].place;
        let start = later.partition_point(|&seq| seq < from);
        let mut suffix =
            read_entries(hub, &later[start..covered], "later events read", reading).await?;
        suffix.append(&mut entries);
        if let Some(mut relinked) =
            late::refold(hub, picture, at, &suffix, delivering, count, reading).await?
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
    while let Some(read) = reads.next().await {
        reading
            .step("parts of the saved picture read", texts.len(), total)
            .await;
        let (part, _, Some(doc)) = read? else {
            return Ok(None);
        };
        let piece = super::text(&doc.value["text"]);
        // In an earlier build's picture the name is the digest.
        if digest(piece) != head.digests.get(part).map_or(part, String::as_str) {
            return Ok(None);
        }
        texts.insert(part, piece.to_owned());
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
    match reclaim(hub, picture, &reading.fold).await {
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
    let last = old
        .as_ref()
        .and_then(|doc| serde_json::from_value::<Head>(doc.value.clone()).ok());
    let last = last.map(|head| head.digests).unwrap_or_default();
    let texts = split(picture)?;
    let Placed {
        sections,
        digests,
        changed,
        slots,
    } = place(fold, &texts, &last);
    // Before the head, so that what is cut short here is found.
    register(hub, fold, slots).await?;
    // As it was, and still of use. A save of this fold that began before can no longer
    // write its head.
    let revision = match old {
        Some(doc) => hub.doc_update(&own, doc.value, doc.revision).await?,
        None => {
            let mut head = Value::Null;
            discarded(&mut head);
            hub.doc_create(&own, head).await?
        }
    };
    let head = serde_json::to_value(Head {
        epoch: picture.epoch.clone(),
        through: picture.through,
        entries: picture.entries,
        // The documents in the hub are then the writer's.
        compare: beside,
        digests,
        sections,
    })?;
    put_parts(hub, &changed, &own, revision, reading).await?;
    if beside && !is_beside(hub, picture, reading).await? {
        return Ok(false);
    }
    hub.doc_update(&own, head, revision).await?;
    Ok(true)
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

/// Where the parts of a picture go.
struct Placed<'a> {
    sections: Vec<Section>,
    digests: BTreeMap<String, String>,
    /// The slots to write.
    changed: Vec<(String, &'a str)>,
    /// One more than the highest of those, or 0.
    slots: u64,
}

/// `last` has the digest of each slot that the last head names. Such a slot keeps its
/// text. Equal texts share one.
fn place<'a>(fold: &Fold, texts: &'a SectionTexts, last: &BTreeMap<String, String>) -> Placed<'a> {
    let mut free = (0..).filter(|&n| !last.contains_key(&fold.slot(n)));
    let held = last.iter().map(|(slot, of)| (of.clone(), slot.clone()));
    let mut at: BTreeMap<String, String> = held.collect();
    let mut placed = Placed {
        sections: Vec::new(),
        digests: BTreeMap::new(),
        changed: Vec::new(),
        slots: 0,
    };
    for (name, text) in texts {
        let mut parts = Vec::new();
        for piece in pieces(text) {
            let digest = digest(piece);
            let slot = at.entry(digest.clone()).or_insert_with(|| {
                let n = free.next().expect("there is always a higher number");
                placed.slots = n + 1;
                placed.changed.push((fold.slot(n), piece));
                fold.slot(n)
            });
            placed.digests.insert(slot.clone(), digest);
            parts.push(slot.clone());
        }
        let name = name.clone();
        placed.sections.push(Section { name, parts });
    }
    placed
}

/// Write each of `changed` into its slot, while the head `own` is at `revision`.
///
/// A program that was replaced can still be in here. Its slots are free by the head that
/// it knew, and the revision of each was read before the check of the head. The program
/// after it writes the head first and reads the revisions then. So one of the two writes
/// of a slot fails: the old program then stops here, and the new one writes again. The
/// same holds against a removal (`retire`), but for a slot that was not there. So the head
/// is looked at again each [`CHECK`], and a removal looks again after [`LATE`].
async fn put_parts(
    hub: &dyn Hub,
    changed: &[(String, &str)],
    own: &str,
    revision: Revision,
    reading: &Reading,
) -> Result<()> {
    let mut there = Vec::new();
    for (slot, _) in changed {
        there.push(revision_of(hub, &format!("{PARTS}{slot}")).await?);
    }
    check_head(hub, own, Some(revision)).await?;
    let now = || hub.clock().now().timestamp();
    let mut checked = now();
    for (n, ((slot, piece), mut at)) in changed.iter().zip(there).enumerate() {
        reading
            .step("parts of the picture saved", n, changed.len())
            .await;
        let key = format!("{PARTS}{slot}");
        if now() >= checked + CHECK {
            // Before the look: that can take long too.
            checked = now();
            check_head(hub, own, Some(revision)).await?;
        }
        while write_at(hub, &key, json!({"text":piece}), at)
            .await?
            .is_none()
        {
            at = revision_of(hub, &key).await?;
            check_head(hub, own, Some(revision)).await?;
        }
    }
    Ok(())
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
async fn reclaim(hub: &dyn Hub, picture: &Picture, own: &Fold) -> Result<()> {
    let (folds, at) = Folds::read(hub).await?;
    let now = hub.clock().now().timestamp();
    let mut others = Vec::new();
    for fold in folds.slots.keys().filter(|fold| **fold != own.0) {
        let doc = hub.doc_get(&head_key(fold)).await?;
        let at = doc.as_ref().map(|doc| doc.revision);
        // None: it was discarded, or no longer holds.
        let head = doc
            .and_then(|doc| serde_json::from_value::<Head>(doc.value).ok())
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
        retire(hub, fold, *at, now).await?;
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
async fn retire(hub: &dyn Hub, fold: &Fold, at: Option<Revision>, now: i64) -> Result<()> {
    let head = fold.head();
    if let Some(at) = at {
        hub.doc_delete(&head, at).await?;
    }
    loop {
        // After the head: a save that ended before that can have added slots.
        let (mut folds, known) = Folds::read(hub).await?;
        let slots = folds.slots.get(&fold.0).copied().unwrap_or(0);
        let mut there = Vec::new();
        for n in 0..slots {
            let key = format!("{PARTS}{}", fold.slot(n));
            if let Some(at) = revision_of(hub, &key).await? {
                there.push((key, at));
            }
        }
        // One that saves this fold again makes the head first.
        check_head(hub, &head, None).await?;
        let none = there.is_empty();
        for (key, at) in there {
            hub.doc_delete(&key, at).await?;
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
    rewrite(hub, &fold.head(), |head| head["compare"] = json!(true)).await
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

type SectionTexts = Vec<(String, Arc<str>)>;

fn split(picture: &Picture) -> Result<SectionTexts> {
    let mut work = BTreeMap::new();
    let mut threads = BTreeMap::new();
    let mut out = split_picture(picture, &mut work, &mut threads)?;
    let stored = serde_json::to_string(&picture.stored)?;
    out.push(("stored".into(), stored.into()));
    // Unchanged documents stay in the hub. For a rewind, retain the values
    // on both sides of each point for keys that changed across any point.
    let mut changed = BTreeSet::new();
    for point in &picture.points {
        let old = &point.picture.docs;
        changed.extend(
            old.keys()
                .chain(picture.docs.keys())
                .filter(|&key| old.get(key) != picture.docs.get(key)),
        );
    }
    let docs = |p: &Picture| {
        let rows: Vec<_> = changed
            .iter()
            .filter_map(|&key| p.docs.get(key).map(|doc| (key, doc.as_ref())))
            .collect();
        serde_json::to_string(&rows)
    };
    if !picture.points.is_empty() {
        out.push(("docs".into(), docs(picture)?.into()));
    }
    for (n, point) in picture.points.iter().enumerate() {
        let prefix = format!("point/{n}");
        out.push((
            format!("{prefix}/link"),
            serde_json::to_string(&(&point.link, point.place))?.into(),
        ));
        out.push((format!("{prefix}/docs"), docs(&point.picture)?.into()));
        for (name, text) in split_picture(&point.picture, &mut work, &mut threads)? {
            out.push((format!("{prefix}/{name}"), text));
        }
    }
    Ok(out)
}

fn split_picture<'a>(
    picture: &'a Picture,
    work: &mut WrittenGroups<'a, tasks::Work>,
    threads: &mut WrittenGroups<'a, thread::Thread>,
) -> Result<SectionTexts> {
    let mut ids: Vec<_> = picture.ids.iter().map(|(id, seq)| (seq, id)).collect();
    // By place, so that a later event changes only the last part.
    ids.sort_unstable();
    let mut out: SectionTexts = vec![
        ("rest".to_owned(), serde_json::to_string(picture)?.into()),
        ("ids".to_owned(), serde_json::to_string(&ids)?.into()),
        (
            "days".to_owned(),
            serde_json::to_string(&picture.days)?.into(),
        ),
    ];
    groups("work", &picture.work, work, &mut out)?;
    groups("threads", &picture.threads, threads, &mut out)?;
    Ok(out)
}
type GroupRows<'a, T> = Vec<(&'a Task, &'a Arc<T>)>;
type WrittenGroups<'a, T> = BTreeMap<(&'a str, u64), (GroupRows<'a, T>, Arc<str>)>;

fn groups<'a, T: Serialize>(
    kind: &str,
    of: &'a BTreeMap<Task, Arc<T>>,
    written: &mut WrittenGroups<'a, T>,
    out: &mut SectionTexts,
) -> Result<()> {
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (task, v) in of {
        let group = (task.repo.as_str(), task.issue / GROUP);
        groups.entry(group).or_default().push((task, v));
    }
    for ((repo, n), rows) in groups {
        let same = written.get(&(repo, n)).filter(|(previous, _)| {
            previous.len() == rows.len()
                && previous
                    .iter()
                    .zip(&rows)
                    .all(|((old, a), (new, b))| old == new && Arc::ptr_eq(a, b))
        });
        let text = if let Some((_, text)) = same {
            Arc::clone(text)
        } else {
            let values: Vec<_> = rows
                .iter()
                .map(|(task, value)| (*task, value.as_ref()))
                .collect();
            let text: Arc<str> = serde_json::to_string(&values)?.into();
            written.insert((repo, n), (rows, Arc::clone(&text)));
            text
        };
        out.push((format!("{kind}/{repo}/{n}"), text));
    }
    Ok(())
}

// Equal part lists describe the same complete section. Decode work and
// thread groups once and share their rows between the main picture and points.
type Rows<T> = Vec<(Task, Arc<T>)>;

#[derive(Default)]
struct Groups<'a> {
    work: BTreeMap<&'a [String], Rows<tasks::Work>>,
    threads: BTreeMap<&'a [String], Rows<thread::Thread>>,
}

fn join(sections: &[Section], texts: &BTreeMap<&str, String>) -> Result<Picture> {
    let mut base = Vec::new();
    let mut points: BTreeMap<usize, Vec<_>> = BTreeMap::new();
    for section in sections {
        let parts = section.parts.as_slice();
        if let Some(point) = section.name.strip_prefix("point/") {
            let (n, name) = point.split_once('/').context("invalid point section")?;
            points.entry(n.parse()?).or_default().push((name, parts));
        } else {
            base.push((section.name.as_str(), parts));
        }
    }
    let mut groups = Groups::default();
    let mut picture = join_picture(&base, texts, &mut groups)?;
    for parts in points.into_values() {
        let link_parts = parts.iter().find(|(name, _)| *name == "link");
        let link_text = section_text(link_parts.context("no point link")?.1, texts);
        let (link, place) = serde_json::from_str(&link_text)?;
        let point = late::Point {
            link,
            place,
            picture: join_picture(&parts, texts, &mut groups)?,
        };
        picture.points.push(point);
    }
    Ok(picture)
}

fn section_text(parts: &[String], texts: &BTreeMap<&str, String>) -> String {
    parts
        .iter()
        .map(|part| texts[part.as_str()].as_str())
        .collect()
}

fn shared_rows<'a, T: serde::de::DeserializeOwned>(
    parts: &'a [String],
    texts: &BTreeMap<&str, String>,
    cache: &mut BTreeMap<&'a [String], Rows<T>>,
    to: &mut BTreeMap<Task, Arc<T>>,
) -> Result<()> {
    use std::collections::btree_map::Entry;

    let rows = match cache.entry(parts) {
        Entry::Occupied(rows) => rows.into_mut(),
        Entry::Vacant(slot) => {
            let rows: Vec<(Task, T)> = serde_json::from_str(&section_text(parts, texts))?;
            slot.insert(rows.into_iter().map(|(t, v)| (t, Arc::new(v))).collect())
        }
    };
    to.extend(rows.iter().cloned());
    Ok(())
}

fn join_picture<'a>(
    sections: &[(&str, &'a [String])],
    texts: &BTreeMap<&str, String>,
    groups: &mut Groups<'a>,
) -> Result<Picture> {
    let rest = sections.iter().find(|(name, _)| *name == "rest");
    let mut picture: Picture =
        serde_json::from_str(&section_text(rest.context("no picture")?.1, texts))?;
    for (name, parts) in sections {
        match name.split('/').next().unwrap_or_default() {
            "rest" | "link" => {}
            "docs" => {
                let rows: Vec<(String, Value)> = serde_json::from_str(&section_text(parts, texts))?;
                picture.docs = rows.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
            }
            "ids" => {
                let ids: Vec<(u64, String)> = serde_json::from_str(&section_text(parts, texts))?;
                picture.ids = ids.into_iter().map(|(seq, id)| (id, seq)).collect();
            }
            "stored" => picture.stored = serde_json::from_str(&section_text(parts, texts))?,
            "days" => picture.days = serde_json::from_str(&section_text(parts, texts))?,
            "work" => shared_rows(parts, texts, &mut groups.work, &mut picture.work)?,
            "threads" => shared_rows(parts, texts, &mut groups.threads, &mut picture.threads)?,
            other => anyhow::bail!("unknown section {other}"),
        }
    }
    picture.saved = picture.entries;
    picture.saved_through = picture.through;
    Ok(picture)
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

    #[test]
    fn identical_groups_share_rows_after_loading() {
        let task = Task {
            repo: "demo".into(),
            issue: 17,
        };
        let text = serde_json::to_string(&[(&task, thread::Thread::default())]).unwrap();
        let digest = digest(&text);
        let texts = BTreeMap::from([(digest.as_str(), text)]);
        let first = [digest.clone()];
        let second = [digest.clone()];
        let mut cache = BTreeMap::new();
        let mut current = BTreeMap::new();
        let mut rewind = BTreeMap::new();
        shared_rows::<thread::Thread>(&first, &texts, &mut cache, &mut current).unwrap();
        shared_rows::<thread::Thread>(&second, &texts, &mut cache, &mut rewind).unwrap();
        assert!(Arc::ptr_eq(&current[&task], &rewind[&task]));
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
