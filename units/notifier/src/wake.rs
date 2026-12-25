//! What wakes the deputy (design/v3/9-chat.md, "What wakes it, later"): the rules' `wakes`
//! rows, the wakes that they make of the events, and their notes.
//!
//! [`RECORD`] holds all of it in one document, so an event is counted, gathered and kept
//! from counting twice in one write. At the stage `instead` it says until when an event
//! waits for the deputy. The item has that time too, and goes out by it alone.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use chrono::{Duration, SubsecRound};
use hgl_ai_kit::{
    Check, Draft, Hub, HubError, Message, Revision, Seat, Time,
    clock::{compact, utc_stamp},
    command::Done,
    hub::{self, nats::MAX_MESSAGE_BYTES, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::{
    item::{Item, PREFIX, QUESTION, Row, short, subject},
    settings::Live,
};

const RULES: &str = "doc.rules.rules";
/// The wakes, by day and row, and those that still gather. This unit's own.
pub const RECORD: &str = "doc.notifier.wakes";
/// What waits for the answer to a note, by the note's id. This unit's own.
const ASKED: &str = "doc.notifier.wake.";
/// How the id of each note of a row at `instead` begins. An answer names it, so it is known
/// for what it is however late it comes, and whatever became of the record or the deputy.
const INSTEAD: &str = "wake-instead-";

/// The ids kept of the events last taken, and of the items that one wake names.
const KEPT: usize = 256;
/// The most bytes of the record. The hub takes a document of 64 KiB more, and refuses a
/// larger one whole.
const MOST_BYTES: usize = MAX_MESSAGE_BYTES;
/// The longest that events are gathered, or wait for the deputy, whatever the rules say.
const MOST_MINUTES: u64 = 24 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Count,
    Beside,
    /// The owner's item waits for the deputy's message, up to `minutes`.
    Instead,
}

/// A row of the rules' `wakes`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct WakeRow {
    #[serde(flatten)]
    pub row: Row,
    pub stage: Stage,
    #[serde(default)]
    pub per_day: u64,
    #[serde(default)]
    pub minutes: u64,
}

impl WakeRow {
    /// For how long an event waits for the deputy.
    fn wait(&self) -> Duration {
        Duration::minutes(self.minutes.min(MOST_MINUTES) as i64)
    }
}

/// Until when an item waits for an answer to the `wake` note `note`.
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    pub note: String,
    pub until: Time,
}

/// The rules' `wakes`, and the deputy's name where there is one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wakes {
    pub rows: Vec<WakeRow>,
    pub gather: u64,
    pub deputy: Option<String>,
}

impl Wakes {
    pub fn of(rules: &Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Section {
            rows: Vec<WakeRow>,
            #[serde(default = "five")]
            gather_minutes: u64,
        }
        fn five() -> u64 {
            5
        }
        let deputy = deputy(rules);
        let Some(section) = rules.get("wakes") else {
            return Ok(Self {
                deputy,
                ..Self::default()
            });
        };
        let section =
            Section::deserialize(section).map_err(|e| format!("the rules' wakes: {e}"))?;
        let mut rows: Vec<WakeRow> = Vec::new();
        for row in section.rows {
            // A row given twice is one: an event counts once for it.
            if !rows
                .iter()
                .any(|r| r.row == row.row && r.stage == row.stage)
            {
                rows.push(row);
            }
        }
        Ok(Self {
            rows,
            gather: section.gather_minutes.min(MOST_MINUTES),
            deputy,
        })
    }

    /// The rows that this event matches. What the deputy itself sent wakes nothing, or its
    /// answer to one wake could be the next.
    fn matching(&self, msg: &Message) -> Vec<&WakeRow> {
        if self
            .deputy
            .as_deref()
            .is_some_and(|name| is_from(msg, name))
        {
            return Vec::new();
        }
        let matches = |r: &&WakeRow| r.row.matches(&msg.env.kind, &msg.body);
        self.rows.iter().filter(matches).collect()
    }
}

/// The seat's name (`doc.rules`, `deputy`). Without the section there is no deputy.
fn deputy(rules: &Value) -> Option<String> {
    let name = rules.get("deputy")?["name"].as_str();
    Some(name.unwrap_or("deputy").to_owned())
}

fn is_from(msg: &Message, control: &str) -> bool {
    matches!(msg.env.from_seat(), Some(Seat::Control { name }) if name == control)
}

/// Whether a row lets this event wait for the deputy. A `p1` never does, whatever it says.
pub(crate) fn may_wait(rules: &Value, msg: &Message) -> bool {
    let Ok(wakes) = Wakes::of(rules) else {
        return false;
    };
    let mut rows = wakes.matching(msg).into_iter();
    msg.body["priority"] != "p1"
        && wakes.deputy.is_some()
        && rows.any(|r| r.stage == Stage::Instead)
}

fn is_message(msg: &Message) -> bool {
    msg.env.kind == QUESTION && msg.body["type"] == "message"
}

/// The id of the note that a message of the deputy to the owner answers, and its text. The
/// bridge wrote the id, and refuses one that the role wrote.
pub(crate) fn answer<'a>(rules: &Value, msg: &'a Message) -> Option<(&'a str, &'a str)> {
    let b = &msg.body;
    let counts = is_message(msg) && b["thread_only"] != true && is_from(msg, &deputy(rules)?);
    counts.then_some(())?;
    Some((b["note"].as_str()?, b["text"].as_str()?))
}

/// Whether `msg` is a message for its thread alone, whatever row of `urgent` names it: it
/// says so, or it answers a note of a row at `instead`. Such an answer goes out above its
/// event or not at all, whoever is the deputy now.
pub(crate) fn is_for_thread(msg: &Message) -> bool {
    let b = &msg.body;
    let answers = b["note"].as_str().is_some_and(|id| id.starts_with(INSTEAD));
    is_message(msg) && (b["thread_only"] == true || answers)
}

/// The event of a wake, as `note.wake.v1` has it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Woke {
    kind: String,
    id: String,
    title: String,
    link: String,
}

/// Where the note of a wake is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Post {
    /// It has none: it is counted only.
    None,
    /// It is sent once the time is over.
    Waits,
    /// What it says is fixed, and it may be out.
    Sending,
    Sent,
}

/// One wake: the first event of a subject, and those that came within the time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Gathering {
    row: Row,
    stage: Stage,
    subject: String,
    /// The first event that its note tells of.
    first: Woke,
    /// How many more events its note tells of.
    more: u64,
    #[serde(with = "compact")]
    at: Time,
    #[serde(with = "compact")]
    until: Time,
    /// When its note goes, where that is before `until`: the deputy has half of the wait at
    /// least. What comes after it is of the same wake.
    #[serde(
        default,
        with = "compact::option",
        skip_serializing_if = "Option::is_none"
    )]
    due: Option<Time>,
    /// The id of its note, fixed before it is sent: sent again, it is the same note.
    note: String,
    post: Post,
    /// The items of its events that are still to name the note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<String>,
    /// Until when the items of `held` wait for the deputy.
    #[serde(
        default,
        with = "compact::option",
        skip_serializing_if = "Option::is_none"
    )]
    hold: Option<Time>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    held: Vec<String>,
}

impl Gathering {
    fn due(&self) -> Time {
        self.due.map_or(self.until, |due| due.min(self.until))
    }
}

/// What a row did on one day (UTC). A row at another stage is another row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Counted {
    #[serde(flatten)]
    row: Row,
    stage: Stage,
    wakes: u64,
    /// The events that these wakes gathered.
    events: u64,
    /// The notes sent.
    notes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Record {
    /// By `YYYYMMDD`: the day of a wake's first event.
    #[serde(default)]
    days: BTreeMap<String, Vec<Counted>>,
    #[serde(default)]
    open: Vec<Gathering>,
    /// The events last taken: one that comes again is not counted again.
    #[serde(default)]
    seen: Vec<String>,
}

fn bytes(v: &impl Serialize) -> usize {
    serde_json::to_vec(v).expect("a record is JSON").len()
}

fn day(t: Time) -> String {
    t.format("%Y%m%d").to_string()
}

/// What health says of a row, or of several that are counted together.
struct Sums {
    today: Option<u64>,
    week: Option<u64>,
    notes: u64,
}

/// An event as the record takes it.
struct Event {
    subject: String,
    woke: Woke,
    at: Time,
    /// The owner has an item of it.
    item: bool,
    /// That item may wait for the deputy.
    waits: bool,
}

impl Record {
    fn row(&self, day: &str, row: &Row, stage: Stage) -> Option<&Counted> {
        let mut rows = self.days.get(day)?.iter();
        rows.find(|c| c.row == *row && c.stage == stage)
    }

    /// The wakes of a row today and since the day `week`, and its notes today. `None` for
    /// a time in which it has no count.
    fn sums(&self, week: &str, today: &str, row: &Row, stage: Stage) -> Sums {
        let days = self.days.range(week.to_owned()..=today.to_owned());
        let counted = days.filter_map(|(day, _)| self.row(day, row, stage));
        let of_today = self.row(today, row, stage);
        Sums {
            today: of_today.map(|c| c.wakes),
            week: counted.map(|c| c.wakes).reduce(|a, b| a + b),
            notes: of_today.map_or(0, |c| c.notes),
        }
    }

    fn row_mut(&mut self, day: String, row: &Row, stage: Stage) -> &mut Counted {
        let rows = self.days.entry(day).or_default();
        let at = rows.iter().position(|c| c.row == *row && c.stage == stage);
        let at = at.unwrap_or_else(|| {
            rows.push(Counted {
                row: row.clone(),
                stage,
                wakes: 0,
                events: 0,
                notes: 0,
            });
            rows.len() - 1
        });
        &mut rows[at]
    }

    /// Take the event for each of `rows`. False: it was taken before.
    fn take(&mut self, event: &Event, rows: &[&WakeRow], wakes: &Wakes, keep: Duration) -> bool {
        if self.seen.contains(&event.woke.id) {
            return false;
        }
        self.seen.push(event.woke.id.clone());
        let over = self.seen.len().saturating_sub(KEPT);
        self.seen.drain(..over);
        for g in &mut self.open {
            if g.hold.is_some_and(|hold| hold <= event.at) {
                g.held.clear();
            }
        }
        // The events come in their order, so nothing more joins one whose time is over. An
        // item that has not come by the time that items are kept does not come.
        self.open.retain(|g| {
            let ended = g.items.is_empty() || g.at < event.at - keep;
            let ended = ended && matches!(g.post, Post::None | Post::Sent);
            !ended || event.at < g.until || !g.held.is_empty()
        });
        let oldest = day(event.at - keep);
        self.days.retain(|day, _| *day >= oldest);
        // Each with its row as the record names it.
        let rows: Vec<(&WakeRow, Row)> = rows.iter().map(|r| (*r, r.row.kept())).collect();
        let joins = |(r, row): &(&WakeRow, Row)| {
            self.open.iter().position(|g| {
                g.row == *row
                    && g.stage == r.stage
                    && g.subject == event.subject
                    && g.at <= event.at
                    && event.at < g.until
            })
        };
        let joins: Vec<Option<usize>> = rows.iter().map(joins).collect();
        // Each row counts the event, and one note at most tells of it: one that is there
        // already, or else that of the first row with room for one.
        let noted = |i: &usize| self.open[*i].post != Post::None;
        let mut free = wakes.deputy.is_some() && !joins.iter().flatten().any(noted);
        let mut told = false;
        for ((r, row), joined) in rows.iter().zip(joins) {
            // The day of a wake is that of its first event.
            let of = day(joined.map_or(event.at, |i| self.open[i].at));
            let due = |g: &&Gathering| {
                g.row == *row
                    && g.stage == r.stage
                    && matches!(g.post, Post::Waits | Post::Sending)
                    && day(g.at) == of
            };
            let due = self.open.iter().filter(due).count() as u64;
            // The notes of a full record's day are no longer known by row: each of them
            // counts for the limit, so that none is passed.
            let others = self.row(&of, &Row::others(&row.event), r.stage);
            let others = others.map_or(0, |c| c.notes);
            let counted = self.row_mut(of, row, r.stage);
            counted.wakes += u64::from(joined.is_none());
            counted.events += 1;
            let room = counted.notes + others + due < r.per_day;
            let waits = free && r.stage != Stage::Count && room;
            free &= !waits;
            let items = if event.item && waits {
                vec![event.woke.id.clone()]
            } else {
                Vec::new()
            };
            // In whole seconds, as the item and the note have it.
            let hold =
                (waits && r.stage == Stage::Instead).then(|| event.at.trunc_subsecs(0) + r.wait());
            let note = match hold {
                Some(_) => format!("{INSTEAD}{}", new_id()),
                None => new_id(),
            };
            let half = hold.map(|_| event.at + r.wait() / 2);
            let held = match hold {
                Some(_) if event.waits => items.clone(),
                _ => Vec::new(),
            };
            let Some(i) = joined else {
                self.open.push(Gathering {
                    row: row.clone(),
                    stage: r.stage,
                    subject: event.subject.clone(),
                    first: event.woke.clone(),
                    more: 0,
                    at: event.at,
                    until: event.at + Duration::minutes(wakes.gather as i64),
                    due: half,
                    note,
                    post: if waits { Post::Waits } else { Post::None },
                    items,
                    hold,
                    held,
                });
                continue;
            };
            let g = &mut self.open[i];
            if waits {
                // Counted only so far, as another row's note told of its events. None tells
                // of this one, so the note begins with it.
                g.first = event.woke.clone();
                (g.more, g.note, g.post, g.items) = (0, note, Post::Waits, items);
                (g.due, g.hold, g.held) = (half, hold, held);
            } else if g.post != Post::None && !told {
                told = true;
                // One that comes after the note is fixed is not in its number, and does not
                // wait: the deputy is not told of it.
                if g.post == Post::Waits {
                    g.more += 1;
                    if event.waits && g.hold.is_some() && g.held.len() < KEPT {
                        g.held.push(event.woke.id.clone());
                    }
                }
                if event.item && g.items.len() < KEPT {
                    g.items.push(event.woke.id.clone());
                }
            }
        }
        true
    }

    /// Until when the item of the event `id` waits, where it does.
    fn hold(&self, id: &str) -> Option<Hold> {
        let mut open = self.open.iter();
        let g = open.find(|g| g.held.iter().any(|held| held == id))?;
        Some(Hold {
            note: g.note.clone(),
            until: g.hold?,
        })
    }

    /// Bring the record down to `most` bytes, where it has more. What still gathers gives
    /// way first: the texts that no note needs any more, then whole gatherings, those whose
    /// note still waits last and the latest of them first. A later event of one that is gone
    /// counts as a new wake. Then the rows of a day are counted together, the oldest day
    /// first, and where that is not enough the oldest days go. Only then do those go whose
    /// note is out and whose items wait for its answer.
    fn fit(&mut self, most: usize) {
        if bytes(self) <= most {
            return;
        }
        for g in &mut self.open {
            if matches!(g.post, Post::None | Post::Sent) {
                g.first.title.clear();
                g.first.link.clear();
            }
        }
        let mut size = bytes(self);
        let asked = |g: &Gathering| g.post == Post::Sent && !g.held.is_empty();
        let (gone, notes) = self.end_early(&mut size, most, |g| !asked(g));
        let mut merged = 0;
        for rows in self.days.values_mut() {
            if size <= most {
                break;
            }
            let (was, number) = (bytes(rows), rows.len());
            merge(rows);
            size = size + bytes(rows) - was;
            merged += usize::from(rows.len() < number);
        }
        let mut days = 0;
        while size > most && self.days.len() > 1 {
            let (day, rows) = self.days.pop_first().expect("there are days");
            // With its colon and its comma.
            size -= bytes(&day) + bytes(&rows) + 2;
            days += 1;
        }
        let (unanswered, _) = self.end_early(&mut size, most, asked);
        let gone = gone + unanswered;
        if gone > 0 || merged > 0 || days > 0 {
            tracing::warn!(
                "{RECORD} is full: {gone} gatherings end early, {notes} of them without their \
                 note and {unanswered} before the answer; the rows of {merged} days are \
                 counted together, and {days} of the oldest days are dropped"
            );
        }
    }

    /// Drop gatherings that `may` go until the record's `size` is `most`: how many went, and
    /// how many of them had a note to send.
    fn end_early(
        &mut self,
        size: &mut usize,
        most: usize,
        may: impl Fn(&Gathering) -> bool,
    ) -> (usize, usize) {
        // One that is being sent stays: its note is still to be counted.
        let mut order: Vec<usize> = (0..self.open.len())
            .filter(|i| self.open[*i].post != Post::Sending && may(&self.open[*i]))
            .collect();
        order.sort_by_key(|i| {
            let g = &self.open[*i];
            let at = g.at.timestamp();
            match g.post {
                Post::None => (0, at),
                Post::Sent if g.items.is_empty() => (1, at),
                Post::Sent => (2, at),
                Post::Waits | Post::Sending => (3, -at),
            }
        });
        let mut gone = BTreeSet::new();
        let mut notes = 0;
        for i in order {
            if *size <= most {
                break;
            }
            // With its comma, which the last one left does not have.
            let comma = usize::from(self.open.len() - gone.len() > 1);
            *size -= bytes(&self.open[i]) + comma;
            notes += usize::from(self.open[i].post == Post::Waits);
            gone.insert(i);
        }
        let mut i = 0;
        self.open.retain(|_| {
            i += 1;
            !gone.contains(&(i - 1))
        });
        (gone.len(), notes)
    }
}

/// Count the rows of one event and stage together. A row that is alone stays as it is.
fn merge(rows: &mut Vec<Counted>) {
    let mut places = BTreeMap::new();
    for c in std::mem::take(rows) {
        let at = *places
            .entry((c.row.event.clone(), c.stage as u8))
            .or_insert(rows.len());
        let Some(all) = rows.get_mut(at) else {
            rows.push(c);
            continue;
        };
        all.row = Row::others(&c.row.event);
        all.wakes += c.wakes;
        all.events += c.events;
        all.notes += c.notes;
    }
}

async fn load(hub: &dyn Hub) -> hub::Result<(Record, Option<Revision>)> {
    let Some(doc) = hub.doc_get(RECORD).await? else {
        return Ok((Record::default(), None));
    };
    let mut record: Record = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{RECORD} is not a record of wakes: {e}")))?;
    // An earlier version wrote long rows and subjects whole.
    for g in &mut record.open {
        g.subject = short(std::mem::take(&mut g.subject));
    }
    let counted = record.days.values_mut().flatten().map(|c| &mut c.row);
    for row in counted.chain(record.open.iter_mut().map(|g| &mut g.row)) {
        *row = row.kept();
    }
    Ok((record, Some(doc.revision)))
}

/// The items of a note at `instead`, and until when they wait. Kept apart from the record,
/// which can be full: a start finds here what an answer is still for.
#[derive(Debug, Serialize, Deserialize)]
struct Asked {
    #[serde(with = "compact")]
    until: Time,
    events: Vec<String>,
}

/// The items that wait for the deputy, by the ids of their events: read at a start. Without
/// this each still goes at its time. What waited until before now is deleted.
pub(crate) async fn holds(hub: &dyn Hub) -> hub::Result<BTreeMap<String, Hold>> {
    let mut holds = BTreeMap::new();
    // Those whose note is not out yet.
    match load(hub).await {
        Ok((record, _)) => {
            let held = record.open.iter().flat_map(|g| &g.held);
            holds.extend(held.filter_map(|id| Some((id.clone(), record.hold(id)?))));
        }
        Err(HubError::Invalid(why)) => tracing::error!("{why}"),
        Err(e) => return Err(e),
    }
    let now = hub.clock().now();
    for name in hub.doc_keys(ASKED).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let asked = match serde_json::from_value::<Asked>(doc.value) {
            Ok(asked) => asked,
            Err(e) => {
                tracing::error!("{name} does not say what waits, left as it is: {e}");
                continue;
            }
        };
        if asked.until <= now {
            match hub.doc_delete(&name, doc.revision).await {
                Ok(()) | Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        let hold = Hold {
            note: name[ASKED.len()..].to_owned(),
            until: asked.until,
        };
        holds.extend(asked.events.into_iter().map(|id| (id, hold.clone())));
    }
    Ok(holds)
}

/// Change the record, unless `change` says that there is nothing to write. This gives the
/// record as the hub then has it: a full one can have lost what `change` put there.
async fn change(hub: &dyn Hub, mut change: impl FnMut(&mut Record) -> bool) -> hub::Result<Record> {
    loop {
        let (mut record, at) = load(hub).await?;
        if !change(&mut record) {
            return Ok(record);
        }
        record.fit(MOST_BYTES);
        let value = to_value(&record).expect("a record is JSON");
        let written = match at {
            Some(at) => hub.doc_update(RECORD, value, at).await,
            None => hub.doc_create(RECORD, value).await,
        };
        match written {
            Ok(_) => return Ok(record),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Counts the wakes and sends their notes.
pub struct Waker {
    pub(crate) hub: Arc<dyn Hub>,
    pub(crate) live: Arc<Live>,
    /// Told of each event taken: a note may be due sooner.
    pub(crate) stir: Arc<tokio::sync::Notify>,
    /// Held while a deferred digest creates its held item before `send` dispatches the note.
    pub(crate) hold_lock: tokio::sync::Mutex<()>,
}

impl Waker {
    /// Take one event, by the rules as they are now. `item`: the owner has it as an item,
    /// which with `waits` may wait for the deputy. Where it is to, this says until when, and
    /// says so again of an event that was taken before.
    pub(crate) async fn take(
        &self,
        rules: &Value,
        msg: &Message,
        item: bool,
        waits: bool,
    ) -> hub::Result<Option<Hold>> {
        // Rows that cannot be read stop nothing. Health shows it.
        let wakes = match Wakes::of(rules) {
            Ok(wakes) => wakes,
            Err(why) => {
                tracing::error!("{why}");
                return Ok(None);
            }
        };
        let rows = wakes.matching(msg);
        if rows.is_empty() {
            return Ok(None);
        }
        let settings = self.live.refresh();
        let now = self.hub.clock().now();
        // As the owner gets it.
        let told = Item::new(msg, &settings, now);
        // A release's message has more lines, and its first is its title.
        let title = told.notification().headline().to_owned();
        let link = match told.link.is_empty() {
            true => format!("{} {}", msg.env.kind, msg.env.id),
            false => told.link,
        };
        let event = Event {
            subject: short(subject(msg)),
            woke: Woke {
                kind: msg.env.kind.clone(),
                id: msg.env.id.clone(),
                title,
                link,
            },
            at: msg.accepted_at().unwrap_or(now),
            item,
            waits,
        };
        let keep = Duration::days(settings.tuning.keep_days.into());
        let taken = change(self.hub.as_ref(), |record| {
            record.take(&event, &rows, &wakes, keep)
        });
        match taken.await {
            Ok(record) => {
                self.stir.notify_one();
                Ok(record.hold(&event.woke.id))
            }
            // Its own record is broken: that is not to stop what goes to the owner.
            Err(HubError::Invalid(why)) => {
                tracing::error!("{why}");
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Send each note once its events are gathered, for as long as the service runs. It
    /// waits for the end of a gathering only: no time by itself wakes the deputy.
    pub(crate) async fn run(&self) {
        let clock = self.hub.clock();
        let mut tried = 0;
        loop {
            let next = match self.pass().await {
                Ok(next) => {
                    tried = 0;
                    next
                }
                Err(e) => {
                    tried += 1;
                    tracing::warn!("a wake of the deputy: {e}; tried again");
                    Some(clock.now() + self.live.refresh().tuning.backoff(tried))
                }
            };
            let due = async {
                match next {
                    Some(at) => clock.until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.stir.notified() => {}
                () = due => {}
            }
        }
    }

    /// Send what is due, let the items name their notes, and say when the next is due.
    async fn pass(&self) -> hub::Result<Option<Time>> {
        let hub = self.hub.as_ref();
        let (record, _) = load(hub).await?;
        let now = hub.clock().now();
        for g in &record.open {
            if g.post == Post::Sending || (g.post == Post::Waits && g.due() <= now) {
                self.send(&g.note).await?;
            }
        }
        // Read again: also an event that joined a wake after its note went.
        let (record, _) = load(hub).await?;
        for g in &record.open {
            if g.post == Post::Sent && !g.items.is_empty() {
                let mut named = Vec::new();
                for id in &g.items {
                    if mark(hub, id, &g.note).await? {
                        named.push(id);
                    }
                }
                if named.is_empty() {
                    continue;
                }
                change(hub, |record| {
                    let mut open = record.open.iter_mut();
                    let Some(o) = open.find(|o| o.note == g.note) else {
                        return false;
                    };
                    o.items.retain(|id| !named.contains(&id));
                    true
                })
                .await?;
            }
        }
        let waits = record.open.iter().filter(|g| g.post == Post::Waits);
        Ok(waits.map(Gathering::due).min())
    }

    /// Fix what the note `id` says, send it, and record that.
    async fn send(&self, id: &str) -> hub::Result<()> {
        drop(self.hold_lock.lock().await);
        let hub = self.hub.as_ref();
        let mut fixed = None;
        change(hub, |record| {
            let g = record.open.iter_mut().find(|g| g.note == id);
            let Some(g) = g.filter(|g| matches!(g.post, Post::Waits | Post::Sending)) else {
                fixed = None;
                return false;
            };
            let first = g.post == Post::Waits;
            g.post = Post::Sending;
            fixed = Some(g.clone());
            first
        })
        .await?;
        let Some(g) = fixed else {
            return Ok(());
        };
        let rules = hub.doc_get(RULES).await?;
        let sent = match rules.and_then(|r| deputy(&r.value)) {
            None => false,
            Some(name) => {
                // `beside` where nothing waits, or no longer: no event is held back.
                let now = hub.clock().now();
                let until = match g.hold.filter(|t| *t > now) {
                    Some(t) if any_waits(hub, &g.held, t).await? => Some(t),
                    _ => None,
                };
                if let Some(until) = until {
                    // Before the note is out. Sent again, it says the same.
                    let events = g.held.clone();
                    let asked = to_value(Asked { until, events }).expect("it is JSON");
                    match hub.doc_create(&format!("{ASKED}{id}"), asked).await {
                        Ok(_) | Err(HubError::Conflict { .. }) => {}
                        Err(e) => return Err(e),
                    }
                }
                let mut body = match until {
                    Some(t) => json!({ "event": g.first, "stage": Stage::Instead,
                        "until": utc_stamp(t) }),
                    None => json!({ "event": g.first, "stage": Stage::Beside }),
                };
                if g.more > 0 {
                    body["more"] = json!(g.more);
                }
                let note = Draft::new("note.wake", body).id(id);
                match hub.send_note_to(&Seat::Control { name }, note).await {
                    Ok(_) => true,
                    // It would be refused again. A lost note is no loss.
                    Err(e @ (HubError::Denied { .. } | HubError::Invalid(_))) => {
                        tracing::error!(note = id, "a wake is not sent: {e}");
                        false
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        change(hub, |record| {
            let mut open = record.open.iter_mut();
            let Some(o) = open.find(|o| o.note == id && o.post == Post::Sending) else {
                return false;
            };
            if sent {
                o.post = Post::Sent;
                record.row_mut(day(g.at), &g.row, g.stage).notes += 1;
            } else {
                o.post = Post::None;
                o.items.clear();
            }
            true
        })
        .await
        .map(drop)
    }

    /// The rows, with what each did today and in the last seven days.
    pub(crate) async fn check(&self, reads: impl Fn(&str) -> bool) -> Check {
        let hub = self.hub.as_ref();
        let fix = "see hgl-ai rules show and hgl-ai notifier wakes";
        let read = async {
            let rules = hub.doc_get(RULES).await.map_err(|e| e.to_string())?;
            let rules = rules.ok_or_else(|| format!("{RULES} is not there"))?;
            let wakes = Wakes::of(&rules.value)?;
            let (record, _) = load(hub).await.map_err(|e| e.to_string())?;
            Ok::<_, String>((wakes, record))
        };
        let (wakes, record) = match read.await {
            Ok(read) => read,
            Err(why) => return Check::warn("wakes", why, fix),
        };
        if wakes.rows.is_empty() {
            return Check::ok("wakes", "no row, so no event wakes the deputy");
        }
        let now = hub.clock().now();
        let (today, week) = (day(now), day(now - Duration::days(6)));
        let mut bad = Vec::new();
        let mut shown = Vec::new();
        let mut together = Vec::new();
        for r in &wakes.rows {
            let row = r.row.kept();
            let name = label(&row, r.stage);
            let own = record.sums(&week, &today, &row, r.stage);
            // Of a day that was too full the counts are no longer known by row.
            let others = Row::others(&row.event);
            let all = record.sums(&week, &today, &others, r.stage);
            let count = |own: Option<u64>, all: Option<u64>| {
                let least = if all.is_some() { "at least " } else { "" };
                format!("{least}{}", own.unwrap_or(0))
            };
            let mut line = format!(
                "{name}: {} today, {} in 7 days",
                count(own.today, all.today),
                count(own.week, all.week)
            );
            if r.stage != Stage::Count {
                // As the limit counts them.
                let notes = own.notes + all.notes;
                line += &format!(", {notes} of at most {} notes today", r.per_day);
            }
            shown.push(line);
            let name_of_all = label(&others, r.stage);
            if let Some(in_week) = all.week
                && !together.contains(&name_of_all)
            {
                let (count, notes) = (all.today.unwrap_or(0), all.notes);
                shown.push(format!(
                    "{name_of_all}: {count} today, {in_week} in 7 days, {notes} notes today"
                ));
                bad.push(format!(
                    "{name_of_all} has the counts of several rows, as the record was full"
                ));
                together.push(name_of_all);
            }
            if !reads(&r.row.event) {
                bad.push(format!("{} is not read by this version", r.row.event));
            }
        }
        if wakes.deputy.is_none() && wakes.rows.iter().any(|r| r.stage != Stage::Count) {
            bad.push("the rules have no deputy, so no note is sent".into());
        }
        let shown = shown.join("; ");
        match bad.is_empty() {
            true => Check::ok("wakes", shown),
            false => Check::warn("wakes", format!("{}; {shown}", bad.join("; ")), fix),
        }
    }
}

/// Whether an item of these events still waits until `until`. One that is not written yet
/// does. One can have gone out all the same, where the hub's word on the wait was lost.
async fn any_waits(hub: &dyn Hub, events: &[String], until: Time) -> hub::Result<bool> {
    for id in events {
        let Some(doc) = hub.doc_get(&format!("{PREFIX}{id}")).await? else {
            return Ok(true);
        };
        if serde_json::from_value::<Item>(doc.value).is_ok_and(|item| item.untried(until)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Write the note's id into the item of an event, which the sender may write meanwhile.
/// False: the item is not written yet.
async fn mark(hub: &dyn Hub, id: &str, note: &str) -> hub::Result<bool> {
    let name = format!("{PREFIX}{id}");
    loop {
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(false);
        };
        let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
            return Ok(true);
        };
        if item.wake.as_deref() == Some(note) {
            return Ok(true);
        }
        item.wake = Some(note.to_owned());
        let value = to_value(&item).expect("an item is JSON");
        match hub.doc_update(&name, value, doc.revision).await {
            Ok(_) => return Ok(true),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

/// `evt.deploy.rolled_back host=host-a|host-b (count)`.
fn label(row: &Row, stage: Stage) -> String {
    let stage = match stage {
        Stage::Count => "count",
        Stage::Beside => "beside",
        Stage::Instead => "instead",
    };
    format!("{row} ({stage})")
}

/// `hgl-ai notifier wakes`: each day's wakes by row, the latest day first.
pub async fn show(hub: &dyn Hub) -> hub::Result<Done> {
    let (record, _) = load(hub).await?;
    let mut text = String::new();
    let mut days = Vec::new();
    for (day, rows) in record.days.iter().rev() {
        text += &format!("{day}\n");
        for c in rows {
            text += &format!(
                "  {}: {} wakes of {} events, {} notes sent\n",
                label(&c.row, c.stage),
                c.wakes,
                c.events,
                c.notes
            );
        }
        days.push(json!({ "day": day, "rows": rows }));
    }
    if days.is_empty() {
        text = "no wake is counted yet\n".into();
    }
    Ok(Done::new(json!({ "days": days }), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rows_and_the_deputy_are_read() {
        let rules = json!({
            "deputy": { "name": "aide" },
            "wakes": { "rows": [
                { "event": "evt.a.b", "stage": "count" },
                { "event": "evt.a.b", "stage": "count" },
                { "event": "evt.a.b", "stage": "beside", "per_day": 2 },
                { "event": "evt.a.b", "stage": "instead", "minutes": 9, "per_day": 1 },
            ] },
        });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().map(|r| (r.stage, r.per_day)).collect();
        assert_eq!(
            rows,
            [(Stage::Count, 0), (Stage::Beside, 2), (Stage::Instead, 1)]
        );
        assert_eq!((wakes.gather, wakes.deputy.as_deref()), (5, Some("aide")));
        assert_eq!(Wakes::of(&json!({})), Ok(Wakes::default()));
        let unnamed = Wakes::of(&json!({ "deputy": {} })).unwrap();
        assert_eq!(unnamed.deputy.as_deref(), Some("deputy"));
        for bad in [
            json!([]),
            json!({}),
            json!({ "rows": [{ "event": "evt.a.b" }] }),
            json!({ "rows": [{ "event": "evt.a.b", "stage": "later" }] }),
        ] {
            assert!(Wakes::of(&json!({ "wakes": bad })).is_err());
        }
    }

    /// The record stays small, whatever comes.
    #[test]
    fn the_record_keeps_a_bounded_time_and_number() {
        let rules = json!({ "wakes": { "rows": [{ "event": "evt.a.b", "stage": "count" }] } });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let mut record = Record::default();
        for n in 0..600_i64 {
            let event = Event {
                subject: format!("s-{n}"),
                woke: Woke {
                    kind: "evt.a.b".into(),
                    id: format!("e-{n}"),
                    title: "t".into(),
                    link: "l".into(),
                },
                at: start + Duration::hours(n),
                item: false,
                waits: false,
            };
            assert!(record.take(&event, &rows, &wakes, Duration::days(15)));
            assert!(!record.take(&event, &rows, &wakes, Duration::days(15)));
        }
        assert_eq!((record.seen.len(), record.open.len()), (KEPT, 1));
        assert_eq!(record.days.len(), 16);
        let last = record.days.values().next_back().unwrap();
        assert_eq!((last[0].wakes, last[0].events), (24, 24));
    }

    /// 40 wakes of one day, whose notes all wait.
    fn waiting() -> Record {
        let rules = json!({ "deputy": {}, "wakes": { "gather_minutes": 1440, "rows": [
            { "event": "evt.a.b", "stage": "beside", "per_day": 1000 }] } });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let mut record = Record::default();
        for n in 0..40_i64 {
            let event = Event {
                subject: format!("s-{n}"),
                woke: Woke {
                    kind: "evt.a.b".into(),
                    id: format!("e-{n}"),
                    title: "t".repeat(1000),
                    link: "l".into(),
                },
                at: start + Duration::minutes(n),
                item: true,
                waits: false,
            };
            assert!(record.take(&event, &rows, &wakes, Duration::days(15)));
        }
        record
    }

    #[test]
    fn a_full_record_keeps_its_counts_and_the_notes_that_wait_longest() {
        let mut record = waiting();
        let (days, seen) = (record.days.clone(), record.seen.clone());
        let row = &days["20261218"][0];
        assert_eq!((row.wakes, row.events), (40, 40));
        record.open[39].post = Post::Sending;
        record.open[38].post = Post::None;
        let whole = record.clone();
        record.fit(bytes(&whole));
        assert_eq!(record, whole, "nothing goes while it fits");
        record.fit(20_000);
        assert!(bytes(&record) <= 20_000);
        assert_eq!((&record.days, &record.seen), (&days, &seen));
        // The one that is being sent, and the first of those that wait.
        let (last, first) = record.open.split_last().unwrap();
        assert_eq!(*last, whole.open[39]);
        assert!(first.len() > 5);
        assert_eq!(*first, whole.open[..first.len()]);
    }

    #[test]
    fn what_no_note_needs_goes_first() {
        let mut record = waiting();
        for g in &mut record.open[..30] {
            g.post = Post::None;
            g.items.clear();
        }
        let whole = record.clone();
        // Without the texts of the 30 it fits.
        record.fit(bytes(&whole) - 25_000);
        assert_eq!(record.open.len(), 40);
        assert!(record.open[..30].iter().all(|g| g.first.title.is_empty()));
        assert_eq!(record.open[30..], whole.open[30..]);
        // Then the oldest of the 30 go, and none whose note waits.
        record.fit(bytes(&record) - 1000);
        let left = record.open.len();
        assert!((30..40).contains(&left), "{left}");
        assert_eq!(record.open.last(), whole.open.last());
        assert_eq!(record.open[0].subject, format!("s-{}", 40 - left));
    }

    #[test]
    fn no_more_goes_than_it_takes() {
        let mut record = waiting();
        record.open.truncate(2);
        let g = &mut record.open[0];
        (g.post, g.items) = (Post::None, Vec::new());
        (g.first.title, g.first.link) = (String::new(), String::new());
        let waits = record.open[1].clone();
        // The first and its comma.
        let most = bytes(&record) - bytes(&record.open[0]) - 1;
        record.fit(most);
        assert_eq!(record.open, [waits]);
        assert_eq!(bytes(&record), most);
    }

    /// Those at `instead` whose note is out go last of all: their items are still to name it,
    /// and later events to join them. An event whose gathering did not fit does not wait.
    #[test]
    fn a_full_record_keeps_what_waits_for_an_answer() {
        let rules = json!({ "deputy": {}, "wakes": { "gather_minutes": 1440, "rows": [
            { "event": "evt.a.b", "stage": "instead", "minutes": 1440, "per_day": 1000 }] } });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let mut record = Record::default();
        for n in 0..40_i64 {
            let event = Event {
                subject: format!("s-{n}"),
                woke: Woke {
                    kind: "evt.a.b".into(),
                    id: format!("e-{n}"),
                    title: "t".repeat(1000),
                    link: "l".into(),
                },
                at: start + Duration::minutes(n),
                item: true,
                waits: true,
            };
            assert!(record.take(&event, &rows, &wakes, Duration::days(15)));
        }
        for g in &mut record.open[..20] {
            g.post = Post::Sent;
            g.items.clear();
        }
        record.fit(20_000);
        assert!(bytes(&record) <= 20_000);
        assert!((0..20).all(|n| record.hold(&format!("e-{n}")).is_some()));
        assert_eq!(record.hold("e-39"), None);
        record.fit(5000);
        assert!(bytes(&record) <= 5000);
        assert_eq!(record.hold("e-0"), None);
        assert!(record.hold("e-19").is_some());
    }

    /// More rows in one day than fit: their counts are kept as one, and the notes sent
    /// still count for the limit.
    #[test]
    fn the_rows_of_a_full_day_are_counted_together() {
        let counted = |n: u64| -> Counted {
            let row = json!({ "event": "evt.a.b", "when": { "unit": [format!("u-{n}")] },
                "stage": "beside", "wakes": 1, "events": 2, "notes": u64::from(n < 5) });
            serde_json::from_value(row).unwrap()
        };
        let mut record = Record::default();
        let rows = (0..100).map(counted).collect();
        record.days.insert("20261218".into(), rows);
        record.fit(4000);
        assert!(bytes(&record) <= 4000);
        let rows = &record.days["20261218"];
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].wakes, rows[0].events, rows[0].notes),
            (100, 200, 5)
        );
        for (per_day, post) in [(5, Post::None), (6, Post::Waits)] {
            let rules = json!({ "deputy": {}, "wakes": { "rows": [
                { "event": "evt.a.b", "stage": "beside", "per_day": per_day }] } });
            let wakes = Wakes::of(&rules).unwrap();
            let event = Event {
                subject: "s".into(),
                woke: Woke {
                    kind: "evt.a.b".into(),
                    id: "e".into(),
                    title: "t".into(),
                    link: "l".into(),
                },
                at: "2026-12-18T00:00:00Z".parse().unwrap(),
                item: false,
                waits: false,
            };
            let mut record = record.clone();
            let rows: Vec<_> = wakes.rows.iter().collect();
            assert!(record.take(&event, &rows, &wakes, Duration::days(15)));
            assert_eq!(record.open[0].post, post);
        }
    }

    #[test]
    fn the_oldest_days_go_last() {
        let mut record = waiting();
        let today = record.days["20261218"].clone();
        for n in 1..=9 {
            record.days.insert(format!("2026120{n}"), today.clone());
        }
        let most = bytes(&record.seen) + 500;
        record.fit(most);
        assert!(record.open.is_empty());
        // No more of them than it takes.
        let a_day = bytes(&"20261201") + bytes(&today) + 2;
        assert!((most + 1 - a_day..=most).contains(&bytes(&record)));
        assert!((1..10).contains(&record.days.len()));
        assert_eq!(record.days.last_key_value().unwrap().1, &today);
        assert!(!record.days.contains_key("20261201"));
    }
}
