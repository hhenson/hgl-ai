//! The history: old events in compressed parts, and the newer ones in the index, a key
//! each (docs/DESIGN.md). Nothing here moves an event. [`part`], [`list`] and [`mark`] give what
//! a move writes, so that the format has one place.
//!
//! The mark alone says which parts count. Where the index and a part both have a place, the
//! index counts, unless its entry is pending: only a finished entry moves, so that one is of
//! a delivery again that was cut short.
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
/// The most that the document of a part has, as JSON.
pub const PART_BYTES: usize = 500 * 1024;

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
    /// The entries that an `unskip` gave again: the place of each, and its `retried_after`.
    /// A start asks for them by the places that its picture leaves out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retried: Vec<(u64, u64)>,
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
    /// Whether it says by itself that it has `place`, one of those that it spans.
    fn proves(&self, place: u64) -> bool {
        place == self.first || place == self.last || self.entries == self.last - self.first + 1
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
        let rising = entries.is_sorted_by(|a, b| place(a) < place(b));
        rising.then_some(())?;
        Some(Self {
            name: name.into(),
            first: entries.first().map(place)?,
            last: entries.last().map(place)?,
            entries: entries.len() as u64,
            digest,
            skips: entries
                .iter()
                .filter(|e| disposition(&e.msg).is_some())
                .map(place)
                .collect(),
            retried: entries
                .iter()
                .filter_map(|e| Some((place(e), e.retried?)))
                .collect(),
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
/// The document of a part, and its row. An error where it is larger than [`PART_BYTES`]: how
/// many events fit depends on their text, so a move then takes fewer.
pub fn part(name: &str, entries: &[Moved]) -> Result<(Value, Row)> {
    let data = STANDARD.encode(zstd::bulk::compress(lines(entries)?.as_bytes(), LEVEL)?);
    let read: Result<Vec<_>> = entries.iter().cloned().map(Moved::entry).collect();
    let row = Row::of_part(name, digest(&data), &read?).context("no entries in order")?;
    let doc = json!({"v":VERSION,"encoding":ENCODING,"data":data});
    let bytes = serde_json::to_vec(&doc)?.len();
    ensure!(
        bytes <= PART_BYTES,
        "a part of {} events has {bytes} bytes, and at most {PART_BYTES} are allowed",
        entries.len()
    );
    Ok((doc, row))
}
/// The document of a directory, and the row that stands for those of its parts.
pub fn list(name: &str, rows: &[Row]) -> Result<(Value, Row)> {
    let text = serde_json::to_string(rows)?;
    let row = Row::of_list(name, digest(&text), rows).context("no parts in order")?;
    Ok((json!({"v":VERSION,"rows":text}), row))
}
/// The mark that names `rows`. Of the places among theirs for which the index has a key,
/// `alone` has those that no part has, and `twice` those that a part has too. Both keep what
/// the mark before had, but for what has moved since.
pub fn mark(rows: Vec<Row>, alone: Vec<u64>, twice: Vec<u64>) -> Result<Value> {
    let through = rows.last().context("no parts")?.last;
    let mark = Mark {
        v: VERSION,
        through,
        rows,
        alone,
        twice,
    };
    ensure!(mark.is_sound(), "no parts or places in order");
    Ok(serde_json::to_value(mark)?)
}

#[derive(Default, Serialize, Deserialize)]
struct Mark {
    v: u64,
    /// The last place that moved.
    through: u64,
    rows: Vec<Row>,
    /// It takes no part to tell what a key of one of these places is. A key among the places
    /// of a part that is in neither list is looked for in the part: a write that began
    /// before the mark was there, or a move that was cut short, leaves such a one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    alone: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    twice: Vec<u64>,
}
impl Mark {
    fn is_sound(&self) -> bool {
        let rising = |places: &[u64]| places.is_sorted_by(|a, b| a < b);
        are_sound(&self.rows)
            && self.rows.last().is_some_and(|row| row.last == self.through)
            && rising(&self.alone)
            && rising(&self.twice)
    }
    fn read(doc: Doc) -> Result<Self> {
        ensure!(
            doc.value["v"] == VERSION,
            "{MARK} is of a version that this build does not read"
        );
        let mark = serde_json::from_value::<Self>(doc.value).ok();
        let sound = mark.filter(Self::is_sound);
        sound.with_context(|| format!("{MARK} cannot be read"))
    }
    /// None: only the directory or the part can tell.
    fn is_alone(&self, place: u64) -> Option<bool> {
        let Some(row) = row_at(&self.rows, place) else {
            return Some(true);
        };
        if self.alone.binary_search(&place).is_ok() {
            return Some(true);
        }
        let twice = row.proves(place) || self.twice.binary_search(&place).is_ok();
        twice.then_some(false)
    }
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
    async fn mark(&self) -> Result<Option<Mark>> {
        self.hub.doc_get(MARK).await?.map(Mark::read).transpose()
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
        let Some(mark) = self.mark().await? else {
            return Ok(None);
        };
        self.find_in(&mut held, &mark, place).await
    }
    async fn find_in(&self, held: &mut Held, mark: &Mark, place: u64) -> Result<Option<Entry>> {
        let Some(row) = self.row(held, mark, place).await? else {
            return Ok(None);
        };
        let part = self.part(held, &row).await?;
        Ok(entry_in(&part, place).cloned())
    }
    /// That of the part that spans `place`.
    async fn row(&self, held: &mut Held, mark: &Mark, place: u64) -> Result<Option<Row>> {
        match row_at(&mark.rows, place) {
            Some(row) if row.parts.is_some() => {
                let list = self.list(held, row).await?;
                Ok(row_at(&list, place).cloned())
            }
            row => Ok(row.cloned()),
        }
    }
    /// Whether a part has `place`. It is opened only where its row does not prove it.
    async fn has(&self, mark: &Mark, place: u64) -> Result<bool> {
        let mut held = self.held.lock().await;
        let Some(row) = self.row(&mut held, mark, place).await? else {
            return Ok(false);
        };
        Ok(row.proves(place) || entry_in(&self.part(&mut held, &row).await?, place).is_some())
    }
    /// What a part has of an event that is delivered again. None: the index has it, or is to
    /// have it alone, which the mark then says before the key is written.
    ///
    /// Only the writer moves events, so this holds for as long as its caller is that. One
    /// that is not, or does not know, asks again once its key is there. A pending key of an
    /// event that has moved goes here.
    pub async fn known(&self, place: u64) -> Result<Option<Entry>> {
        if self.mark().await?.is_none() {
            return Ok(None);
        }
        let index = self.hub.doc_get(&entry_key(place)).await?;
        if index
            .as_ref()
            .is_some_and(|doc| doc.value["pending"] != true)
        {
            return Ok(None);
        }
        let Some(entry) = self.claim(place).await? else {
            return Ok(None);
        };
        if let Some(doc) = index {
            self.hub.doc_delete(&doc.name, doc.revision).await?;
        }
        Ok(Some(entry))
    }
    /// What a part has at `place`. None: no part has it, and the mark, if there is one, now
    /// says that the index alone is to. It says so also of a place after the last that moved:
    /// a move that is under way read an older mark, and so cannot write its own.
    pub async fn claim(&self, place: u64) -> Result<Option<Entry>> {
        loop {
            let Some(doc) = self.hub.doc_get(MARK).await? else {
                return Ok(None);
            };
            let revision = doc.revision;
            let mut mark = Mark::read(doc)?;
            let Err(at) = mark.alone.binary_search(&place) else {
                return Ok(None);
            };
            let mut held = self.held.lock().await;
            if let Some(entry) = self.find_in(&mut held, &mark, place).await? {
                return Ok(Some(entry));
            }
            mark.alone.insert(at, place);
            if self.write(mark, revision).await? {
                return Ok(None);
            }
        }
    }
    /// The index is to have an event again that a part has.
    pub async fn again(&self, place: u64) -> Result<()> {
        loop {
            let doc = self.hub.doc_get(MARK).await?;
            let doc = doc.with_context(|| format!("{MARK} is missing"))?;
            let revision = doc.revision;
            let mut mark = Mark::read(doc)?;
            let Err(at) = mark.twice.binary_search(&place) else {
                return Ok(());
            };
            mark.twice.insert(at, place);
            if self.write(mark, revision).await? {
                return Ok(());
            }
        }
    }
    /// False: the mark has changed since it was read.
    async fn write(&self, mark: Mark, revision: hgl_ai_kit::Revision) -> Result<bool> {
        let value = serde_json::to_value(mark)?;
        match self.hub.doc_update(MARK, value, revision).await {
            Ok(_) => Ok(true),
            Err(HubError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    /// After which skip an unskip gave the event at `place` again. The row tells it of one
    /// that has moved.
    pub async fn retried(&self, place: u64) -> Result<Option<u64>> {
        self.reading.turn(self.hub.clock().as_ref()).await;
        let index = Entry::indexed(self.hub, place).await?;
        if let Some(entry) = index.as_ref().filter(|entry| !entry.pending) {
            return Ok(entry.retried);
        }
        let mark = self.mark().await?;
        let row = mark.as_ref().and_then(|mark| row_at(&mark.rows, place));
        ensure!(index.is_some() || row.is_some(), missing(place));
        let retried = row.and_then(|row| row.retried.iter().find(|(at, _)| *at == place));
        Ok(retried.map(|(_, skip)| *skip))
    }
    async fn entry(&self, place: u64) -> Result<Entry> {
        match Entry::indexed(self.hub, place).await? {
            Some(entry) if !entry.pending => Ok(entry),
            index => {
                let moved = self.find(place).await?;
                moved.or(index).with_context(|| missing(place))
            }
        }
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
    /// Without rows where there is none.
    mark: Mark,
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
        let mut index = Vec::new();
        let mut from = None;
        loop {
            let part = match hub.doc_keys_from(INDEX, from.as_deref()).await {
                Err(HubError::Unreachable { .. }) => {
                    hub.doc_keys_from(INDEX, from.as_deref()).await?
                }
                result => result?,
            };
            for key in part.names {
                if key != WRITER && key != MARK {
                    index.push(key.rsplit('.').next().unwrap().parse()?);
                }
            }
            from = part.next;
            if from.is_none() {
                break;
            }
        }
        index.sort_unstable();
        let archive = Archive::new(hub, reading);
        let mark = archive.mark().await?.unwrap_or_default();
        Ok(Self {
            archive,
            index,
            mark,
        })
    }
    /// The events at `places`, in order, which the history is known to have.
    pub fn of(hub: &'a dyn Hub, reading: &'a Reading, places: Vec<u64>) -> Self {
        Self {
            archive: Archive::new(hub, reading),
            index: places,
            mark: Mark::default(),
        }
    }
    pub fn last(&self) -> Option<u64> {
        let moved = self.mark.rows.last().map(|row| row.last);
        self.index.last().copied().max(moved)
    }
    /// The rows, with those of a directory in its place where `opens` takes it.
    async fn rows(&self, opens: impl Fn(&Row) -> bool) -> Result<Vec<Row>> {
        let mut rows = Vec::with_capacity(self.mark.rows.len());
        for row in &self.mark.rows {
            if row.parts.is_some() && opens(row) {
                let mut held = self.archive.held.lock().await;
                rows.extend_from_slice(&self.archive.list(&mut held, row).await?);
            } else {
                rows.push(row.clone());
            }
        }
        Ok(rows)
    }

    /// How many places there are up to `through`, each counted once. The mark tells it. Only
    /// the part in which `through` lies is opened, and one that spans a key of which neither
    /// the mark nor a row tells.
    pub async fn count(&self, through: u64) -> Result<u64> {
        let mut count = 0;
        for &key in cut(&self.index, through + 1).0 {
            let alone = match self.mark.is_alone(key) {
                Some(alone) => alone,
                None => !self.archive.has(&self.mark, key).await?,
            };
            count += u64::from(alone);
        }
        for row in self
            .rows(|row| row.has(through) && row.last > through)
            .await?
        {
            if row.last <= through {
                count += row.entries;
            } else if row.has(through) {
                let mut held = self.archive.held.lock().await;
                let part = self.archive.part(&mut held, &row).await?;
                count += part.partition_point(|e| e.msg.place.seq <= through) as u64;
            }
        }
        Ok(count)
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
            let twice = |key: &&u64| match self.mark.is_alone(**key) {
                Some(alone) => !alone,
                None => row.proves(**key),
            };
            total += inside.len() - inside.iter().filter(twice).count();
            asks.push(Ask::Part(Box::new((row, held)), inside.len()));
            asks.extend(inside.iter().copied().map(Ask::Both));
        }
        total += keys.len();
        asks.extend(keys.iter().copied().map(Ask::Key));
        Ok((asks, total))
    }
    /// How many entries there are in `span`. Where it ends inside a part that is not held,
    /// all of that part counts, and so does a key of which only a part can tell whether it is
    /// a second copy. So this is the most that there can be.
    pub async fn len(&self, span: Range<u64>) -> Result<usize> {
        Ok(self.plan(&span).await?.1)
    }
    /// The entries in `span` in the order of their places, each place once.
    pub async fn entries(&self, span: Range<u64>) -> Result<Entries<'_>> {
        let (asks, total) = self.plan(&span).await?;
        let (archive, reading) = (&self.archive, self.archive.reading);
        reading.listed(total);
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
                        let place = entry.msg.place.seq;
                        if !(entry.pending && merged.contains_key(&place)) {
                            merged.insert(place, *entry);
                        }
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
    /// has. One has a third. Two directories name 2,000. The index has the newest ten, and
    /// four among the places of the parts. 41 and 203 are in a part too, and 82 and 202 are
    /// not. The mark tells of 82, the row of its part of 41, and only the part of the others.
    async fn archived(hub: &dyn Hub) -> Vec<Row> {
        let mut rows = Vec::new();
        for n in 0..2_500 {
            let mut entries = vec![event(4 * n + 1), event(4 * n + 3)];
            if n == 50 {
                entries.push(event(204));
            }
            let (doc, row) = part(&format!("{n}.1"), &entries).unwrap();
            hub.doc_create(&row.key(), doc).await.unwrap();
            rows.push(row);
        }
        let mut named = Vec::new();
        for (n, rows) in rows[..2_000].chunks(1_000).enumerate() {
            let (doc, row) = list(&format!("{n}.1"), rows).unwrap();
            assert_eq!(
                (row.parts, row.entries),
                (Some(1_000), rows.iter().map(|r| r.entries).sum())
            );
            assert_eq!((row.first, row.last), spanned(rows));
            hub.doc_create(&row.key(), doc).await.unwrap();
            named.push(row);
        }
        named.extend_from_slice(&rows[2_000..]);
        let value = mark(named, vec![82], Vec::new()).unwrap();
        hub.doc_create(MARK, value).await.unwrap();
        for place in (10_001..=10_010).chain([41, 82, 202, 203]) {
            let value = json!({"message":event(place).message});
            hub.doc_create(&entry_key(place), value).await.unwrap();
        }
        rows
    }
    fn places() -> Vec<u64> {
        let mut places: Vec<_> = (0..2_500).flat_map(|n| [4 * n + 1, 4 * n + 3]).collect();
        places.extend((10_001..=10_010).chain([82, 202, 204]));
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
            // A part of which it has only one place counts as a whole, and 203 twice.
            let more = past.len(span).await.unwrap() - read.len();
            assert!(more <= 3, "{more}");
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
    async fn each_place_counts_once_whatever_a_picture_says() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("state");
        archived(&hub).await;
        // No part before the end is needed, but for the one of 202 and 203.
        for n in [10, 30] {
            let doc = hub
                .doc_get(&format!("{PARTS}{n}.1"))
                .await
                .unwrap()
                .unwrap();
            hub.doc_delete(&doc.name, doc.revision).await.unwrap();
        }
        let reading = Reading::default();
        let past = History::list(&hub, &reading).await.unwrap();
        let all = places();
        // The ends: between parts, inside one of a directory and of the mark, the last of a
        // directory, and in the index. 41 and 203 are there twice, and 82 and 202 in the index
        // alone.
        for through in [82, 2_001, 2_003, 4_001, 3_999, 9_001, 9_999, 10_005] {
            let covered = all.partition_point(|&place| place <= through) as u64;
            assert_eq!(past.count(through).await.unwrap(), covered, "{through}");
        }
        // So a picture without 43, which came late and then moved, does not fit.
        assert_eq!(past.count(3_999).await.unwrap(), 2_003);
        assert_eq!(past.len(0..u64::MAX).await.unwrap(), all.len() + 1);
        // One that ends inside a missing part needs it, and names it.
        let why = past.count(41).await.unwrap_err().to_string();
        assert!(why.contains(&format!("{PARTS}10.1")), "{why}");
    }

    #[tokio::test]
    async fn the_mark_names_a_place_that_stays_before_its_key_is_there() {
        let (bus, _) = MemoryHub::scripted();
        let hub = bus.connect("state");
        let reading = Reading::default();
        let archive = Archive::new(&hub, &reading);
        // With no mark nothing is written.
        assert!(archive.claim(2).await.unwrap().is_none());
        assert!(archive.known(2).await.unwrap().is_none() && bus.writes().is_empty());
        let (doc, row) = part("0.1", &[event(1), event(5)]).unwrap();
        hub.doc_create(&row.key(), doc).await.unwrap();
        let value = mark(vec![row], Vec::new(), Vec::new()).unwrap();
        hub.doc_create(MARK, value).await.unwrap();
        for place in [3, 2, 3, 6] {
            assert!(archive.known(place).await.unwrap().is_none());
        }
        let mark = hub.doc_get(MARK).await.unwrap().unwrap();
        // The last is for a move that is under way.
        assert_eq!(mark.value["alone"], json!([2, 3, 6]));
        // What a part has is not alone.
        assert!(archive.claim(5).await.unwrap().is_some());
        let same = hub.doc_get(MARK).await.unwrap().unwrap();
        assert_eq!(same.revision, mark.revision);
        // Until the key is there the place does not count.
        let past = History::list(&hub, &reading).await.unwrap();
        assert_eq!(past.count(5).await.unwrap(), 2);
        let value = json!({"message":event(3).message});
        hub.doc_create(&entry_key(3), value).await.unwrap();
        let past = History::list(&hub, &reading).await.unwrap();
        assert_eq!(past.count(5).await.unwrap(), 3);
    }

    #[test]
    fn a_part_is_at_most_as_large_as_it_may_be() {
        // Hex of digests: it does not compress below its half.
        let noise = |n: u64| -> String {
            let digests = (0..2_500).map(|i| digest(&format!("{n} {i}")));
            digests.collect()
        };
        let noisy = |place| {
            let mut entry = event(place);
            entry.message["body"]["noise"] = json!(noise(place));
            entry
        };
        let entries: Vec<_> = (1..=6).map(noisy).collect();
        let (doc, _) = part("1.1", &entries[..3]).unwrap();
        assert!(serde_json::to_vec(&doc).unwrap().len() <= PART_BYTES);
        let why = part("1.1", &entries).unwrap_err().to_string();
        assert!(why.contains("a part of 6 events"), "{why}");
    }

    #[test]
    fn a_run_that_is_too_large_for_a_part_fits_in_halves() {
        let noisy = |place| {
            let mut entry = event(place);
            let noise = (0..10).map(|i| digest(&format!("{place} {i}")));
            entry.message["body"]["noise"] = json!(noise.collect::<String>());
            entry
        };
        let run: Vec<_> = (1..=1_500).map(noisy).collect();
        let why = part("1.1", &run).unwrap_err().to_string();
        assert!(why.contains("a part of 1500 events"), "{why}");
        let (first, rest) = run.split_at(run.len() / 2);
        let halves = [("1.1", first), ("2.1", rest)].map(|(name, half)| {
            let (doc, row) = part(name, half).unwrap();
            assert_eq!(unpack(&row, &doc).unwrap().len(), half.len());
            row
        });
        assert_eq!(spanned(&halves), (1, 1_500));
        mark(halves.to_vec(), Vec::new(), Vec::new()).unwrap();
    }

    #[test]
    fn rows_out_of_order_and_pending_entries_are_refused() {
        let row = |n: u64| part("1.1", &[event(n)]).unwrap().1;
        let mark = |rows: &[Row]| mark(rows.to_vec(), Vec::new(), Vec::new());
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

    struct PagedHub {
        hub: Arc<dyn Hub>,
        page: usize,
        calls: std::sync::Mutex<Vec<(String, Option<String>)>>,
        empty_cursor: Option<String>,
        unreachable_on: std::sync::Mutex<VecDeque<bool>>,
    }

    #[async_trait::async_trait]
    impl Hub for PagedHub {
        fn identity(&self) -> &str {
            self.hub.identity()
        }
        fn host(&self) -> Option<&str> {
            self.hub.host()
        }
        fn clock(&self) -> Arc<dyn hgl_ai_kit::Clock> {
            self.hub.clock()
        }
        async fn publish(
            &self,
            event: hgl_ai_kit::Draft,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
            self.hub.publish(event).await
        }
        async fn send_note(
            &self,
            seat: &str,
            note: hgl_ai_kit::Draft,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
            self.hub.send_note(seat, note).await
        }
        async fn send_note_to(
            &self,
            seat: &hgl_ai_kit::Seat,
            note: hgl_ai_kit::Draft,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
            self.hub.send_note_to(seat, note).await
        }
        async fn request(
            &self,
            request: hgl_ai_kit::Draft,
            until: hgl_ai_kit::Time,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Answer> {
            self.hub.request(request, until).await
        }
        async fn requests(&self, unit: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
            self.hub.requests(unit).await
        }
        async fn pass(
            &self,
            request: &Message,
            host: &str,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
            self.hub.pass(request, host).await
        }
        async fn answer(&self, request: &Message, body: Value) -> hgl_ai_kit::hub::Result<()> {
            self.hub.answer(request, body).await
        }
        async fn consume(
            &self,
            durable: &str,
            filters: &[String],
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
            self.hub.consume(durable, filters).await
        }
        async fn fetch(&self, id: &str) -> hgl_ai_kit::hub::Result<Option<Message>> {
            self.hub.fetch(id).await
        }
        async fn settled(
            &self,
            identity: &str,
            durable: &str,
            place: &hgl_ai_kit::Place,
        ) -> hgl_ai_kit::hub::Result<bool> {
            self.hub.settled(identity, durable, place).await
        }
        async fn doc_get(&self, name: &str) -> hgl_ai_kit::hub::Result<Option<Doc>> {
            self.hub.doc_get(name).await
        }
        async fn doc_get_at(
            &self,
            name: &str,
            revision: hgl_ai_kit::Revision,
        ) -> hgl_ai_kit::hub::Result<Option<Doc>> {
            self.hub.doc_get_at(name, revision).await
        }
        async fn doc_create(
            &self,
            name: &str,
            value: Value,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
            self.hub.doc_create(name, value).await
        }
        async fn doc_update(
            &self,
            name: &str,
            value: Value,
            revision: hgl_ai_kit::Revision,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
            self.hub.doc_update(name, value, revision).await
        }
        async fn doc_watch(&self, name: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revisions> {
            self.hub.doc_watch(name).await
        }
        async fn doc_keys(&self, _prefix: &str) -> hgl_ai_kit::hub::Result<Vec<String>> {
            Err(HubError::Invalid("doc_keys must not be called".into()))
        }
        async fn doc_keys_from(
            &self,
            prefix: &str,
            from: Option<&str>,
        ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::KeyPart> {
            self.calls
                .lock()
                .unwrap()
                .push((prefix.into(), from.map(str::to_owned)));
            if self
                .unreachable_on
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(false)
            {
                return Err(HubError::Unreachable {
                    url: "memory".into(),
                    reason: "listing page timed out".into(),
                });
            }
            let mut keys = self.hub.doc_keys(prefix).await?;
            keys.retain(|name| from.is_none_or(|from| name.as_str() >= from));
            if let Some(cursor) = &self.empty_cursor
                && from == Some(cursor.as_str())
            {
                return Ok(hgl_ai_kit::KeyPart {
                    names: Vec::new(),
                    next: keys.into_iter().next(),
                });
            }
            let next = if keys.len() > self.page {
                let first_rest = keys.split_off(self.page).into_iter().next().unwrap();
                let cursor = self
                    .empty_cursor
                    .as_ref()
                    .filter(|c| {
                        keys.last().is_some_and(|last| last.as_str() < c.as_str())
                            && c.as_str() < first_rest.as_str()
                    })
                    .cloned()
                    .unwrap_or(first_rest);
                Some(cursor)
            } else {
                None
            };
            Ok(hgl_ai_kit::KeyPart { names: keys, next })
        }
    }

    #[tokio::test]
    async fn history_list_pages_index_and_retries_unreachable_per_page() {
        let (bus, _) = MemoryHub::scripted();
        let inner = Arc::new(bus.connect("state"));
        let (doc, row) = part("0.1", &[event(1)]).unwrap();
        inner.doc_create(&row.key(), doc).await.unwrap();
        inner
            .doc_create(MARK, mark(vec![row], Vec::new(), Vec::new()).unwrap())
            .await
            .unwrap();
        inner.doc_create(WRITER, json!({"epoch": 1})).await.unwrap();
        for place in [2, 3, 5, 8, 10] {
            let value = json!({"message": event(place).message});
            inner.doc_create(&entry_key(place), value).await.unwrap();
        }

        // 7 keys total under INDEX (places 2, 3, 5, 8, 10 plus MARK and WRITER),
        // paged 2 at a time:
        // call 1 (from=None) -> Unreachable, retried as call 2 (from=None) -> [2, 3], next=4
        // call 3 (from=4) -> empty intermediate page, next=5
        // call 4 (from=5) -> [5, 8], next=10
        // call 5 (from=10) -> Unreachable, retried as call 6 (from=10) -> [10, MARK], next=WRITER
        // call 7 (from=WRITER) -> [WRITER], next=None
        let paged = PagedHub {
            hub: inner.clone(),
            page: 2,
            calls: std::sync::Mutex::default(),
            empty_cursor: Some(entry_key(4)),
            unreachable_on: std::sync::Mutex::new(VecDeque::from([
                true, false, false, false, true, false, false,
            ])),
        };
        let reading = Reading::default();
        let past = History::list(&paged, &reading).await.unwrap();
        let read: Vec<_> = past
            .read(0..u64::MAX, "read")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.msg.place.seq)
            .collect();
        assert_eq!(read, vec![1, 2, 3, 5, 8, 10]);
        assert_eq!(past.last(), Some(10));
        assert_eq!(
            *paged.calls.lock().unwrap(),
            vec![
                (INDEX.into(), None),
                (INDEX.into(), None),
                (INDEX.into(), Some(entry_key(4))),
                (INDEX.into(), Some(entry_key(5))),
                (INDEX.into(), Some(entry_key(10))),
                (INDEX.into(), Some(entry_key(10))),
                (INDEX.into(), Some(WRITER.into())),
            ]
        );

        // Two consecutive unreachable errors on the same page fail rather than looping.
        let failing = PagedHub {
            hub: inner,
            page: 2,
            calls: std::sync::Mutex::default(),
            empty_cursor: None,
            unreachable_on: std::sync::Mutex::new(VecDeque::from([false, true, true])),
        };
        assert!(History::list(&failing, &reading).await.is_err());
        assert_eq!(
            *failing.calls.lock().unwrap(),
            vec![
                (INDEX.into(), None),
                (INDEX.into(), Some(entry_key(5))),
                (INDEX.into(), Some(entry_key(5))),
            ]
        );
    }
}
