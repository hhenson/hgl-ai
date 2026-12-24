//! What wakes the deputy (design/v3/9-chat.md, "What wakes it, later"): the rules' `wakes`
//! rows, the wakes that they make of the events, and the notes of the stage `beside`.
//!
//! [`RECORD`] holds all of it in one document, so an event is counted, gathered and kept
//! from counting twice in one write. Nothing here holds an event back from the owner.

use std::{collections::BTreeMap, sync::Arc};

use chrono::Duration;
use hgl_ai_kit::{
    Check, Draft, Hub, HubError, Message, Revision, Seat, Time,
    clock::compact,
    command::Done,
    hub::{self, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::{
    item::{Item, PREFIX, Row, subject},
    settings::Live,
};

const RULES: &str = "doc.rules.rules";
/// The wakes, by day and row, and those that still gather. This unit's own.
pub const RECORD: &str = "doc.notifier.wakes";

/// The ids kept of the events last taken, and of the items that one wake names.
const KEPT: usize = 256;
/// The longest that events are gathered, whatever the rules say.
const MOST_MINUTES: u64 = 24 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Count,
    Beside,
    /// Not carried out yet: its wakes are counted, and the owner has the event at once.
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
        if let (Some(Seat::Control { name }), Some(deputy)) = (msg.env.from_seat(), &self.deputy)
            && name == *deputy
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
    /// The id of its note, fixed before it is sent: sent again, it is the same note.
    note: String,
    post: Post,
    /// The items of its events that are still to name the note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<String>,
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

fn day(t: Time) -> String {
    t.format("%Y%m%d").to_string()
}

/// An event as the record takes it.
struct Event {
    subject: String,
    woke: Woke,
    at: Time,
    /// The owner has an item of it.
    item: bool,
}

impl Record {
    fn row(&self, day: &str, row: &Row, stage: Stage) -> Option<&Counted> {
        let mut rows = self.days.get(day)?.iter();
        rows.find(|c| c.row == *row && c.stage == stage)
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
        // The events come in their order, so nothing more joins one whose time is over.
        self.open.retain(|g| {
            let ended = matches!(g.post, Post::None | Post::Sent) && g.items.is_empty();
            !ended || event.at < g.until
        });
        let oldest = day(event.at - keep);
        self.days.retain(|day, _| *day >= oldest);
        let joins = |r: &&WakeRow| {
            self.open.iter().position(|g| {
                g.row == r.row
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
        for (r, joined) in rows.iter().zip(joins) {
            // The day of a wake is that of its first event.
            let of = day(joined.map_or(event.at, |i| self.open[i].at));
            let due = |g: &&Gathering| {
                g.row == r.row
                    && g.stage == r.stage
                    && matches!(g.post, Post::Waits | Post::Sending)
                    && day(g.at) == of
            };
            let due = self.open.iter().filter(due).count() as u64;
            let counted = self.row_mut(of, &r.row, r.stage);
            counted.wakes += u64::from(joined.is_none());
            counted.events += 1;
            let room = counted.notes + due < r.per_day;
            let waits = free && r.stage == Stage::Beside && room;
            free &= !waits;
            let items = if event.item && waits {
                vec![event.woke.id.clone()]
            } else {
                Vec::new()
            };
            let Some(i) = joined else {
                self.open.push(Gathering {
                    row: r.row.clone(),
                    stage: r.stage,
                    subject: event.subject.clone(),
                    first: event.woke.clone(),
                    more: 0,
                    at: event.at,
                    until: event.at + Duration::minutes(wakes.gather as i64),
                    note: new_id(),
                    post: if waits { Post::Waits } else { Post::None },
                    items,
                });
                continue;
            };
            let g = &mut self.open[i];
            if waits {
                // Counted only so far, as another row's note told of its events. None tells
                // of this one, so the note begins with it.
                g.first = event.woke.clone();
                (g.more, g.note, g.post, g.items) = (0, new_id(), Post::Waits, items);
            } else if g.post != Post::None && !told {
                told = true;
                // One that comes after the note is fixed is not in its number.
                if g.post == Post::Waits {
                    g.more += 1;
                }
                if event.item && g.items.len() < KEPT {
                    g.items.push(event.woke.id.clone());
                }
            }
        }
        true
    }
}

async fn load(hub: &dyn Hub) -> hub::Result<(Record, Option<Revision>)> {
    let Some(doc) = hub.doc_get(RECORD).await? else {
        return Ok((Record::default(), None));
    };
    let record = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{RECORD} is not a record of wakes: {e}")))?;
    Ok((record, Some(doc.revision)))
}

/// Change the record, unless `change` says that there is nothing to write.
async fn change(hub: &dyn Hub, mut change: impl FnMut(&mut Record) -> bool) -> hub::Result<()> {
    loop {
        let (mut record, at) = load(hub).await?;
        if !change(&mut record) {
            return Ok(());
        }
        let value = to_value(&record).expect("a record is JSON");
        let written = match at {
            Some(at) => hub.doc_update(RECORD, value, at).await,
            None => hub.doc_create(RECORD, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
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
}

impl Waker {
    /// Take one event, by the rules as they are now. `item`: the owner has it as an item.
    pub(crate) async fn take(&self, rules: &Value, msg: &Message, item: bool) -> hub::Result<()> {
        // The owner has the event, so rows that cannot be read stop nothing. Health shows it.
        let wakes = match Wakes::of(rules) {
            Ok(wakes) => wakes,
            Err(why) => {
                tracing::error!("{why}");
                return Ok(());
            }
        };
        let rows = wakes.matching(msg);
        if rows.is_empty() {
            return Ok(());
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
            subject: subject(msg),
            woke: Woke {
                kind: msg.env.kind.clone(),
                id: msg.env.id.clone(),
                title,
                link,
            },
            at: msg.accepted_at().unwrap_or(now),
            item,
        };
        let keep = Duration::days(settings.tuning.keep_days.into());
        let taken = change(self.hub.as_ref(), |record| {
            record.take(&event, &rows, &wakes, keep)
        });
        match taken.await {
            Ok(()) => self.stir.notify_one(),
            // Its own record is broken: that is not to stop what goes to the owner.
            Err(HubError::Invalid(why)) => tracing::error!("{why}"),
            Err(e) => return Err(e),
        }
        Ok(())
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
            if g.post == Post::Sending || (g.post == Post::Waits && g.until <= now) {
                self.send(&g.note).await?;
            }
        }
        // Read again: also an event that joined a wake after its note went.
        let (record, _) = load(hub).await?;
        for g in &record.open {
            if g.post == Post::Sent && !g.items.is_empty() {
                for id in &g.items {
                    mark(hub, id, &g.note).await?;
                }
                change(hub, |record| {
                    let mut open = record.open.iter_mut();
                    let Some(o) = open.find(|o| o.note == g.note) else {
                        return false;
                    };
                    o.items.retain(|id| !g.items.contains(id));
                    true
                })
                .await?;
            }
        }
        let waits = record.open.iter().filter(|g| g.post == Post::Waits);
        Ok(waits.map(|g| g.until).min())
    }

    /// Fix what the note `id` says, send it, and record that.
    async fn send(&self, id: &str) -> hub::Result<()> {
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
                let mut body = json!({ "event": g.first, "stage": g.stage });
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
        for r in &wakes.rows {
            let name = label(&r.row, r.stage);
            let of_today = record.row(&today, &r.row, r.stage);
            let (count, notes) = of_today.map_or((0, 0), |c| (c.wakes, c.notes));
            let days = record.days.range(week.clone()..=today.clone());
            let in_week: u64 = days
                .filter_map(|(day, _)| record.row(day, &r.row, r.stage))
                .map(|c| c.wakes)
                .sum();
            let mut line = format!("{name}: {count} today, {in_week} in 7 days");
            if r.stage == Stage::Beside {
                line += &format!(", {notes} of at most {} notes today", r.per_day);
            }
            shown.push(line);
            if !reads(&r.row.event) {
                bad.push(format!("{} is not read by this version", r.row.event));
            }
            if r.stage == Stage::Instead {
                bad.push(format!("{name} is only counted by this version"));
            }
        }
        if wakes.deputy.is_none() && wakes.rows.iter().any(|r| r.stage == Stage::Beside) {
            bad.push("the rules have no deputy, so no note is sent".into());
        }
        let shown = shown.join("; ");
        match bad.is_empty() {
            true => Check::ok("wakes", shown),
            false => Check::warn("wakes", format!("{}; {shown}", bad.join("; ")), fix),
        }
    }
}

/// Write the note's id into the item of an event, which the sender may write meanwhile.
async fn mark(hub: &dyn Hub, id: &str, note: &str) -> hub::Result<()> {
    let name = format!("{PREFIX}{id}");
    loop {
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(());
        };
        let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
            return Ok(());
        };
        if item.wake.as_deref() == Some(note) {
            return Ok(());
        }
        item.wake = Some(note.to_owned());
        let value = to_value(&item).expect("an item is JSON");
        match hub.doc_update(&name, value, doc.revision).await {
            Ok(_) => return Ok(()),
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
            };
            assert!(record.take(&event, &rows, &wakes, Duration::days(15)));
            assert!(!record.take(&event, &rows, &wakes, Duration::days(15)));
        }
        assert_eq!((record.seen.len(), record.open.len()), (KEPT, 1));
        assert_eq!(record.days.len(), 16);
        let last = record.days.values().next_back().unwrap();
        assert_eq!((last[0].wakes, last[0].events), (24, 24));
    }
}
