//! The history: old events in compressed parts, and the newer ones in the index, a key
//! each (docs/DESIGN.md). Nothing here moves an event. [`part`], [`list`] and [`mark`] give what
//! a move writes, so that the format has one place.
//!
//! The mark alone says which parts count. Where the index and a part both have a place, the
//! index counts.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{StreamExt, stream};
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, ops::Range};

/// It names the parts. It is beside the events on purpose: a version that does not know it
/// takes its name for a place, and stops at its start.
pub const MARK: &str = "doc.state.event.moved";
const INDEX: &str = "doc.state.event.";
const PARTS: &str = "doc.state.past.";
const LISTS: &str = "doc.state.past-list.";
/// Of the mark, a directory and a part.
const VERSION: u64 = 1;
const ENCODING: &str = "zstd";
/// A part is written once, and the level hardly changes how fast it is read.
const LEVEL: i32 = 19;

/// An entry of the index as a part keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Moved {
    pub place: u64,
    /// That of its key in the index, from which the part was made.
    pub revision: u64,
    pub at: String,
    pub message: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retried_after: Option<u64>,
}
impl Moved {
    /// None: the entry is pending, and stays in the index.
    pub fn of(doc: &Doc) -> Result<Option<Self>> {
        let place = doc.name.strip_prefix(INDEX).context("no index entry")?;
        let at = doc.value["at"].as_str().map(str::to_owned);
        Ok((doc.value["pending"] != true).then_some(Self {
            place: place.parse()?,
            revision: doc.revision.0,
            at: at.unwrap_or_else(|| utc_stamp(doc.created)),
            message: wire(&doc.value).clone(),
            retried_after: doc.value["retried_after"].as_u64(),
        }))
    }
    fn entry(self) -> Result<Entry> {
        Entry::new(
            self.place,
            &self.message,
            self.at,
            false,
            self.retried_after,
        )
    }
}

/// What the mark says of a part, or of a directory of parts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// `<mark>.<writer>`: the revisions of the mark that the writer had read and of its
    /// claim, so that no two writers give the same.
    pub name: String,
    pub first: u64,
    pub last: u64,
    pub entries: u64,
    pub digest: String,
    /// The places of the records of a `skip` and an `unskip`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skips: Vec<u64>,
    /// The places of the entries that an `unskip` gave again. A start asks for them by the
    /// places that its picture leaves out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retried: Vec<u64>,
    /// Of a directory: how many parts it names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<u64>,
}
impl Row {
    /// The document that it names.
    pub fn key(&self) -> String {
        let under = if self.parts.is_some() { LISTS } else { PARTS };
        format!("{under}{}", self.name)
    }
    fn has(&self, place: u64) -> bool {
        (self.first..=self.last).contains(&place)
    }
    fn in_span(&self, span: &Range<u64>) -> bool {
        self.first < span.end && self.last >= span.start
    }
    fn wrong(&self, why: &str) -> String {
        let (key, first, last) = (self.key(), self.first, self.last);
        format!("{key}, with the events at EVT {first} to {last}, {why}")
    }
    fn of_part(name: &str, digest: String, entries: &[Entry]) -> Option<Self> {
        let place = |e: &Entry| e.msg.place.seq;
        let places = |of: fn(&Entry) -> bool| entries.iter().filter(move |e| of(e)).map(place);
        let rising = entries.is_sorted_by(|a, b| place(a) < place(b));
        rising.then_some(())?;
        Some(Self {
            name: name.into(),
            first: entries.first().map(place)?,
            last: entries.last().map(place)?,
            entries: entries.len() as u64,
            digest,
            skips: places(|e| disposition(&e.msg).is_some()).collect(),
            retried: places(|e| e.retried.is_some()).collect(),
            parts: None,
        })
    }
    fn of_list(name: &str, digest: String, rows: &[Row]) -> Option<Self> {
        (are_sound(rows) && rows.iter().all(|row| row.parts.is_none())).then_some(())?;
        Some(Self {
            name: name.into(),
            first: rows.first()?.first,
            last: rows.last()?.last,
            entries: rows.iter().map(|row| row.entries).sum(),
            digest,
            skips: rows.iter().flat_map(|row| row.skips.clone()).collect(),
            retried: rows.iter().flat_map(|row| row.retried.clone()).collect(),
            parts: Some(rows.len() as u64),
        })
    }
}

fn are_sound(rows: &[Row]) -> bool {
    let sound = |r: &Row| r.first <= r.last && (1..=r.last - r.first + 1).contains(&r.entries);
    rows.iter().all(sound) && rows.is_sorted_by(|a, b| a.last < b.first)
}
fn row_at(rows: &[Row], place: u64) -> Option<&Row> {
    let row = rows.get(rows.partition_point(|row| row.last < place))?;
    row.has(place).then_some(row)
}
fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

/// What a part has before it is compressed: an entry a line.
pub fn lines(entries: &[Moved]) -> Result<String> {
    let mut text = String::new();
    for entry in entries {
        text.push_str(&serde_json::to_string(entry)?);
        text.push('\n');
    }
    Ok(text)
}
/// The document of a part, and its row.
pub fn part(name: &str, entries: &[Moved]) -> Result<(Value, Row)> {
    let data = STANDARD.encode(zstd::bulk::compress(lines(entries)?.as_bytes(), LEVEL)?);
    let read: Result<Vec<_>> = entries.iter().cloned().map(Moved::entry).collect();
    let row = Row::of_part(name, digest(&data), &read?).context("no entries in order")?;
    Ok((json!({"v":VERSION,"encoding":ENCODING,"data":data}), row))
}
/// The document of a directory, and the row that stands for those of its parts.
pub fn list(name: &str, rows: &[Row]) -> Result<(Value, Row)> {
    let text = serde_json::to_string(rows)?;
    let row = Row::of_list(name, digest(&text), rows).context("no parts in order")?;
    Ok((json!({"v":VERSION,"rows":text}), row))
}
/// The mark that names `rows`.
pub fn mark(rows: &[Row]) -> Result<Value> {
    ensure!(are_sound(rows), "no parts in order");
    let through = rows.last().context("no parts")?.last;
    Ok(json!({"v":VERSION,"through":through,"rows":rows}))
}

fn unpack(row: &Row, doc: &Value) -> Result<Vec<Entry>> {
    ensure!(
        doc["v"] == VERSION && doc["encoding"] == ENCODING,
        row.wrong("is of a version that this build does not read")
    );
    let data = text(&doc["data"]);
    let changed = || row.wrong("is not the one that the mark names");
    ensure!(digest(data) == row.digest, changed());
    let bytes = STANDARD.decode(data).with_context(changed)?;
    let bytes = zstd::stream::decode_all(bytes.as_slice()).with_context(changed)?;
    let mut entries = Vec::new();
    for line in bytes.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
        let moved: Moved = serde_json::from_slice(line).with_context(changed)?;
        entries.push(
            moved
                .entry()
                .map_err(|e| anyhow::anyhow!(row.wrong(&format!("has {e}"))))?,
        );
    }
    let found = Row::of_part(&row.name, row.digest.clone(), &entries);
    ensure!(found.as_ref() == Some(row), changed());
    Ok(entries)
}
fn unlist(row: &Row, doc: &Value) -> Result<Vec<Row>> {
    ensure!(
        doc["v"] == VERSION,
        row.wrong("is of a version that this build does not read")
    );
    let list = text(&doc["rows"]);
    let changed = || row.wrong("is not the one that the mark names");
    ensure!(digest(list) == row.digest, changed());
    let rows: Vec<Row> = serde_json::from_str(list).with_context(changed)?;
    let found = Row::of_list(&row.name, row.digest.clone(), &rows);
    ensure!(found.as_ref() == Some(row), changed());
    Ok(rows)
}

type Part = Arc<Vec<Entry>>;
fn entry_in(part: &[Entry], place: u64) -> Option<&Entry> {
    let at = part.binary_search_by_key(&place, |e| e.msg.place.seq);
    at.ok().map(|n| &part[n])
}

/// The last ones opened: one read asks for a part more than once.
#[derive(Default)]
struct Held {
    part: Option<(String, Part)>,
    list: Option<(String, Arc<Vec<Row>>)>,
}

/// The parts, for one read.
pub(super) struct Archive<'a> {
    hub: &'a dyn Hub,
    reading: &'a Reading,
    held: Mutex<Held>,
}
impl<'a> Archive<'a> {
    pub fn new(hub: &'a dyn Hub, reading: &'a Reading) -> Self {
        Self {
            hub,
            reading,
            held: Mutex::default(),
        }
    }
    /// What the mark names now.
    async fn rows(&self) -> Result<Vec<Row>> {
        #[derive(Deserialize)]
        struct Mark {
            through: u64,
            rows: Vec<Row>,
        }
        let Some(doc) = self.hub.doc_get(MARK).await? else {
            return Ok(Vec::new());
        };
        ensure!(
            doc.value["v"] == VERSION,
            "{MARK} is of a version that this build does not read"
        );
        let mark = serde_json::from_value::<Mark>(doc.value).ok();
        let sound = mark.filter(|mark| {
            are_sound(&mark.rows) && mark.rows.last().is_some_and(|row| row.last == mark.through)
        });
        Ok(sound
            .with_context(|| format!("{MARK} cannot be read"))?
            .rows)
    }
    async fn document(&self, row: &Row) -> Result<Value> {
        let doc = self.hub.doc_get(&row.key()).await?;
        Ok(doc.with_context(|| row.wrong("is missing"))?.value)
    }
    async fn part(&self, held: &mut Held, row: &Row) -> Result<Part> {
        if let Some((_, part)) = held.part.as_ref().filter(|(name, _)| *name == row.name) {
            return Ok(part.clone());
        }
        self.reading.turn(self.hub.clock().as_ref()).await;
        let part = Arc::new(unpack(row, &self.document(row).await?)?);
        held.part = Some((row.name.clone(), part.clone()));
        Ok(part)
    }
    async fn list(&self, held: &mut Held, row: &Row) -> Result<Arc<Vec<Row>>> {
        if let Some((_, rows)) = held.list.as_ref().filter(|(name, _)| *name == row.name) {
            return Ok(rows.clone());
        }
        self.reading.turn(self.hub.clock().as_ref()).await;
        let rows = Arc::new(unlist(row, &self.document(row).await?)?);
        held.list = Some((row.name.clone(), rows.clone()));
        Ok(rows)
    }
    /// The entry that a part has at `place`. Ask only after the index has none there: the
    /// mark names a part before a key of it goes.
    pub async fn find(&self, place: u64) -> Result<Option<Entry>> {
        let mut held = self.held.lock().await;
        if let Some((_, part)) = &held.part
            && let Some(entry) = entry_in(part, place)
        {
            return Ok(Some(entry.clone()));
        }
        let rows = self.rows().await?;
        let Some(mut row) = row_at(&rows, place) else {
            return Ok(None);
        };
        let list;
        if row.parts.is_some() {
            list = self.list(&mut held, row).await?;
            let Some(named) = row_at(&list, place) else {
                return Ok(None);
            };
            row = named;
        }
        let part = self.part(&mut held, row).await?;
        Ok(entry_in(&part, place).cloned())
    }
    /// As [`Self::find`], for an event that comes again: none also where the index has it.
    pub async fn moved(&self, place: u64) -> Result<Option<Entry>> {
        if row_at(&self.rows().await?, place).is_none()
            || self.hub.doc_get(&entry_key(place)).await?.is_some()
        {
            return Ok(None);
        }
        self.find(place).await
    }
    /// After which skip an unskip gave the event at `place` again. A part is opened only
    /// where its row says that it did.
    pub async fn retried(&self, place: u64) -> Result<Option<u64>> {
        self.reading.turn(self.hub.clock().as_ref()).await;
        if let Some(entry) = Entry::indexed(self.hub, place).await? {
            return Ok(entry.retried);
        }
        let rows = self.rows().await?;
        let row = row_at(&rows, place).with_context(|| missing(place))?;
        if !row.retried.contains(&place) {
            return Ok(None);
        }
        let entry = self.find(place).await?;
        Ok(entry.with_context(|| missing(place))?.retried)
    }
    async fn entry(&self, place: u64) -> Result<Entry> {
        if let Some(entry) = Entry::indexed(self.hub, place).await? {
            return Ok(entry);
        }
        let entry = self.find(place).await?;
        entry.with_context(|| missing(place))
    }
}
fn missing(place: u64) -> String {
    format!("{} at EVT {place}: missing event", entry_key(place))
}

/// One entry, from the index or else from its part.
pub(super) async fn entry(hub: &dyn Hub, place: u64, reading: &Reading) -> Result<Entry> {
    reading.turn(hub.clock().as_ref()).await;
    Archive::new(hub, reading).entry(place).await
}

/// The index as it was listed, and the parts that the mark named after that.
pub(super) struct History<'a> {
    archive: Archive<'a>,
    /// In order.
    index: Vec<u64>,
    rows: Vec<Row>,
}

enum Ask {
    Key(u64),
    /// One of those after a part. That has the place if the key has gone since the listing.
    Both(u64),
    /// A part, its entries where it is held, and how many of the next keys are of places
    /// that it can have too.
    Part(Box<(Row, Option<Part>)>, usize),
}
enum Got {
    Entry(Box<Entry>),
    Gone(u64),
    Part(Box<(Row, Value)>, usize),
    Held(Part, usize),
}

/// The places of `keys` before `place`, and the others.
fn cut(keys: &[u64], place: u64) -> (&[u64], &[u64]) {
    keys.split_at(keys.partition_point(|&key| key < place))
}

impl<'a> History<'a> {
    /// The hub lists names without values. The mark is read after that: a key that went
    /// before or during the listing is in a part that it names.
    pub async fn list(hub: &'a dyn Hub, reading: &'a Reading) -> Result<Self> {
        let keys = match hub.doc_keys(INDEX).await {
            Err(HubError::Unreachable { .. }) => hub.doc_keys(INDEX).await?,
            result => result?,
        };
        let mut index = Vec::new();
        for key in keys {
            if key != WRITER && key != MARK {
                index.push(key.rsplit('.').next().unwrap().parse()?);
            }
        }
        index.sort_unstable();
        let archive = Archive::new(hub, reading);
        let rows = archive.rows().await?;
        Ok(Self {
            archive,
            index,
            rows,
        })
    }
    /// The events at `places`, in order, which the history is known to have.
    pub fn of(hub: &'a dyn Hub, reading: &'a Reading, places: Vec<u64>) -> Self {
        Self {
            archive: Archive::new(hub, reading),
            index: places,
            rows: Vec::new(),
        }
    }
    pub fn last(&self) -> Option<u64> {
        let moved = self.rows.last().map(|row| row.last);
        self.index.last().copied().max(moved)
    }
    /// The rows, with those of a directory in its place where `opens` takes it.
    async fn rows(&self, opens: impl Fn(&Row) -> bool) -> Result<Vec<Row>> {
        let mut rows = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            if row.parts.is_some() && opens(row) {
                let mut held = self.archive.held.lock().await;
                rows.extend_from_slice(&self.archive.list(&mut held, row).await?);
            } else {
                rows.push(row.clone());
            }
        }
        Ok(rows)
    }

    /// Whether there are `entries` places up to `through`, each counted once. The rows tell
    /// it, and only the part in which `through` lies is opened. None: the index still has
    /// keys among the places of earlier parts, and it takes the picture to tell.
    pub async fn fits(
        &self,
        through: u64,
        entries: u64,
        picture: Option<&Picture>,
    ) -> Result<Option<bool>> {
        let (mut keys, _) = cut(&self.index, through + 1);
        let mut count = 0;
        let mut both = Vec::new();
        for row in self
            .rows(|row| row.has(through) && row.last > through)
            .await?
        {
            if row.first > through {
                break;
            }
            let (before, rest) = cut(keys, row.first);
            let (inside, rest) = cut(rest, row.last + 1);
            keys = rest;
            count += before.len() as u64;
            if row.last > through {
                let mut held = self.archive.held.lock().await;
                let part = self.archive.part(&mut held, &row).await?;
                count += part.partition_point(|e| e.msg.place.seq <= through) as u64;
                let alone = |&&key: &&u64| entry_in(&part, key).is_none();
                count += inside.iter().filter(alone).count() as u64;
            } else {
                count += row.entries;
                if !inside.is_empty() {
                    both.push((row, inside));
                }
            }
        }
        count += keys.len() as u64;
        if both.is_empty() {
            return Ok(Some(count == entries));
        }
        let Some(picture) = picture else {
            return Ok(None);
        };
        // The picture has the place of each event, so those that it has beyond a row's
        // number are in the index alone.
        let mut places: Vec<_> = picture.ids.values().copied().collect();
        places.sort_unstable();
        let alone = |(row, inside): &(Row, &[u64])| {
            let (known, _) = cut(cut(&places, row.first).1, row.last + 1);
            let more = (known.len() as u64).checked_sub(row.entries)?;
            let all = inside.iter().all(|key| known.binary_search(key).is_ok());
            (all && more <= inside.len() as u64).then_some(more)
        };
        if let Some(alone) = both.iter().map(alone).sum::<Option<u64>>()
            && count + alone == entries
        {
            return Ok(Some(true));
        }
        // An ID that came twice has one place there, and a late event has none. Then only
        // the parts tell.
        for (row, inside) in &both {
            count += self.alone(row, inside).await?;
        }
        Ok(Some(count == entries))
    }
    /// How many of `keys` no part of `row` has.
    async fn alone(&self, row: &Row, keys: &[u64]) -> Result<u64> {
        let rows = if row.parts.is_some() {
            unlist(row, &self.archive.document(row).await?)?
        } else {
            vec![row.clone()]
        };
        let mut alone = keys.len();
        for row in &rows {
            let (inside, _) = cut(cut(keys, row.first).1, row.last + 1);
            if !inside.is_empty() {
                let part = unpack(row, &self.archive.document(row).await?)?;
                let both = |&&key: &&u64| entry_in(&part, key).is_some();
                alone -= inside.iter().filter(both).count();
            }
        }
        Ok(alone as u64)
    }

    async fn plan(&self, span: &Range<u64>) -> Result<(Vec<Ask>, usize)> {
        let (mut keys, _) = cut(cut(&self.index, span.start).1, span.end);
        let mut asks = Vec::with_capacity(keys.len());
        let mut total = 0;
        for row in self.rows(|row| row.in_span(span)).await? {
            if !row.in_span(span) {
                continue;
            }
            let (before, rest) = cut(keys, row.first);
            let (inside, rest) = cut(rest, row.last + 1);
            keys = rest;
            asks.extend(before.iter().copied().map(Ask::Key));
            let held = self.archive.held.lock().await;
            let held = held.part.as_ref().filter(|(name, _)| *name == row.name);
            let held = held.map(|(_, part)| part.clone());
            total += before.len();
            total += held.as_ref().map_or(row.entries as usize, |part| {
                let in_span = |e: &&Entry| span.contains(&e.msg.place.seq);
                part.iter().filter(in_span).count()
            });
            asks.push(Ask::Part(Box::new((row, held)), inside.len()));
            asks.extend(inside.iter().copied().map(Ask::Both));
        }
        total += keys.len();
        asks.extend(keys.iter().copied().map(Ask::Key));
        Ok((asks, total))
    }
    /// How many entries there are in `span`. A part that is not open counts as a whole.
    pub async fn len(&self, span: Range<u64>) -> Result<usize> {
        Ok(self.plan(&span).await?.1)
    }
    /// The entries in `span` in the order of their places, each place once.
    pub async fn entries(&self, span: Range<u64>) -> Result<Entries<'_>> {
        let (asks, total) = self.plan(&span).await?;
        let (archive, reading) = (&self.archive, self.archive.reading);
        // One turn after the other: only a read whose turn has come joins the others. A
        // part is unpacked as it is taken, so few are in memory.
        let reads = stream::iter(asks)
            .then(move |ask| async move {
                if !matches!(&ask, Ask::Part(part, _) if part.1.is_some()) {
                    reading.turn(archive.hub.clock().as_ref()).await;
                }
                ask
            })
            .map(move |ask| async move {
                Ok(match ask {
                    Ask::Key(place) => Got::Entry(Box::new(archive.entry(place).await?)),
                    Ask::Both(place) => Entry::indexed(archive.hub, place)
                        .await?
                        .map_or(Got::Gone(place), |entry| Got::Entry(Box::new(entry))),
                    Ask::Part(part, keys) => match *part {
                        (_, Some(held)) => Got::Held(held, keys),
                        (row, None) => {
                            let doc = archive.document(&row).await?;
                            Got::Part(Box::new((row, doc)), keys)
                        }
                    },
                })
            })
            .buffered(reading.policy.index_reads)
            .boxed();
        Ok(Entries {
            reads,
            span,
            total,
            ready: VecDeque::new(),
        })
    }
    pub async fn read(&self, span: Range<u64>, what: &str) -> Result<Vec<Entry>> {
        let reading = self.archive.reading;
        let mut reads = self.entries(span).await?;
        let mut entries = Vec::with_capacity(reads.total);
        reading.step(what, 0, reads.total).await;
        while let Some(entry) = reads.next().await? {
            entries.push(entry);
            reading.step(what, entries.len(), reads.total).await;
        }
        Ok(entries)
    }
}

pub(super) struct Entries<'a> {
    reads: stream::BoxStream<'a, Result<Got>>,
    span: Range<u64>,
    /// As [`History::len`] gives it.
    pub total: usize,
    ready: VecDeque<Entry>,
}
impl Entries<'_> {
    pub async fn next(&mut self) -> Result<Option<Entry>> {
        loop {
            if let Some(entry) = self.ready.pop_front() {
                return Ok(Some(entry));
            }
            let (part, keys) = match self.reads.next().await.transpose()? {
                None => return Ok(None),
                Some(Got::Entry(entry)) => return Ok(Some(*entry)),
                Some(Got::Gone(place)) => anyhow::bail!(missing(place)),
                Some(Got::Part(part, keys)) => (Arc::new(unpack(&part.0, &part.1)?), keys),
                Some(Got::Held(part, keys)) => (part, keys),
            };
            let part = Arc::unwrap_or_clone(part).into_iter();
            let mut merged: BTreeMap<_, _> = part
                .map(|entry| (entry.msg.place.seq, entry))
                .filter(|(place, _)| self.span.contains(place))
                .collect();
            for _ in 0..keys {
                match self.reads.next().await.transpose()? {
                    Some(Got::Entry(entry)) => {
                        merged.insert(entry.msg.place.seq, *entry);
                    }
                    Some(Got::Gone(place)) => {
                        ensure!(merged.contains_key(&place), missing(place));
                    }
                    _ => {}
                }
            }
            self.ready = merged.into_values().collect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    fn event(place: u64) -> Moved {
        let mut message: Value = serde_json::from_str(include_str!(
            "../../../contracts/scheduler/evt.scheduler.tick.v1.examples/ok/slot.json"
        ))
        .unwrap();
        message["env"]["id"] = json!(format!("event-{place}"));
        Moved {
            place,
            revision: place,
            at: "2026-12-31T00:00:00Z".into(),
            message,
            retried_after: None,
        }
    }
    fn spanned(parts: &[Row]) -> (u64, u64) {
        (parts[0].first, parts.last().unwrap().last)
    }

    /// 2,500 parts of two places each, with one place between two of them that no event
    /// has. Two directories name 2,000. The index has the newest ten, one that is also in
    /// a part, and one that only it has among the places of a part.
    async fn archived(hub: &dyn Hub) -> Vec<Row> {
        let mut rows = Vec::new();
        for n in 0..2_500 {
            let entries = [event(4 * n + 1), event(4 * n + 3)];
            let (doc, row) = part(&format!("{n}.1"), &entries).unwrap();
            hub.doc_create(&row.key(), doc).await.unwrap();
            rows.push(row);
        }
        let mut named = Vec::new();
        for (n, rows) in rows[..2_000].chunks(1_000).enumerate() {
            let (doc, row) = list(&format!("{n}.1"), rows).unwrap();
            assert_eq!((row.parts, row.entries), (Some(1_000), 2_000));
            assert_eq!((row.first, row.last), spanned(rows));
            hub.doc_create(&row.key(), doc).await.unwrap();
            named.push(row);
        }
        named.extend_from_slice(&rows[2_000..]);
        hub.doc_create(MARK, mark(&named).unwrap()).await.unwrap();
        for place in (10_001..=10_010).chain([41, 82]) {
            let value = json!({"message":event(place).message});
            hub.doc_create(&entry_key(place), value).await.unwrap();
        }
        rows
    }
    fn places() -> Vec<u64> {
        let mut places: Vec<_> = (0..2_500).flat_map(|n| [4 * n + 1, 4 * n + 3]).collect();
        places.extend((10_001..=10_010).chain([82]));
        places.sort_unstable();
        places
    }

    #[tokio::test]
    async fn two_directories_and_2_500_parts_give_each_place_once() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("state");
        archived(&hub).await;
        let reading = Reading::default();
        let past = History::list(&hub, &reading).await.unwrap();
        let all = places();
        for span in [0..u64::MAX, 2..10_004, 3_999..4_004, 7_990..8_010, 82..83] {
            let read = past.read(span.clone(), "read").await.unwrap();
            let read: Vec<_> = read.iter().map(|e| e.msg.place.seq).collect();
            let wanted = all.iter().copied().filter(|place| span.contains(place));
            assert_eq!(read, wanted.collect::<Vec<_>>(), "{span:?}");
        }
        assert_eq!(past.last(), Some(10_010));
        // One by its place, in a directory, in the mark's own rows and in none.
        let archive = Archive::new(&hub, &reading);
        for (place, known) in [
            (4_001, true),
            (9_001, true),
            (4_002, false),
            (10_011, false),
        ] {
            assert_eq!(archive.find(place).await.unwrap().is_some(), known);
        }
    }

    #[tokio::test]
    async fn a_picture_fits_where_it_covers_each_place_once() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("state");
        archived(&hub).await;
        let reading = Reading::default();
        let past = History::list(&hub, &reading).await.unwrap();
        let all = places();
        let ids = |places: &[u64]| places.iter().map(|&p| (format!("event-{p}"), p)).collect();
        // The ends: between parts, inside one of a directory and of the mark, the last of a
        // directory, and in the index.
        for through in [2_001, 2_003, 4_001, 3_999, 9_001, 9_999, 10_005] {
            let covered = &all[..all.partition_point(|&place| place <= through)];
            let n = covered.len() as u64;
            let mut picture = Picture {
                ids: ids(covered),
                ..Default::default()
            };
            // The keys among the places of earlier parts take the picture to tell.
            assert_eq!(past.fits(through, n, None).await.unwrap(), None);
            for (entries, fits) in [(n, true), (n - 1, false), (n + 1, false)] {
                let told = past.fits(through, entries, Some(&picture)).await.unwrap();
                assert_eq!(told, Some(fits), "{through} {entries}");
            }
            // An ID that came twice: the picture has only the place of the later one.
            picture.ids.remove("event-43");
            let told = past.fits(through, n, Some(&picture)).await.unwrap();
            assert_eq!(told, Some(true), "{through}");
            // A late event, which the picture does not have.
            picture.ids = ids(covered);
            picture.ids.remove("event-82");
            let told = past.fits(through, n - 1, Some(&picture)).await.unwrap();
            assert_eq!(told, Some(false), "{through}");
        }
    }

    #[test]
    fn rows_out_of_order_and_pending_entries_are_refused() {
        let row = |n: u64| part("1.1", &[event(n)]).unwrap().1;
        assert!(part("1.1", &[event(2), event(1)]).is_err());
        assert!(part("1.1", &[]).is_err());
        assert!(mark(&[row(2), row(2)]).is_err() && mark(&[]).is_err());
        let directory = list("1.1", &[row(1)]).unwrap().1;
        assert!(list("2.1", &[directory]).is_err());
        let mut doc = Doc {
            name: entry_key(7),
            value: json!({"message":event(7).message,"at":event(7).at}),
            revision: hgl_ai_kit::Revision(7),
            created: hgl_ai_kit::clock::parse_stamp("20270101T000000Z").unwrap(),
        };
        assert_eq!(Moved::of(&doc).unwrap(), Some(event(7)));
        doc.value["pending"] = json!(true);
        assert_eq!(Moved::of(&doc).unwrap(), None);
    }
}
