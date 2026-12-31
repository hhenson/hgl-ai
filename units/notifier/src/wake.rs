//! What wakes the deputy (design/v3/9-chat.md, "What wakes it, later"): the rules' `wakes`
//! rows, the wakes that they make of the events, and their notes.
//!
//! [`RECORD`] holds all of it in one document, so an event is counted, gathered and kept
//! from counting twice in one write. At the stage `instead` it says until when an event
//! waits for the deputy. The item has that time too, and goes out by it alone.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use chrono::{Duration, NaiveDate, SubsecRound};
use hgl_ai_kit::{
    Check, Draft, Hub, HubError, Message, Revision, Seat, Time,
    clock::{compact, utc_stamp},
    command::{Done, Usage},
    hub::{self, nats::MAX_MESSAGE_BYTES, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::{
    item::{Item, PREFIX, QUESTION, Row, short, subject},
    settings::{Live, Tuning},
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
/// Up to how many bytes of the record its digests become whole rows again. The other half is
/// for what comes: a longer spelling is not to end a gathering.
const ROOM_BYTES: usize = MOST_BYTES / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Count,
    Beside,
    /// The owner's item waits for the deputy's message, up to `minutes`.
    Instead,
}

impl Stage {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "count" => Some(Self::Count),
            "beside" => Some(Self::Beside),
            "instead" => Some(Self::Instead),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Beside => "beside",
            Self::Instead => "instead",
        }
    }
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
    /// For how long an event waits for the deputy: `most` minutes at most.
    fn wait(&self, most: u32) -> Duration {
        Duration::minutes(self.minutes.min(most.into()) as i64)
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
    pub gather: Option<u64>,
    pub deputy: Option<String>,
}

impl Wakes {
    pub fn of(rules: &Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Section {
            rows: Vec<WakeRow>,
            #[serde(default, deserialize_with = "gather_minutes")]
            gather_minutes: Option<u64>,
        }
        fn gather_minutes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
            u64::deserialize(d).map(Some)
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
            gather: section.gather_minutes,
            deputy,
        })
    }

    /// For how long the events of a subject are gathered: `most` minutes at most.
    fn gathers(&self, tuning: &Tuning) -> Duration {
        let minutes = self.gather.unwrap_or(tuning.wake_gather_minutes.into());
        Duration::minutes(minutes.min(tuning.wake_most_minutes.into()) as i64)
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

impl Post {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Waits => "waits",
            Self::Sending => "sending",
            Self::Sent => "sent",
        }
    }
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
    /// Total events gathered in this wake, including those not in the note's `more`.
    #[serde(default, skip_serializing_if = "single_event")]
    events: u64,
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

fn single_event(events: &u64) -> bool {
    *events <= 1
}

impl Gathering {
    fn due(&self) -> Time {
        self.due.map_or(self.until, |due| due.min(self.until))
    }

    /// Total events gathered in this wake. Falls back to `more + 1` for records
    /// written before `events` was stored.
    fn events(&self) -> u64 {
        self.events.max(self.more.saturating_add(1))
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
    /// The setting `wake_most_minutes` at the last write, for those who read the record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    most_minutes: Option<u32>,
    /// The uncapped fallback for rules that omit wakes.gather_minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_gather_minutes: Option<u32>,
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
    fn rows(&self) -> impl Iterator<Item = &Row> {
        let counted = self.days.values().flatten().map(|c| &c.row);
        counted.chain(self.open.iter().map(|g| &g.row))
    }

    fn rows_mut(&mut self) -> impl Iterator<Item = &mut Row> {
        let counted = self.days.values_mut().flatten().map(|c| &mut c.row);
        counted.chain(self.open.iter_mut().map(|g| &mut g.row))
    }

    /// Name each row as the setting `wake_row_bytes` has it now: it can be lower than when
    /// the row was written, and an earlier version wrote long rows whole.
    fn shorten(&mut self, most: usize) {
        for row in self.rows_mut() {
            *row = row.kept(most);
        }
    }

    /// The row as this record names it: by its digest where that is there, also where the
    /// setting is higher now. So a row has one name in it, and its counts, its limit and its
    /// gatherings go on.
    fn name(&self, row: &Row, most: usize) -> Row {
        let digested = row.digested();
        match self.rows().any(|named| *named == digested) {
            true => digested,
            false => row.kept(most),
        }
    }

    /// Write a row that the setting allows whole in full again, in each place or in none.
    fn expand(&mut self, row: &Row, most: usize) {
        if row.kept(most) != *row {
            return;
        }
        let digested = row.digested();
        let places = self.rows().filter(|named| **named == digested).count();
        let longer = bytes(row).saturating_sub(bytes(&digested));
        if places == 0 || bytes(self) + places * longer > ROOM_BYTES {
            return;
        }
        for named in self.rows_mut().filter(|named| **named == digested) {
            *named = row.clone();
        }
    }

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
    fn take(&mut self, event: &Event, rows: &[&WakeRow], wakes: &Wakes, tuning: &Tuning) -> bool {
        if self.seen.contains(&event.woke.id) {
            return false;
        }
        self.seen.push(event.woke.id.clone());
        let over = self.seen.len().saturating_sub(KEPT);
        self.seen.drain(..over);
        let keep = Duration::days(tuning.keep_days.into());
        let (most, longest) = (tuning.wake_most_minutes, tuning.wake_row_bytes as usize);
        let cap = Duration::minutes(most.into());
        for g in &mut self.open {
            // The setting can be lower than when it began.
            g.until = g.until.min(g.at + cap);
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
        let rows: Vec<(&WakeRow, Row)> = rows
            .iter()
            .map(|r| (*r, self.name(&r.row, longest)))
            .collect();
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
            let hold = (waits && r.stage == Stage::Instead)
                .then(|| event.at.trunc_subsecs(0) + r.wait(most));
            let note = match hold {
                Some(_) => format!("{INSTEAD}{}", new_id()),
                None => new_id(),
            };
            let half = hold.map(|_| event.at + r.wait(most) / 2);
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
                    events: 1,
                    at: event.at,
                    until: event.at + wakes.gathers(tuning),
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
            g.events = g.events().saturating_add(1);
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
                    // A hold from before the setting was lowered can be too long for it.
                    // It stands for those that have it, and this one goes at once.
                    let latest = event.at.trunc_subsecs(0) + cap;
                    let fits = g.hold.is_some_and(|hold| hold <= latest);
                    if event.waits && fits && g.held.len() < KEPT {
                        g.held.push(event.woke.id.clone());
                    }
                }
                if event.item && g.items.len() < KEPT {
                    g.items.push(event.woke.id.clone());
                }
            }
        }
        for (r, _) in &rows {
            self.expand(&r.row, longest);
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
    // An earlier version wrote long subjects whole.
    for g in &mut record.open {
        g.subject = short(std::mem::take(&mut g.subject));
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
/// record as the hub then has it: a full one can have lost what `change` put there. The
/// settings are read after the record, each time: so a write has none that are older than
/// those of the write before it.
async fn change(
    hub: &dyn Hub,
    live: &Live,
    mut change: impl FnMut(&mut Record, &Tuning) -> bool,
) -> hub::Result<Record> {
    loop {
        let (mut record, at) = load(hub).await?;
        let tuning = live.effective(hub).await.tuning;
        record.shorten(tuning.wake_row_bytes as usize);
        if !change(&mut record, &tuning) {
            return Ok(record);
        }
        record.most_minutes = Some(tuning.wake_most_minutes);
        record.default_gather_minutes = Some(tuning.wake_gather_minutes);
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
    /// Held while a digest registers its held item before `send` checks `pending`.
    pub(crate) hold_lock: tokio::sync::Mutex<()>,
    /// Digest tick IDs whose `instead` wake may be persisted before their item is created,
    /// claimed in `doc.notifier.digest`, and added to `Queue`. `Waker` waits to dispatch any
    /// gathering holding one of these IDs until registration succeeds (or settles without one).
    pub(crate) pending: Mutex<HashSet<String>>,
}

impl Waker {
    fn pending(&self) -> MutexGuard<'_, HashSet<String>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn defer_hold(&self, id: &str) {
        self.pending().insert(id.to_owned());
    }

    pub(crate) fn finish_hold(&self, id: &str) {
        if self.pending().remove(id) {
            self.stir.notify_one();
        }
    }

    fn has_pending_hold(&self, events: &[String]) -> bool {
        let pending = self.pending();
        events.iter().any(|id| pending.contains(id))
    }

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
        let settings = self.live.effective(self.hub.as_ref()).await;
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
        let taken = change(self.hub.as_ref(), &self.live, |record, tuning| {
            record.take(&event, &rows, &wakes, tuning)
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
                    Some(
                        clock.now()
                            + self
                                .live
                                .effective(self.hub.as_ref())
                                .await
                                .tuning
                                .backoff(tried),
                    )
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
            if self.has_pending_hold(&g.held) {
                continue;
            }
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
                change(hub, &self.live, |record, _| {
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
        let waits = record
            .open
            .iter()
            .filter(|g| g.post == Post::Waits && !self.has_pending_hold(&g.held));
        Ok(waits.map(Gathering::due).min())
    }

    /// Fix what the note `id` says, send it, and record that.
    async fn send(&self, id: &str) -> hub::Result<()> {
        let _guard = self.hold_lock.lock().await;
        let hub = self.hub.as_ref();
        let mut fixed = None;
        change(hub, &self.live, |record, _| {
            let g = record.open.iter_mut().find(|g| g.note == id);
            let Some(g) = g.filter(|g| {
                matches!(g.post, Post::Waits | Post::Sending) && !self.has_pending_hold(&g.held)
            }) else {
                fixed = None;
                return false;
            };
            let first = g.post == Post::Waits;
            g.post = Post::Sending;
            fixed = Some(g.clone());
            first
        })
        .await?;
        drop(_guard);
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
        change(hub, &self.live, |record, _| {
            let mut open = record.open.iter_mut();
            let Some(o) = open.find(|o| o.note == id && o.post == Post::Sending) else {
                return false;
            };
            if sent {
                o.post = Post::Sent;
                // As the record names it now: the setting can have changed since.
                let row = o.row.clone();
                record.row_mut(day(g.at), &row, g.stage).notes += 1;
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
        let most = self
            .live
            .effective(self.hub.as_ref())
            .await
            .tuning
            .wake_row_bytes as usize;
        let read = async {
            let rules = hub.doc_get(RULES).await.map_err(|e| e.to_string())?;
            let rules = rules.ok_or_else(|| format!("{RULES} is not there"))?;
            let wakes = Wakes::of(&rules.value)?;
            let (mut record, _) = load(hub).await.map_err(|e| e.to_string())?;
            record.shorten(most);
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
            let row = record.name(&r.row, most);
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
    format!("{row} ({})", stage.as_str())
}

const USAGE: &str = "usage: hgl-ai notifier wakes [--open] [--day YYYYMMDD | --days N] \
[--event PREFIX] [--stage count|beside|instead]";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{USAGE}")).into()
}

/// Options for `hgl-ai notifier wakes`, checked before reaching the hub.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub open: bool,
    pub day: Option<String>,
    pub days: Option<usize>,
    pub event: Option<String>,
    pub stage: Option<Stage>,
}

impl Query {
    fn matches(&self, event: &str, stage: Stage) -> bool {
        let by_event = self.event.as_deref().is_none_or(|p| event.starts_with(p));
        let by_stage = self.stage.is_none_or(|wanted| stage == wanted);
        by_event && by_stage
    }

    fn has_filters(&self) -> bool {
        let by_day = self.day.is_some() || self.days.is_some();
        by_day || self.event.is_some() || self.stage.is_some()
    }
}

fn valid_day(s: &str) -> bool {
    let digits = s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit());
    digits && NaiveDate::parse_from_str(s, "%Y%m%d").is_ok()
}

fn parse_days(s: &str) -> Option<usize> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<usize>().ok().filter(|&n| n > 0)
}

/// Read the arguments after `wakes`.
pub fn parse(args: &[&str]) -> anyhow::Result<Query> {
    const KNOWN: [&str; 5] = ["--open", "--day", "--days", "--event", "--stage"];
    let mut given = BTreeMap::new();
    let mut rest = args;
    while let [flag, tail @ ..] = rest {
        if !KNOWN.contains(flag) {
            return Err(usage(format!("unexpected argument {flag:?}")));
        }
        let (value, tail) = match tail {
            _ if *flag == "--open" => ("", tail),
            [value, tail @ ..] if !value.starts_with('-') => (*value, tail),
            _ => return Err(usage(format!("{flag} needs a value"))),
        };
        if given.insert(*flag, value).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    if given.contains_key("--day") && given.contains_key("--days") {
        return Err(usage("--day and --days cannot be used together"));
    }
    let mut day = None;
    if let Some(value) = given.get("--day") {
        if !valid_day(value) {
            return Err(usage(format!("--day {value:?}: use YYYYMMDD")));
        }
        day = Some((*value).to_owned());
    }
    let mut days = None;
    if let Some(value) = given.get("--days") {
        let Some(n) = parse_days(value) else {
            return Err(usage(format!("--days {value:?}: use a positive integer")));
        };
        days = Some(n);
    }
    let mut event = None;
    if let Some(value) = given.get("--event") {
        if value.trim().is_empty() {
            return Err(usage("--event needs a non-empty prefix"));
        }
        event = Some((*value).to_owned());
    }
    let mut stage = None;
    if let Some(value) = given.get("--stage") {
        let Some(parsed) = Stage::parse(value) else {
            let why = format!("--stage {value:?}: use count, beside or instead");
            return Err(usage(why));
        };
        stage = Some(parsed);
    }
    Ok(Query {
        open: given.contains_key("--open"),
        day,
        days,
        event,
        stage,
    })
}

#[derive(Serialize)]
struct OpenEntry<'a> {
    subject: &'a str,
    #[serde(flatten)]
    row: &'a Row,
    stage: Stage,
    events: u64,
    post: Post,
    at: String,
    until: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hold: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    held: Option<usize>,
    note: &'a str,
}

fn open_entry(g: &Gathering) -> OpenEntry<'_> {
    let due = (g.post == Post::Waits).then(|| utc_stamp(g.due()));
    let held = (!g.held.is_empty()).then_some(g.held.len());
    OpenEntry {
        subject: &g.subject,
        row: &g.row,
        stage: g.stage,
        events: g.events(),
        post: g.post,
        at: utc_stamp(g.at),
        until: utc_stamp(g.until),
        due,
        hold: g.hold.map(utc_stamp),
        held,
        note: &g.note,
    }
}

fn format_open(g: &Gathering) -> String {
    let events = g.events();
    let noun = if events == 1 { "event" } else { "events" };
    let subject = &g.subject;
    let row = label(&g.row, g.stage);
    let post = g.post.as_str();
    let at = utc_stamp(g.at);
    let until = utc_stamp(g.until);
    let mut line = format!("  {subject}: {row}, {events} {noun}");
    line += &format!(", post {post}, since {at}");
    if g.post == Post::Waits && g.due() < g.until {
        line += &format!(", due {}", utc_stamp(g.due()));
    }
    line += &format!(", until {until}");
    if let Some(hold) = g.hold {
        line += &format!(", hold until {}", utc_stamp(hold));
        if !g.held.is_empty() {
            line += &format!(" ({} held)", g.held.len());
        }
    }
    line.push('\n');
    line
}

fn render(record: &Record, query: &Query) -> Done {
    let mut text = String::new();
    let mut days = Vec::new();
    for (day, rows) in record.days.iter().rev() {
        if query.day.as_deref().is_some_and(|d| day.as_str() != d) {
            continue;
        }
        let matched: Vec<&Counted> = rows
            .iter()
            .filter(|c| query.matches(&c.row.event, c.stage))
            .collect();
        if matched.is_empty() {
            continue;
        }
        text += &format!("{day}\n");
        for c in &matched {
            text += &format!(
                "  {}: {} wakes of {} events, {} notes sent\n",
                label(&c.row, c.stage),
                c.wakes,
                c.events,
                c.notes
            );
        }
        days.push(json!({ "day": day, "rows": matched }));
        if query.days.is_some_and(|limit| days.len() >= limit) {
            break;
        }
    }
    if days.is_empty() {
        text = if query.has_filters() {
            "no matching wakes\n".into()
        } else {
            "no wake is counted yet\n".into()
        };
    }
    let mut value = json!({ "days": days });
    if query.open {
        let open: Vec<&Gathering> = record
            .open
            .iter()
            .filter(|g| query.matches(&g.row.event, g.stage))
            .collect();
        text += "open\n";
        if open.is_empty() {
            text += "  none\n";
        } else {
            for g in &open {
                text += &format_open(g);
            }
        }
        let entries: Vec<OpenEntry<'_>> = open.into_iter().map(open_entry).collect();
        value["open"] = json!(entries);
    }
    Done::new(value, text)
}

/// `hgl-ai notifier wakes`: each day's wakes by row, the latest day first,
/// optionally filtered and with currently open wake groups (`--open`).
pub async fn show(hub: &dyn Hub, query: &Query) -> hub::Result<Done> {
    let (record, _) = load(hub).await?;
    Ok(render(&record, query))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuning() -> Tuning {
        Tuning {
            keep_days: 15,
            ..Tuning::default()
        }
    }

    fn event(subject: &str, id: &str, at: Time) -> Event {
        Event {
            subject: subject.into(),
            woke: Woke {
                kind: "evt.a.b".into(),
                id: id.into(),
                title: "t".into(),
                link: "l".into(),
            },
            at,
            item: false,
            waits: false,
        }
    }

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
        assert_eq!(
            (wakes.gather, wakes.deputy.as_deref()),
            (None, Some("aide"))
        );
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

    #[test]
    fn gathering_falls_back_to_the_live_default_and_preserves_explicit_zero() {
        let tuning = Tuning {
            wake_gather_minutes: 12,
            wake_most_minutes: 7,
            ..Tuning::default()
        };
        let fallback = Wakes::of(&json!({ "wakes": { "rows": [] } })).unwrap();
        let explicit = Wakes::of(&json!({ "wakes": { "rows": [], "gather_minutes": 0 } })).unwrap();
        assert_eq!(fallback.gathers(&tuning), Duration::minutes(7));
        assert_eq!(explicit.gathers(&tuning), Duration::zero());
        let zero = Tuning {
            wake_gather_minutes: 0,
            ..tuning
        };
        assert_eq!(fallback.gathers(&zero), Duration::zero());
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
            let event = event(
                &format!("s-{n}"),
                &format!("e-{n}"),
                start + Duration::hours(n),
            );
            assert!(record.take(&event, &rows, &wakes, &tuning()));
            assert!(!record.take(&event, &rows, &wakes, &tuning()));
        }
        assert_eq!((record.seen.len(), record.open.len()), (KEPT, 1));
        assert_eq!(record.days.len(), 16);
        let last = record.days.values().next_back().unwrap();
        assert_eq!((last[0].wakes, last[0].events), (24, 24));
    }

    #[test]
    fn no_time_of_the_rules_is_longer_than_the_setting() {
        let rules = json!({ "wakes": { "gather_minutes": 5000, "rows": [
            { "event": "evt.a.b", "stage": "instead", "minutes": u64::MAX, "per_day": 1 },
            { "event": "evt.a.c", "stage": "instead", "minutes": 7, "per_day": 1 }] } });
        let wakes = Wakes::of(&rules).unwrap();
        for most in [10, 2880] {
            assert_eq!(
                wakes.gathers(&Tuning {
                    wake_most_minutes: most,
                    ..Tuning::default()
                }),
                Duration::minutes(most.into())
            );
            let waits: Vec<_> = wakes
                .rows
                .iter()
                .map(|r| r.wait(most).num_minutes())
                .collect();
            assert_eq!(waits, [i64::from(most), 7]);
        }
    }

    /// What began under a higher setting takes no event past the lower one. Its hold stands
    /// for the event that has it, and none that comes later waits longer than the setting.
    #[test]
    fn a_lower_setting_ends_what_still_gathers() {
        let rules = json!({ "deputy": {}, "wakes": { "gather_minutes": 60, "rows": [
            { "event": "evt.a.b", "stage": "instead", "minutes": 60, "per_day": 9 }] } });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let after = |minutes| start + Duration::minutes(minutes);
        let mut record = Record::default();
        for (id, minutes, most) in [("e1", 0, 1440), ("e2", 1, 2), ("e3", 10, 2)] {
            let mut event = event("s", id, after(minutes));
            (event.item, event.waits) = (true, true);
            let tuning = Tuning {
                wake_most_minutes: most,
                ..tuning()
            };
            assert!(record.take(&event, &rows, &wakes, &tuning));
        }
        let until = |id: &str| record.hold(id).map(|hold| hold.until);
        assert_eq!(until("e1"), Some(after(60)));
        assert_eq!(until("e2"), None);
        assert_eq!(until("e3"), Some(after(12)));
        let open: Vec<_> = record.open.iter().map(|g| (g.events(), g.until)).collect();
        assert_eq!(open, [(2, after(2)), (1, after(12))]);
    }

    /// A higher setting ends no gathering: many copies of a long row stay digests, and an
    /// event still finds them. Few become whole.
    #[test]
    fn a_higher_setting_makes_no_record_full() {
        let rules = json!({ "deputy": {}, "wakes": { "gather_minutes": 1440, "rows": [
            { "event": "evt.a.b", "when": { "unit": ["u".repeat(12_000)] }, "stage": "beside",
              "per_day": 1000 }] } });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let row = &rows[0].row;
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let mut record = Record::default();
        for n in 0..100 {
            let event = event(&format!("s-{n}"), &format!("e-{n}"), start);
            assert!(record.take(&event, &rows, &wakes, &tuning()));
        }
        let high = Tuning {
            wake_row_bytes: 16_384,
            ..tuning()
        };
        assert!(record.take(&event("s-7", "again", start), &rows, &wakes, &high));
        record.fit(MOST_BYTES);
        assert_eq!((record.open.len(), record.open[7].events()), (100, 2));
        assert!(record.rows().all(|named| *named == row.digested()));
        let counted = &record.days["20261218"];
        assert_eq!(
            (counted.len(), counted[0].wakes, counted[0].events),
            (1, 100, 101)
        );
        record.open.truncate(3);
        assert!(record.take(&event("s-1", "more", start), &rows, &wakes, &high));
        assert!(record.rows().all(|named| named == row));
        assert_eq!((record.open.len(), record.open[1].events()), (3, 2));
        assert_eq!(record.days["20261218"].len(), 1);
    }

    /// The setting goes down and up again: one row, one gathering, and the limit of the day.
    #[test]
    fn a_row_keeps_its_counts_when_the_setting_changes() {
        let rules = json!({ "deputy": {}, "wakes": { "rows": [
            { "event": "evt.a.b", "when": { "unit": ["u".repeat(700)] }, "stage": "beside",
              "per_day": 1 }] } });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let row = &rows[0].row;
        let mut record = Record::default();
        for (n, most) in [1024, 512, 1024, 512].into_iter().enumerate() {
            let event = event(
                "s",
                &format!("e-{n}"),
                "2026-12-18T00:00:00Z".parse().unwrap(),
            );
            let tuning = Tuning {
                wake_row_bytes: most,
                ..tuning()
            };
            record.shorten(most as usize);
            assert!(record.take(&event, &rows, &wakes, &tuning));
            let counted = &record.days["20261218"];
            assert_eq!((counted.len(), record.open.len()), (1, 1), "{most}");
            assert_eq!((counted[0].wakes, counted[0].events), (1, n as u64 + 1));
            let whole = most == 1024;
            assert_eq!(counted[0].row == *row, whole);
            assert_eq!(record.open[0].row, counted[0].row);
        }
    }

    /// A row that the record made is kept, also where its event is longer than the setting.
    #[test]
    fn a_digest_is_not_shortened_again() {
        for event in ["evt.a.b".to_owned(), format!("evt.a.{}", "b".repeat(600))] {
            let long = json!({ "event": event, "when": { "unit": ["u".repeat(700)] } });
            let long: Row = serde_json::from_value(long).unwrap();
            let kept = long.kept(512);
            assert_ne!(kept, long);
            assert_eq!(kept, long.digested());
            assert_eq!(kept.kept(512), kept);
            let others = Row::others(&event);
            assert_eq!(others.kept(512), others);
        }
        let short: Row = serde_json::from_value(json!({ "event": "evt.a.b" })).unwrap();
        assert!(bytes(&short.digested()) < 512);
    }

    #[tokio::test]
    async fn show_has_the_rows_as_they_are_written() {
        let (bus, _clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = bus.connect("notifier");
        let row = json!({ "event": "evt.a.b", "when": { "unit": ["u".repeat(3000)] },
            "stage": "count", "wakes": 1, "events": 1, "notes": 0 });
        let record = json!({ "days": { "20261218": [row] } });
        hub.doc_create(RECORD, record).await.unwrap();
        let done = show(&hub, &Query::default()).await.unwrap();
        assert_eq!(done.value["days"][0]["rows"][0], row);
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
            let mut event = event(
                &format!("s-{n}"),
                &format!("e-{n}"),
                start + Duration::minutes(n),
            );
            event.woke.title = "t".repeat(1000);
            (event.item, event.waits) = (true, false);
            assert!(record.take(&event, &rows, &wakes, &tuning()));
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
            let mut event = event(
                &format!("s-{n}"),
                &format!("e-{n}"),
                start + Duration::minutes(n),
            );
            event.woke.title = "t".repeat(1000);
            (event.item, event.waits) = (true, true);
            assert!(record.take(&event, &rows, &wakes, &tuning()));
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
            let event = event("s", "e", "2026-12-18T00:00:00Z".parse().unwrap());
            let mut record = record.clone();
            let rows: Vec<_> = wakes.rows.iter().collect();
            assert!(record.take(&event, &rows, &wakes, &tuning()));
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

    #[test]
    fn wakes_parse_accepts_valid_flags_and_rejects_invalid() {
        assert_eq!(parse(&[]).unwrap(), Query::default());
        assert_eq!(
            parse(&["--open"]).unwrap(),
            Query {
                open: true,
                ..Query::default()
            }
        );
        assert_eq!(
            parse(&["--day", "20240229", "--open"]).unwrap(),
            Query {
                open: true,
                day: Some("20240229".into()),
                ..Query::default()
            }
        );
        let raw = "--open --days 3 --event evt.deploy. --stage instead";
        let args: Vec<&str> = raw.split_whitespace().collect();
        assert_eq!(
            parse(&args).unwrap(),
            Query {
                open: true,
                day: None,
                days: Some(3),
                event: Some("evt.deploy.".into()),
                stage: Some(Stage::Instead),
            }
        );
        let count = parse(&["--stage", "count"]).unwrap();
        assert_eq!(count.stage, Some(Stage::Count));
        let beside = parse(&["--stage", "beside"]).unwrap();
        assert_eq!(beside.stage, Some(Stage::Beside));
        for bad in [
            &["--unknown"][..],
            &["extra"],
            &["--day=20261218"],
            &["--day"],
            &["--days"],
            &["--event"],
            &["--stage"],
            &["--open", "--open"],
            &["--day", "20261218", "--day", "20261219"],
            &["--days", "1", "--days", "2"],
            &["--event", "evt.a", "--event", "evt.b"],
            &["--stage", "count", "--stage", "beside"],
            &["--day", "20261218", "--days", "1"],
            &["--day", "2026-12-18"],
            &["--day", "2026121"],
            &["--day", "202612180"],
            &["--day", "20261301"],
            &["--day", "20260229"],
            &["--day", "20260010"],
            &["--day", "abcdefgh"],
            &["--days", "0"],
            &["--days", "-1"],
            &["--days", "+1"],
            &["--days", "abc"],
            &["--days", ""],
            &["--event", ""],
            &["--event", "   "],
            &["--event", "--open"],
            &["--event", "--unknown"],
            &["--event", "-x"],
            &["--day", "--open"],
            &["--stage", "--open"],
            &["--stage", "later"],
            &["--stage", "COUNT"],
            &["--stage", ""],
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.is::<Usage>(), "{bad:?}: {err}");
        }
    }

    fn sample_record() -> Record {
        serde_json::from_value(json!({
            "days": {
                "20261216": [
                    { "event": "evt.builder.fault", "stage": "count",
                      "wakes": 1, "events": 2, "notes": 0 }
                ],
                "20261217": [
                    { "event": "evt.deploy.rolled_back", "stage": "beside",
                      "wakes": 2, "events": 3, "notes": 2 },
                    { "event": "evt.builder.fault", "stage": "instead",
                      "wakes": 1, "events": 1, "notes": 1 }
                ],
                "20261218": [
                    { "event": "evt.deploy.rolled_back", "stage": "instead",
                      "wakes": 1, "events": 2, "notes": 1 },
                    { "event": "evt.deploy.failed", "stage": "count",
                      "wakes": 3, "events": 4, "notes": 0 }
                ]
            },
            "open": [
                {
                    "row": { "event": "evt.deploy.failed" },
                    "stage": "count",
                    "subject": "unit-a",
                    "first": { "kind": "evt.deploy.failed", "id": "e0",
                               "title": "t", "link": "l" },
                    "more": 0,
                    "events": 3,
                    "at": "20261218T000000Z",
                    "until": "20261218T000500Z",
                    "note": "n-a",
                    "post": "none"
                },
                {
                    "row": { "event": "evt.deploy.rolled_back" },
                    "stage": "beside",
                    "subject": "unit-b",
                    "first": { "kind": "evt.deploy.rolled_back", "id": "e1",
                               "title": "t", "link": "l" },
                    "more": 2,
                    "at": "20261218T000100Z",
                    "until": "20261218T000600Z",
                    "note": "n-b",
                    "post": "waits"
                },
                {
                    "row": { "event": "evt.deploy.rolled_back" },
                    "stage": "instead",
                    "subject": "unit-c",
                    "first": { "kind": "evt.deploy.rolled_back", "id": "e2",
                               "title": "t", "link": "l" },
                    "more": 1,
                    "at": "20261218T000200Z",
                    "until": "20261218T001200Z",
                    "due": "20261218T000500Z",
                    "note": "wake-instead-c",
                    "post": "waits",
                    "hold": "20261218T000800Z",
                    "held": ["e2", "e3"]
                },
                {
                    "row": { "event": "evt.builder.fault" },
                    "stage": "instead",
                    "subject": "step-d",
                    "first": { "kind": "evt.builder.fault", "id": "e4",
                               "title": "t", "link": "l" },
                    "more": 0,
                    "events": 2,
                    "at": "20261218T000300Z",
                    "until": "20261218T000800Z",
                    "due": "20261218T000800Z",
                    "note": "wake-instead-d",
                    "post": "sent",
                    "hold": "20261218T001300Z",
                    "held": ["e4"]
                }
            ]
        }))
        .unwrap()
    }

    fn day_list(done: &Done) -> Vec<&str> {
        done.value["days"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["day"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn wakes_show_filters_counted_days_and_open_groups() {
        let (bus, _clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = bus.connect("notifier");

        let empty = show(&hub, &Query::default()).await.unwrap();
        assert_eq!(empty.text, "no wake is counted yet\n");
        assert_eq!(empty.value, json!({ "days": [] }));
        assert_eq!(empty.value.get("open"), None);

        let query = parse(&["--open"]).unwrap();
        let empty_open = show(&hub, &query).await.unwrap();
        assert_eq!(empty_open.text, "no wake is counted yet\nopen\n  none\n");
        assert_eq!(empty_open.value, json!({ "days": [], "open": [] }));

        let record = to_value(sample_record()).unwrap();
        hub.doc_create(RECORD, record).await.unwrap();

        let row_count = |done: &Done, i: usize| -> usize {
            done.value["days"][i]["rows"].as_array().unwrap().len()
        };

        let all = show(&hub, &Query::default()).await.unwrap();
        assert_eq!(day_list(&all), ["20261218", "20261217", "20261216"]);
        assert_eq!(all.value.get("open"), None);
        assert!(all.text.starts_with("20261218\n"));
        assert!(!all.text.contains("open\n"));

        let query = parse(&["--day", "20261217"]).unwrap();
        let one = show(&hub, &query).await.unwrap();
        assert_eq!(day_list(&one), ["20261217"]);
        assert_eq!(row_count(&one, 0), 2);

        let query = parse(&["--day", "20261201"]).unwrap();
        let miss = show(&hub, &query).await.unwrap();
        assert_eq!(miss.text, "no matching wakes\n");
        assert_eq!(miss.value, json!({ "days": [] }));

        let query = parse(&["--days", "2"]).unwrap();
        let recent = show(&hub, &query).await.unwrap();
        assert_eq!(day_list(&recent), ["20261218", "20261217"]);

        let query = parse(&["--days", "1", "--event", "evt.builder."]).unwrap();
        let builder_one = show(&hub, &query).await.unwrap();
        assert_eq!(day_list(&builder_one), ["20261217"]);
        let event = &builder_one.value["days"][0]["rows"][0]["event"];
        assert_eq!(event, "evt.builder.fault");

        let query = parse(&["--event", "evt.deploy."]).unwrap();
        let deploy = show(&hub, &query).await.unwrap();
        assert_eq!(day_list(&deploy), ["20261218", "20261217"]);
        assert_eq!(row_count(&deploy, 0), 2);
        assert_eq!(row_count(&deploy, 1), 1);

        let query = parse(&["--stage", "instead"]).unwrap();
        let instead = show(&hub, &query).await.unwrap();
        assert_eq!(day_list(&instead), ["20261218", "20261217"]);
        for day in instead.value["days"].as_array().unwrap() {
            for row in day["rows"].as_array().unwrap() {
                assert_eq!(row["stage"], "instead");
            }
        }

        let query = parse(&["--open"]).unwrap();
        let with_open = show(&hub, &query).await.unwrap();
        let open = with_open.value["open"].as_array().unwrap();
        assert_eq!(open.len(), 4);
        assert_eq!(
            open[0],
            json!({
                "subject": "unit-a",
                "event": "evt.deploy.failed",
                "stage": "count",
                "events": 3,
                "post": "none",
                "at": "20261218T000000Z",
                "until": "20261218T000500Z",
                "note": "n-a"
            })
        );
        assert_eq!(
            open[1],
            json!({
                "subject": "unit-b",
                "event": "evt.deploy.rolled_back",
                "stage": "beside",
                "events": 3,
                "post": "waits",
                "at": "20261218T000100Z",
                "until": "20261218T000600Z",
                "due": "20261218T000600Z",
                "note": "n-b"
            })
        );
        assert_eq!(
            open[2],
            json!({
                "subject": "unit-c",
                "event": "evt.deploy.rolled_back",
                "stage": "instead",
                "events": 2,
                "post": "waits",
                "at": "20261218T000200Z",
                "until": "20261218T001200Z",
                "due": "20261218T000500Z",
                "hold": "20261218T000800Z",
                "held": 2,
                "note": "wake-instead-c"
            })
        );
        assert_eq!(
            open[3],
            json!({
                "subject": "step-d",
                "event": "evt.builder.fault",
                "stage": "instead",
                "events": 2,
                "post": "sent",
                "at": "20261218T000300Z",
                "until": "20261218T000800Z",
                "hold": "20261218T001300Z",
                "held": 1,
                "note": "wake-instead-d"
            })
        );
        let expected_open = [
            "open",
            "  unit-a: evt.deploy.failed (count), 3 events, post none, \
             since 20261218T000000Z, until 20261218T000500Z",
            "  unit-b: evt.deploy.rolled_back (beside), 3 events, post waits, \
             since 20261218T000100Z, until 20261218T000600Z",
            "  unit-c: evt.deploy.rolled_back (instead), 2 events, post waits, \
             since 20261218T000200Z, due 20261218T000500Z, until 20261218T001200Z, \
             hold until 20261218T000800Z (2 held)",
            "  step-d: evt.builder.fault (instead), 2 events, post sent, \
             since 20261218T000300Z, until 20261218T000800Z, \
             hold until 20261218T001300Z (1 held)",
            "",
        ]
        .join("\n");
        let text = &with_open.text;
        assert!(text.ends_with(&expected_open), "{text}");

        let raw = "--open --event evt.deploy. --stage instead";
        let args: Vec<&str> = raw.split_whitespace().collect();
        let query = parse(&args).unwrap();
        let filtered = show(&hub, &query).await.unwrap();
        assert_eq!(day_list(&filtered), ["20261218"]);
        assert_eq!(row_count(&filtered, 0), 1);
        let open = filtered.value["open"].as_array().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["subject"], "unit-c");

        let query = parse(&["--open", "--event", "evt.none"]).unwrap();
        let none = show(&hub, &query).await.unwrap();
        assert_eq!(none.text, "no matching wakes\nopen\n  none\n");
        assert_eq!(none.value, json!({ "days": [], "open": [] }));
    }

    #[test]
    fn wakes_command_prints_json_and_rejects_bad_flags() {
        use hgl_ai_kit::command::{Command, Ctx, EXIT_OK, EXIT_USAGE, run};

        struct WakesCmd(Record);

        impl Command for WakesCmd {
            fn unit(&self) -> &str {
                "notifier"
            }

            fn version(&self) -> &str {
                "0.1.0"
            }

            fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
                if ctx.request.is_some() {
                    return Err(Usage("wakes takes no --request".into()).into());
                }
                let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
                let args = args.strip_prefix(&["wakes"]).unwrap_or(&args);
                let query = parse(args)?;
                Ok(render(&self.0, &query))
            }
        }

        let cmd = WakesCmd(sample_record());
        let call = |args: &[&str], stdin: &str| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&cmd, &args, &mut stdin.as_bytes(), &mut out, &mut err);
            let out = String::from_utf8(out).unwrap();
            let err = String::from_utf8(err).unwrap();
            (code, out, err)
        };

        let (code, out, err) = call(&["wakes", "--json", "--day", "20261218"], "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["days"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["days"][0]["day"], "20261218");
        assert_eq!(parsed.get("open"), None);

        let args = ["wakes", "--json", "--open", "--stage", "instead"];
        let (code, out, err) = call(&args, "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["days"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["open"].as_array().unwrap().len(), 2);

        let (code, out, err) = call(&["wakes", "--request", "-"], "{}");
        assert_eq!((code, out.as_str()), (EXIT_USAGE, ""));
        assert!(err.contains("wakes takes no --request"), "{err}");

        let (code, out, err) = call(&["wakes", "--json", "--day", "bad"], "");
        assert_eq!((code, out.as_str()), (EXIT_USAGE, ""));
        assert!(err.contains("--day \"bad\""), "{err}");
    }

    #[test]
    fn open_gathering_tracks_total_events_for_count_and_post_sent_joins() {
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let make = |id: &str, mins| {
            let mut event = event("unit bridge", id, start + Duration::minutes(mins));
            event.woke.kind = "evt.deploy.rolled_back".into();
            event
        };
        let rules = json!({
            "deputy": {},
            "wakes": {
                "gather_minutes": 5,
                "rows": [
                    { "event": "evt.deploy.rolled_back", "stage": "count" },
                    { "event": "evt.deploy.rolled_back", "stage": "beside", "per_day": 5 },
                ],
            },
        });
        let wakes = Wakes::of(&rules).unwrap();
        let rows: Vec<_> = wakes.rows.iter().collect();
        let keep = &tuning();
        let mut record = Record::default();
        assert!(record.take(&make("e1", 0), &rows, &wakes, keep));
        assert_eq!(record.open.len(), 2);
        assert_eq!(record.open[0].events(), 1);
        assert_eq!(record.open[1].events(), 1);

        // Fix and send the beside note, then accept two more events in the same window.
        record.open[1].post = Post::Sent;
        assert!(record.take(&make("e2", 1), &rows, &wakes, keep));
        assert!(record.take(&make("e3", 2), &rows, &wakes, keep));
        assert_eq!((record.open[0].more, record.open[0].events()), (0, 3));
        assert_eq!((record.open[1].more, record.open[1].events()), (0, 3));

        let done = render(&record, &parse(&["--open"]).unwrap());
        let open = done.value["open"].as_array().unwrap();
        assert_eq!(open[0]["events"], 3);
        assert_eq!(open[1]["events"], 3);
    }
}
