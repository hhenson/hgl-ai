//! The picture as it was after some event, so that a restart folds only what
//! came later. It is a copy: where it does not fit the index, the whole index
//! is read again.
//!
//! Each fold has its own, so that a way back to an earlier build finds the
//! picture of that build. `doc.state.picture.head.<fold>` names the parts of
//! one picture in order. A part is named by its digest, so one that did not
//! change is not written again, also where two folds share it, and the head
//! always names whole parts of one save.
use super::*;
use hgl_ai_kit::Revision;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const HEADS: &str = "doc.state.picture.head.";
const PARTS: &str = "doc.state.picture.";
/// Written by the writer just before it lists the stored pictures, and by each save
/// beside it once that is done. So the writer sees whether to list again.
const MARK: &str = "doc.state.picture.mark";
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
        format!("{HEADS}{}", self.0)
    }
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
    sections: Vec<Section>,
}
impl Head {
    /// The keys of its parts.
    fn parts(self) -> impl Iterator<Item = String> {
        let parts = self.sections.into_iter().flat_map(|section| section.parts);
        parts.map(|part| format!("{PARTS}{part}"))
    }
}
#[derive(Serialize, Deserialize)]
struct Section {
    name: String,
    parts: Vec<String>,
}

/// What the writer knows of the saved pictures in the hub. A list makes the hub look
/// through its whole store, so there is one before the first save of a claim, and then
/// only after a save beside the writer.
#[derive(Clone)]
pub(super) struct Listed {
    /// `MARK` as the writer left it before the list. What has a lower revision was
    /// there for the list.
    mark: Revision,
    /// A head was written after the list, so parts of it can be missing here.
    again: bool,
    /// Of the other folds.
    heads: BTreeSet<String>,
    /// The parts that are there. Each with the revision up to which every head that can
    /// rest on it is known: `mark`, or that of the writer's own write.
    parts: BTreeMap<String, Revision>,
    /// Parts whose write may have failed. Each is looked at by its key. With `last` as
    /// it was at that write, or none where the revision before was not known (`knows`).
    unsure: BTreeMap<String, Option<Revision>>,
    /// The last write of this writer here that had an answer. A part has it as `after`:
    /// no two writes without an answer have the same.
    last: Revision,
}
impl Listed {
    fn at(mark: Revision) -> Self {
        Self {
            mark,
            again: false,
            heads: BTreeSet::new(),
            parts: BTreeMap::new(),
            unsure: BTreeMap::new(),
            last: mark,
        }
    }
    async fn read(hub: &dyn Hub, own: &str) -> Result<Self> {
        let mut listed = Self::at(write_mark(hub).await?);
        for key in hub.doc_keys(PARTS).await? {
            if key.starts_with(HEADS) {
                if key != own {
                    listed.heads.insert(key);
                }
            } else if key != MARK {
                listed.parts.insert(key, listed.mark);
            }
        }
        Ok(listed)
    }
    async fn holds(&self, hub: &dyn Hub) -> Result<bool> {
        let mark = hub.doc_get(MARK).await?;
        Ok(!self.again && mark.is_some_and(|doc| doc.revision == self.mark))
    }
    /// Whether no unknown head can rest on the part `key` as `doc` has it.
    async fn knows(&self, hub: &dyn Hub, key: &str, doc: &Doc) -> Result<bool> {
        if doc.revision <= self.mark || self.parts.get(key) == Some(&doc.revision) {
            return Ok(true);
        }
        // Only a write of this writer that had no answer can still be its own.
        let Some(&Some(after)) = self.unsure.get(key) else {
            return Ok(false);
        };
        if doc.value["after"] != after.0 {
            return Ok(false);
        }
        // A build from before can have written the value again as it was. The hub keeps
        // some revisions of a key, so the one that it replaced is then there. That is near
        // `after`. All of them are looked at only for a write of this writer, which came
        // soon after the one before.
        for at in after.0 + 1..doc.revision.0 {
            if hub.doc_get_at(key, Revision(at)).await?.is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }
    async fn put(&mut self, hub: &dyn Hub, key: &str, piece: &str) -> Result<()> {
        loop {
            let old = hub.doc_get(key).await?;
            // Written over the use of an unknown head, it still is that head's part.
            let known = match &old {
                Some(doc) => self.knows(hub, key, doc).await?,
                None => true,
            };
            if let Some(doc) = old.as_ref().filter(|_| known) {
                self.parts.insert(key.to_owned(), doc.revision);
            }
            let after = known.then_some(self.last);
            self.unsure.insert(key.to_owned(), after);
            let value = json!({"text":piece,"after":self.last});
            if let Some(now) = write_over(hub, key, old, value).await? {
                self.last = now;
                let upto = if known { now } else { self.mark };
                self.parts.insert(key.to_owned(), upto);
                self.unsure.remove(key);
                return Ok(());
            }
        }
    }
    fn gone(&mut self, key: &str) {
        self.heads.remove(key);
        self.parts.remove(key);
        self.unsure.remove(key);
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
    let past = past::History::list(hub, reading).await?;
    // Another writer can have added an earlier entry since.
    let another = "the index has another event before the end of the saved picture";
    let fits = past.fits(head.through, head.entries, None).await?;
    if fits == Some(false) {
        return no(another);
    }
    // After a late event some written parts can be obsolete, which only the
    // whole read finds.
    if delivering.is_some() && past.last() != delivering {
        return no("the event comes before others that are folded");
    }
    let Some(mut picture) = load(hub, &head, reading).await? else {
        return no("the saved picture cannot be read");
    };
    if fits.is_none()
        && past
            .fits(head.through, head.entries, Some(&picture))
            .await?
            != Some(true)
    {
        return no(another);
    }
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
    if let Some(at) = late::rewind(&picture, &entries, delivering) {
        let count = picture.entries + entries.len() as u64;
        let compare = picture.compare;
        let from = picture.points[at].place;
        let mut suffix = past.read(from..next, "later events read").await?;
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
        if digest(piece) != part {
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
pub(super) async fn save(hub: &dyn Hub, picture: &mut Picture, reading: &Reading) -> Result<()> {
    // Kept also where the save fails: it says what is not known to be written.
    let mut listed = picture.listed.take();
    let done = save_listed(hub, picture, &mut listed, reading).await;
    picture.listed = listed;
    done
}

async fn save_listed(
    hub: &dyn Hub,
    picture: &Picture,
    listed: &mut Option<Listed>,
    reading: &Reading,
) -> Result<()> {
    // Read before the check of the writer, and there from then on. A writer that
    // takes over later and discards the head makes the write below fail.
    let own = reading.fold.head();
    let (old, revision) = match hub.doc_get(&own).await? {
        Some(doc) => (doc.value, doc.revision),
        None => {
            let mut head = Value::Null;
            discarded(&mut head);
            let revision = hub.doc_create(&own, head.clone()).await?;
            (head, revision)
        }
    };
    // Its parts can be named again as they are. If a writer from before still
    // removes them, it removes this head first: that or the write below fails.
    let head = serde_json::from_value::<Head>(old.clone()).ok();
    let mut kept: BTreeSet<_> = head.into_iter().flat_map(Head::parts).collect();
    check_writer(hub, picture.writer).await?;
    let holds = match &*listed {
        Some(known) => known.holds(hub).await?,
        None => false,
    };
    let listed = match listed {
        Some(known) if holds => known,
        _ => listed.insert(Listed::read(hub, &own).await?),
    };
    kept.retain(|key| listed.parts.contains_key(key));
    // As it was: the first part then comes soon after a write that had its answer, so
    // `Listed::knows` has few revisions to look at.
    let revision = hub.doc_update(&own, old, revision).await?;
    listed.last = revision;
    let (sections, used) = put_parts(hub, picture, &kept, listed, reading).await?;
    let head = serde_json::to_value(Head {
        epoch: picture.epoch.clone(),
        through: picture.through,
        entries: picture.entries,
        compare: false,
        sections,
    })?;
    hub.doc_update(&own, head, revision).await?;
    // A writer of another fold can have taken over and left this head alone.
    if !owns(hub, picture.writer).await? {
        return discard(hub, &reading.fold).await;
    }
    match reclaim(hub, picture, listed, used).await {
        // Another writer took over and uses it. The next save removes the rest.
        Err(e) if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) => Ok(()),
        done => done,
    }
}

/// Write `picture`, folded beside the writer, for the next start of its fold. False:
/// it is not for this one to save, or another write came first. The next round tries
/// again.
///
/// The writer goes on saving its own picture, and removes each part that no head
/// names. So this one's head is set aside first, and then each part is written, also
/// over an equal one: the writer removes none that was written after its list, and one
/// that lists later finds the head and removes that first (`reclaim`). Nothing is
/// removed here. `MARK` is written last, also after a failure: it has the writer list
/// again and remove what is left over.
pub(super) async fn save_beside(
    hub: &dyn Hub,
    picture: &Picture,
    reading: &Reading,
) -> Result<bool> {
    if !is_beside(hub, picture, reading).await? {
        return Ok(false);
    }
    let done = write_beside(hub, picture, reading).await;
    let marked = write_mark(hub).await;
    let done = done?;
    marked?;
    Ok(done)
}

async fn write_beside(hub: &dyn Hub, picture: &Picture, reading: &Reading) -> Result<bool> {
    let own = reading.fold.head();
    let mut head = Value::Null;
    discarded(&mut head);
    let set_aside = match hub.doc_get(&own).await? {
        Some(doc) => hub.doc_update(&own, head, doc.revision).await,
        None => hub.doc_create(&own, head).await,
    };
    let revision = match set_aside {
        Err(HubError::Conflict { .. }) => return Ok(false),
        written => written?,
    };
    let (kept, mut listed) = (BTreeSet::new(), Listed::at(Revision(0)));
    let (sections, _) = put_parts(hub, picture, &kept, &mut listed, reading).await?;
    if !is_beside(hub, picture, reading).await? {
        return Ok(false);
    }
    let head = serde_json::to_value(Head {
        epoch: picture.epoch.clone(),
        through: picture.through,
        entries: picture.entries,
        // The documents in the hub are the writer's.
        compare: true,
        sections,
    })?;
    match hub.doc_update(&own, head, revision).await {
        Err(HubError::Conflict { .. }) => Ok(false),
        written => Ok(written.map(|_| true)?),
    }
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

/// Write the parts of `picture` but those in `kept`. Gives what its head says of
/// them, and their keys. `listed` has each from before its write on.
async fn put_parts(
    hub: &dyn Hub,
    picture: &Picture,
    kept: &BTreeSet<String>,
    listed: &mut Listed,
    reading: &Reading,
) -> Result<(Vec<Section>, BTreeSet<String>)> {
    let mut used = BTreeSet::new();
    let mut sections = Vec::new();
    let texts = split(picture)?;
    let total: usize = texts.iter().map(|(_, text)| pieces(text).len()).sum();
    let mut n = 0;
    for (name, text) in texts {
        let mut parts = Vec::new();
        for piece in pieces(&text) {
            reading.step("parts of the picture saved", n, total).await;
            n += 1;
            let part = digest(piece);
            let key = format!("{PARTS}{part}");
            if !used.contains(&key) && !kept.contains(&key) {
                listed.put(hub, &key, piece).await?;
            }
            used.insert(key);
            parts.push(part);
        }
        sections.push(Section { name, parts });
    }
    Ok((sections, used))
}

/// Write `value` in place of `old`, also over an equal one: a writer from before can be
/// about to remove that, by its revision. None: another write came first.
async fn write_over(
    hub: &dyn Hub,
    key: &str,
    old: Option<Doc>,
    value: Value,
) -> Result<Option<Revision>> {
    let written = match old {
        Some(doc) => hub.doc_update(key, value, doc.revision).await,
        None => hub.doc_create(key, value).await,
    };
    match written {
        Err(HubError::Conflict { .. }) => Ok(None),
        written => Ok(Some(written?)),
    }
}

async fn write_mark(hub: &dyn Hub) -> Result<Revision> {
    loop {
        let old = hub.doc_get(MARK).await?;
        if let Some(now) = write_over(hub, MARK, old, json!({})).await? {
            return Ok(now);
        }
    }
}

/// Remove what neither this picture nor the furthest of the others names. The
/// revisions are read before the check of the writer. So one that takes over
/// later and uses a part has changed its revision, and the removal fails.
///
/// One that saves beside this writer (`save_beside`) can do so unseen, also a build that
/// writes no `MARK`. Each sets its head aside before it writes a part. So a part that was
/// written before the list has its head in the list, and one that another wrote after it
/// stays until the next list.
async fn reclaim(
    hub: &dyn Hub,
    picture: &Picture,
    listed: &mut Listed,
    mut used: BTreeSet<String>,
) -> Result<()> {
    let mut others = Vec::new();
    for key in listed.heads.clone() {
        let Some(doc) = hub.doc_get(&key).await? else {
            listed.gone(&key);
            continue;
        };
        listed.again |= doc.revision > listed.mark;
        // None: it was discarded, or no longer holds.
        let head = serde_json::from_value::<Head>(doc.value)
            .ok()
            .filter(|head| head.epoch == picture.epoch);
        let through = head.as_ref().map(|head| head.through);
        others.push((through, doc.revision, key, head));
    }
    others.sort_by_key(|(through, revision, ..)| (*through, revision.0));
    if let Some((.., head)) = others.pop_if(|(through, ..)| through.is_some()) {
        used.extend(head.into_iter().flat_map(Head::parts));
    }
    // A head goes before its parts, so that none is left without them.
    let mut gone: Vec<_> = others
        .into_iter()
        .map(|(_, at, key, _)| (key, at))
        .collect();
    let there: BTreeSet<_> = listed
        .parts
        .keys()
        .chain(listed.unsure.keys())
        .cloned()
        .collect();
    for key in there.difference(&used) {
        match hub.doc_get(key).await? {
            Some(doc) if listed.knows(hub, key, &doc).await? => {
                gone.push((key.clone(), doc.revision));
            }
            // It is gone, or only the next list can tell whose it is.
            _ => listed.gone(key),
        }
    }
    if !owns(hub, picture.writer).await? {
        return Ok(());
    }
    for (key, revision) in gone {
        hub.doc_delete(&key, revision).await?;
        listed.gone(&key);
    }
    Ok(())
}

/// No start uses the saved picture of `fold` after this. The next save removes
/// its parts.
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
