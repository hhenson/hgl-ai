//! The turns of each control seat and what they cost (`doc.usage.seat.v1`), counted from
//! `evt.bridge.turn.v2` and `evt.roles.run.v2` (hgl-ai#3991).
//!
//! Two kinds of document are private to usage. `doc.usage.turns.<seat>.<YYYYMMDD>` keeps
//! the turns that began that day by their id, each with its runs by the id of their event,
//! so the same events give the same figures in any order and however often they come. A
//! turn's id begins with its start, so its end and its runs find one document.
//! `doc.usage.turn-days.<seat>` has the sums of each of those, and the public document is
//! made from it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use anyhow::{Context, Result};
use hgl_ai_kit::{Doc, Hub, HubError, Message, Seat, key_token};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::run::{ProviderTurnUsage, RunSeat};
use crate::schema;
use crate::task::{Earlier, RUN, Runs, Tokens, bridge_host};

pub const TURN: &str = "evt.bridge.turn";
/// How many days the document shows where the settings do not say.
pub const DAYS: NonZeroUsize = NonZeroUsize::new(92).unwrap();
/// Present once the events from before the first start with this count are counted.
const HISTORY: &str = "doc.usage.turn-history";
/// A turn's cause where its first note has no kind that `doc.usage.seat.v1` takes.
const OTHER: &str = "other";
/// The fields of a turn's end that `last` shows as they are.
const ABOUT: [&str; 6] = [
    "role",
    "runtime",
    "family",
    "started_at",
    "ended_at",
    "duration_ms",
];

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct End {
    /// The end's place. Of two ends of one turn the first counts.
    place: u64,
    /// `YYYY-MM-DD` in UTC, by the hub's time.
    day: String,
    #[serde(rename = "for")]
    cause: String,
    /// The model as the bridge named it, which it does before the turn starts one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// The end says that no model was started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    not_started: bool,
    outcome: String,
    /// What else `last` shows of the turn.
    about: Map<String, Value>,
}

/// One turn. A run can come before the end.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Turn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<End>,
    #[serde(default, skip_serializing_if = "Runs::is_empty")]
    runs: Runs,
}

impl Turn {
    /// The model that ran. A run shows that one did, whatever the end says.
    fn model<'a>(&self, end: &'a End) -> Option<&'a String> {
        let ran = !end.not_started || !self.runs.is_empty();
        end.model.as_ref().filter(|_| ran)
    }

    /// Whether each side of every reading is known, of one run at least.
    fn is_read(&self) -> bool {
        let full = |t: &Tokens| t.0.is_some() && t.1.is_some();
        !self.runs.is_empty() && self.runs.values().all(full)
    }

    fn tokens(&self) -> Result<Tokens, String> {
        let mut sum = Tokens::default();
        for tokens in self.runs.values() {
            sum.add(*tokens)?;
        }
        Ok(sum)
    }
}

/// The event with the highest place that was folded.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Folded {
    place: u64,
    id: String,
}

/// `doc.usage.turns.<seat>.<YYYYMMDD>`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Turns {
    #[serde(default)]
    turns: BTreeMap<String, Turn>,
    /// Runs that name no turn, by the day of their own stamp.
    #[serde(default)]
    unnamed: Runs,
    #[serde(default)]
    folded: Folded,
}

/// The turns of one day, cause and model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Row {
    day: String,
    #[serde(rename = "for")]
    cause: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    turns: u64,
    tokens: Tokens,
    unknown: u64,
}

type RowKey = (Reverse<String>, String, bool, Option<String>);

impl Row {
    /// Newest day first; within a cause the row without a model last.
    fn key(&self) -> RowKey {
        let no_model = self.model.is_none();
        let day = Reverse(self.day.clone());
        (day, self.cause.clone(), no_model, self.model.clone())
    }

    fn merge(rows: &mut BTreeMap<RowKey, Row>, more: Row) -> Result<(), String> {
        match rows.entry(more.key()) {
            std::collections::btree_map::Entry::Vacant(free) => {
                free.insert(more);
            }
            std::collections::btree_map::Entry::Occupied(held) => {
                let held = held.into_mut();
                held.turns += more.turns;
                held.unknown += more.unknown;
                held.tokens.add(more.tokens)?;
            }
        }
        Ok(())
    }

    fn value(&self) -> Value {
        let mut row = json!({"day": self.day, "for": self.cause, "turns": self.turns});
        if let Some(model) = &self.model {
            row["model"] = json!(model);
        }
        if let Some(cost) = self.tokens.figure() {
            row["cost"] = cost;
        }
        if self.unknown > 0 {
            row["unknown"] = json!(self.unknown);
        }
        row
    }
}

/// The sums of one [`Turns`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Sums {
    outcomes: BTreeMap<String, u64>,
    tokens: Tokens,
    rows: Vec<Row>,
    /// The turn with the highest place, and that place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<(u64, Value)>,
    folded: Folded,
}

/// `doc.usage.turn-days.<seat>`: the sums by the day on which the turns began.
type Index = BTreeMap<String, Sums>;

/// What one event adds to its seat.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// The day of the private document that keeps it, `YYYYMMDD`.
    began: String,
    folded: Folded,
    what: What,
}

#[derive(Debug, Clone, PartialEq)]
enum What {
    End {
        turn: String,
        end: Box<End>,
    },
    Run {
        turn: Option<String>,
        tokens: Tokens,
    },
}

/// What `msg` adds and to which control seat. `None`: it is read and adds nothing, as a
/// worker's or a topic's, a legacy run, or a turn that only started. `Err`: it is refused.
pub fn read(msg: &Message) -> Result<Option<(String, Change)>, String> {
    let kind = msg.env.kind.as_str();
    if msg.env.v != 2 {
        return Err(format!("unsupported {kind} v{}", msg.env.v));
    }
    if !schema::accepts(&format!("{kind}.v2"), &msg.body) {
        return Err(format!("invalid {kind}.v2"));
    }
    match kind {
        RUN => read_run(msg),
        TURN => read_end(msg),
        _ => Err(format!("{kind} is not counted by seat")),
    }
}

fn folded(msg: &Message) -> Folded {
    Folded {
        place: msg.place.seq,
        id: msg.env.id.clone(),
    }
}

/// The day in a stamp, or in the stamp that a turn's id begins with. The schema gave both
/// their form.
fn day_of(stamp: &str) -> Result<String, String> {
    let day = stamp.get(..8).ok_or("no day in the stamp")?;
    Ok(day.to_owned())
}

fn read_run(msg: &Message) -> Result<Option<(String, Change)>, String> {
    bridge_host(msg)?;
    let run: ProviderTurnUsage =
        serde_json::from_value(msg.body.clone()).map_err(|e| format!("invalid {RUN}.v2: {e}"))?;
    run.validate().map_err(|e| e.to_string())?;
    let RunSeat::Parts(Seat::Control { name }) = run.seat else {
        return Ok(None);
    };
    let change = Change {
        began: day_of(run.turn.as_deref().unwrap_or(&run.at))?,
        folded: folded(msg),
        what: What::Run {
            turn: run.turn,
            tokens: Tokens(run.input_tokens, run.output_tokens),
        },
    };
    Ok(Some((name, change)))
}

fn read_end(msg: &Message) -> Result<Option<(String, Change)>, String> {
    let body = &msg.body;
    // An end can be published by another host's bridge than the one that ran the turn.
    if !msg.env.sender.starts_with("bridge.") {
        return Err("missing bridge host".into());
    }
    let seat: Seat = serde_json::from_value(body["seat"].clone())
        .map_err(|e| format!("invalid {TURN}.v2: {e}"))?;
    let (Seat::Control { name }, Some("ended" | "failed")) = (seat, body["phase"].as_str()) else {
        return Ok(None);
    };
    let text = |field: &str| body[field].as_str().map(str::to_owned);
    let turn = text("id").ok_or("no turn id")?;
    let outcome = text("outcome").ok_or("no outcome")?;
    let taken = msg.accepted_at().ok_or("no hub time of the turn's end")?;
    let not_started = body["ending"]["kind"] == "start-failed"
        || matches!(outcome.as_str(), "cannot-start" | "prep-failed" | "busy");
    let about = ABOUT
        .into_iter()
        .filter_map(|field| Some((field.to_owned(), body.get(field)?.clone())))
        .filter(|(_, value)| !value.is_null())
        .collect();
    let end = End {
        place: msg.place.seq,
        day: taken.format("%Y-%m-%d").to_string(),
        cause: cause(&body["notes"]),
        model: text("model").filter(|model| !model.is_empty()),
        not_started,
        outcome,
        about,
    };
    let change = Change {
        began: day_of(&turn)?,
        folded: folded(msg),
        what: What::End {
            turn,
            end: Box::new(end),
        },
    };
    Ok(Some((name, change)))
}

/// What a turn with these `notes` was for. The owner's message wins over a wake, and a
/// wake over the first note's kind.
fn cause(notes: &Value) -> String {
    let kinds = || notes.as_array().into_iter().flatten().map(|n| &n["kind"]);
    for first in ["said", "wake"] {
        if kinds().any(|kind| kind == first) {
            return first.to_owned();
        }
    }
    let fits = |kind: &&str| {
        kind.len() <= 64
            && kind.starts_with(|c: char| c.is_ascii_lowercase())
            && kind
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    let first = kinds().next().and_then(Value::as_str).filter(fits);
    first.unwrap_or(OTHER).to_owned()
}

impl Turns {
    /// Fold `change`, once however often it comes.
    fn apply(&mut self, change: &Change) {
        let event = &change.folded.id;
        let new = match &change.what {
            What::End { turn, end } => {
                let held = &mut self.turns.entry(turn.clone()).or_default().end;
                let new = held.as_ref().is_none_or(|held| end.place < held.place);
                if new {
                    *held = Some((**end).clone());
                }
                new
            }
            What::Run { turn, tokens } => {
                let runs = match turn {
                    Some(turn) => &mut self.turns.entry(turn.clone()).or_default().runs,
                    None => &mut self.unnamed,
                };
                let new = !runs.contains_key(event);
                if new {
                    runs.insert(event.clone(), *tokens);
                }
                new
            }
        };
        if new && change.folded > self.folded {
            self.folded = change.folded.clone();
        }
    }

    fn sums(&self, seat: &str) -> Result<Sums, String> {
        let mut sums = Sums {
            folded: self.folded.clone(),
            ..Sums::default()
        };
        for tokens in self.unnamed.values() {
            sums.tokens.add(*tokens)?;
        }
        let mut rows = BTreeMap::new();
        for (id, turn) in &self.turns {
            let tokens = turn.tokens()?;
            sums.tokens.add(tokens)?;
            let Some(end) = &turn.end else {
                continue;
            };
            *sums.outcomes.entry(end.outcome.clone()).or_default() += 1;
            let model = turn.model(end);
            let row = Row {
                day: end.day.clone(),
                cause: end.cause.clone(),
                model: model.cloned(),
                turns: 1,
                tokens,
                unknown: u64::from(model.is_some() && !turn.is_read()),
            };
            Row::merge(&mut rows, row)?;
            if sums.last.as_ref().is_none_or(|(at, _)| *at < end.place) {
                sums.last = Some((end.place, last(seat, id, turn, end)));
            }
        }
        sums.rows = rows.into_values().collect();
        Ok(sums)
    }
}

/// `last` of `doc.usage.seat.v1`. The bridge's `account` is a login and not the
/// fingerprint that the field takes, so it is left out.
fn last(seat: &str, id: &str, turn: &Turn, end: &End) -> Value {
    let mut last = json!(end.about);
    last["id"] = json!(id);
    last["seat"] = json!(seat);
    last["outcome"] = json!(end.outcome);
    if let Some(model) = turn.model(end) {
        last["model"] = json!(model);
    }
    if turn.is_read()
        && let Ok(Tokens(input, output)) = turn.tokens()
    {
        last["input_tokens"] = json!(input);
        last["output_tokens"] = json!(output);
    }
    // Its list of roles is shorter than the bridge's: one that it lacks is left out.
    let fits = json!({"seat": seat, "folded": {"place": 1, "id": "x"}, "last": last});
    if !schema::accepts("doc.usage.seat.v1", &fits)
        && let Some(fields) = last.as_object_mut()
    {
        fields.remove("role");
    }
    last
}

/// The public document of `seat`, with its newest `keep` days that have a turn.
fn document(seat: &str, index: &Index, keep: NonZeroUsize) -> Result<Value, String> {
    let mut outcomes = BTreeMap::<&str, u64>::new();
    let mut tokens = Tokens::default();
    let mut rows = BTreeMap::new();
    for sums in index.values() {
        for (outcome, turns) in &sums.outcomes {
            *outcomes.entry(outcome).or_default() += turns;
        }
        tokens.add(sums.tokens)?;
        for row in &sums.rows {
            Row::merge(&mut rows, row.clone())?;
        }
    }
    let mut shown = BTreeSet::new();
    let days: Vec<Value> = rows
        .values()
        .take_while(|row| {
            shown.insert(&row.day);
            shown.len() <= keep.get()
        })
        .map(Row::value)
        .collect();
    let folded = index.values().map(|sums| &sums.folded).max();
    let mut body = json!({
        "seat": seat,
        "turns": outcomes.values().sum::<u64>(),
        "outcomes": outcomes,
        "folded": folded,
        "days": days,
    });
    for (field, sum) in [("input_tokens", tokens.0), ("output_tokens", tokens.1)] {
        if let Some(sum) = sum {
            body[field] = json!(sum);
        }
    }
    let lasts = index.values().filter_map(|sums| sums.last.as_ref());
    if let Some((_, last)) = lasts.max_by_key(|(place, _)| *place) {
        body["last"] = last.clone();
    }
    if !schema::accepts("doc.usage.seat.v1", &body) {
        return Err(format!(
            "the figures of {seat} do not fit doc.usage.seat.v1"
        ));
    }
    Ok(body)
}

async fn load<T: DeserializeOwned + Default>(
    hub: &dyn Hub,
    name: &str,
) -> Result<(Option<Doc>, T)> {
    let doc = hub.doc_get(name).await?;
    let value = match &doc {
        Some(doc) => {
            serde_json::from_value(doc.value.clone()).with_context(|| format!("reading {name}"))?
        }
        None => T::default(),
    };
    Ok((doc, value))
}

/// Write `value` over `held` where it differs. `false`: another write came between.
async fn put(hub: &dyn Hub, name: &str, held: Option<&Doc>, value: Value) -> Result<bool> {
    let written = match held {
        Some(doc) if doc.value == value => return Ok(true),
        Some(doc) => hub.doc_update(name, value, doc.revision).await,
        None => hub.doc_create(name, value).await,
    };
    match written {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Keep `change` and state its seat's figures. Also for one that is kept already: a stop
/// can have come between the writes, and each is made only where it is missing. The inner
/// `Err` refuses it, with nothing written.
pub async fn count(
    hub: &dyn Hub,
    keep: NonZeroUsize,
    seat: &str,
    change: &Change,
) -> Result<Result<(), String>> {
    let token = key_token(seat).map_err(anyhow::Error::msg)?;
    let turns_name = format!("doc.usage.turns.{token}.{}", change.began);
    let index_name = format!("doc.usage.turn-days.{token}");
    // The key of a public document is the seat's name as it is.
    let name = format!("doc.usage.seat.{seat}");
    loop {
        let (turns_doc, mut turns) = load::<Turns>(hub, &turns_name).await?;
        let (index_doc, mut index) = load::<Index>(hub, &index_name).await?;
        let public = hub.doc_get(&name).await?;
        turns.apply(change);
        let sums = match turns.sums(seat) {
            Ok(sums) => sums,
            Err(why) => return Ok(Err(why)),
        };
        index.insert(change.began.clone(), sums);
        let body = match document(seat, &index, keep) {
            Ok(body) => body,
            Err(why) => return Ok(Err(why)),
        };
        if put(hub, &turns_name, turns_doc.as_ref(), json!(turns)).await?
            && put(hub, &index_name, index_doc.as_ref(), json!(index)).await?
            && put(hub, &name, public.as_ref(), body).await?
        {
            return Ok(Ok(()));
        }
    }
}

/// Once: count the events that the hub still has from before usage counted by seat, as
/// [`crate::task::count_history`] does by task. The marker is written last, so a stop on
/// the way starts it over, which counts nothing twice.
pub async fn count_history(hub: &dyn Hub, keep: NonZeroUsize) -> Result<()> {
    if hub.doc_get(HISTORY).await?.is_some() {
        return Ok(());
    }
    let mut earlier = Earlier::open(hub, &[RUN, TURN]).await?;
    while let Some(msg) = earlier.next(hub).await? {
        let id = &msg.env.id;
        let counted = match read(&msg) {
            Ok(Some((seat, change))) => count(hub, keep, &seat, &change).await,
            Ok(None) => continue,
            Err(why) => Ok(Err(why)),
        };
        match counted {
            Ok(Ok(())) => {}
            Ok(Err(why)) => tracing::warn!(id, why, "an earlier event is refused"),
            Err(e) if e.is::<HubError>() => return Err(e),
            // One bad record does not keep the unit from its other work.
            Err(e) => tracing::warn!(id, "an earlier event is not counted: {e:#}"),
        }
    }
    if earlier.gone > 0 || earlier.unread > 0 {
        tracing::warn!(
            gone = earlier.gone,
            unread = earlier.unread,
            "earlier turns could not be counted: the hub no longer holds them, or they cannot be read"
        );
    }
    match hub
        .doc_create(HISTORY, json!({ "through": earlier.tail.seq }))
        .await
    {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}
