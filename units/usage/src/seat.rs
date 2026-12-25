//! The turns of each control seat and what they cost (`doc.usage.seat.v1`), counted from
//! `evt.bridge.turn`, v2 and v3, and `evt.roles.run.v2` (hgl-ai#3991).
//!
//! Three kinds of document are private to usage. `doc.usage.turns.<seat>.<YYYYMMDD>` keeps
//! the turns that began that day by their id, each with its runs by the id of their event,
//! so the same events give the same figures in any order and however often they come. A
//! turn's id begins with its start, so its end and its runs find one document.
//! `doc.usage.turn-days.<seat>.<YYYYMM>` has the sums of each of those, and
//! `doc.usage.turn-months.<seat>` the totals of each month: under 1 KiB a month, so it
//! stays far below the hub's limit. The public document is made from these two.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use anyhow::{Context, Result};
use hgl_ai_kit::{Doc, Hub, HubError, Message, Seat, key_token};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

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
/// The longest `model` that `doc.usage.seat.v1` takes.
const MODEL_CHARS: usize = 128;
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
    /// The model that the bridge stamped on the first run, and that run's place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamped: Option<(u64, String)>,
}

impl Turn {
    /// The model that ran: the end's or, where that names none, the run's. A run shows
    /// that one did, whatever the end says.
    fn model<'a>(&'a self, end: &'a End) -> Option<&'a String> {
        let ran = !end.not_started || !self.runs.is_empty();
        let stamped = self.stamped.as_ref().map(|(_, model)| model);
        end.model.as_ref().or(stamped).filter(|_| ran)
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

    fn merge(rows: &mut Rows, more: Row) -> Result<(), String> {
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

type Rows = BTreeMap<RowKey, Row>;

/// The sums at the top of the document, of some of a seat's turns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Totals {
    outcomes: BTreeMap<String, u64>,
    tokens: Tokens,
    /// The turn with the highest place, and that place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<(u64, Value)>,
    folded: Folded,
    /// The newest day of their rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    newest: Option<String>,
}

impl Totals {
    fn of<'a>(parts: impl Iterator<Item = &'a Totals>) -> Result<Self, String> {
        let mut all = Self::default();
        for part in parts {
            for (outcome, turns) in &part.outcomes {
                *all.outcomes.entry(outcome.clone()).or_default() += turns;
            }
            all.tokens.add(part.tokens)?;
            all.see_last(part.last.as_ref());
            all.folded = all.folded.max(part.folded.clone());
            all.newest = all.newest.max(part.newest.clone());
        }
        Ok(all)
    }

    fn see_last(&mut self, turn: Option<&(u64, Value)>) {
        if let Some(turn) = turn
            && self.last.as_ref().is_none_or(|held| held.0 < turn.0)
        {
            self.last = Some(turn.clone());
        }
    }
}

/// The sums of one [`Turns`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Sums {
    totals: Totals,
    rows: Vec<Row>,
}

/// `doc.usage.turn-days.<seat>.<YYYYMM>`: the sums by the day on which the turns began.
type Month = BTreeMap<String, Sums>;

/// `doc.usage.turn-months.<seat>`: the totals of each [`Month`], without its rows.
type Months = BTreeMap<String, Totals>;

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
        model: String,
        tokens: Tokens,
    },
}

/// What `msg` adds and to which control seat. `None`: it is read and adds nothing, as a
/// worker's or a topic's, a legacy run, or a turn that only started. `Err`: it is refused.
pub fn read(msg: &Message) -> Result<Option<(String, Change)>, String> {
    let kind = msg.env.kind.as_str();
    let v = msg.env.v;
    // A turn's v3 differs from v2 only in the ending kind `refused` (hgl-ai#4656).
    if v != 2 && (kind, v) != (TURN, 3) {
        return Err(format!("unsupported {kind} v{v}"));
    }
    if !schema::accepts(&format!("{kind}.v{v}"), &msg.body) {
        return Err(format!("invalid {kind}.v{v}"));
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
            model: short_model(run.model, &msg.env.id),
            tokens: Tokens(run.input_tokens, run.output_tokens),
        },
    };
    Ok(Some((name, change)))
}

/// `model` as `doc.usage.seat.v1` takes it. A run's name has no limit in its contract: a
/// longer one is cut and ends in `…` and 16 hex digits of the whole name's SHA-256, so two
/// models stay two rows. Without a name its turn would be shown as one that ran no model.
pub(crate) fn short_model(model: String, id: &str) -> String {
    if model.chars().count() <= MODEL_CHARS {
        return model;
    }
    tracing::warn!(
        id,
        "a run's model has over {MODEL_CHARS} characters: it is cut"
    );
    let digest = format!("{:x}", Sha256::digest(&model));
    let end = format!("…{}", &digest[..16]);
    let kept = MODEL_CHARS - end.chars().count();
    model.chars().take(kept).chain(end.chars()).collect()
}

fn read_end(msg: &Message) -> Result<Option<(String, Change)>, String> {
    let body = &msg.body;
    // An end can be published by another host's bridge than the one that ran the turn.
    if !msg.env.sender.starts_with("bridge.") {
        return Err("missing bridge host".into());
    }
    // The contract's reader check of `idle`, of every seat's turn.
    if body.get("idle").is_some()
        && !(body["phase"] == "ended"
            && body["outcome"] == "clean"
            && body["seat"]["kind"] == "worker"
            && body["notes"].as_array().is_some_and(|n| !n.is_empty()))
    {
        return Err("idle on a turn that cannot state it".into());
    }
    let seat: Seat = serde_json::from_value(body["seat"].clone())
        .map_err(|e| format!("invalid {TURN}.v{}: {e}", msg.env.v))?;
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
            What::Run {
                turn,
                model,
                tokens,
            } => {
                let runs = match turn {
                    Some(turn) => {
                        let turn = self.turns.entry(turn.clone()).or_default();
                        let place = change.folded.place;
                        if turn.stamped.as_ref().is_none_or(|held| place < held.0) {
                            turn.stamped = Some((place, model.clone()));
                        }
                        &mut turn.runs
                    }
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
        let mut totals = Totals {
            folded: self.folded.clone(),
            ..Totals::default()
        };
        for tokens in self.unnamed.values() {
            totals.tokens.add(*tokens)?;
        }
        let mut rows = Rows::new();
        for (id, turn) in &self.turns {
            let tokens = turn.tokens()?;
            totals.tokens.add(tokens)?;
            let Some(end) = &turn.end else {
                continue;
            };
            *totals.outcomes.entry(end.outcome.clone()).or_default() += 1;
            let model = turn.model(end);
            let ran = model.is_some() || !turn.runs.is_empty();
            let row = Row {
                day: end.day.clone(),
                cause: end.cause.clone(),
                model: model.cloned(),
                turns: 1,
                tokens,
                unknown: u64::from(ran && !turn.is_read()),
            };
            Row::merge(&mut rows, row)?;
            totals.see_last(Some(&(end.place, last(seat, id, turn, end))));
        }
        let rows: Vec<Row> = rows.into_values().collect();
        totals.newest = rows.iter().map(|row| row.day.clone()).max();
        Ok(Sums { totals, rows })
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

/// The oldest day to show: the `keep`th newest in `rows`. `None`: there are fewer.
fn oldest(rows: &Rows, keep: NonZeroUsize) -> Option<&String> {
    let mut days: Vec<&String> = rows.values().map(|row| &row.day).collect();
    // In the order of the rows, newest first.
    days.dedup();
    days.get(keep.get() - 1).copied()
}

/// The public document of `seat`, with the newest `keep` days of `rows`.
fn document(seat: &str, all: &Totals, rows: &Rows, keep: NonZeroUsize) -> Result<Value, String> {
    let oldest = oldest(rows, keep);
    let days: Vec<Value> = rows
        .values()
        .filter(|row| oldest.is_none_or(|oldest| row.day >= *oldest))
        .map(Row::value)
        .collect();
    let mut body = json!({
        "seat": seat,
        "turns": all.outcomes.values().sum::<u64>(),
        "outcomes": all.outcomes,
        "folded": all.folded,
        "days": days,
    });
    for (field, sum) in [
        ("input_tokens", all.tokens.0),
        ("output_tokens", all.tokens.1),
    ] {
        if let Some(sum) = sum {
            body[field] = json!(sum);
        }
    }
    if let Some((_, last)) = &all.last {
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

/// The rows of the newest `keep` days, and maybe older ones. It reads no more months than
/// those take: a month whose newest row is older than all of them has none to add. `own`
/// is the month at hand, which may not be written yet.
async fn newest_rows(
    hub: &dyn Hub,
    token: &str,
    months: &Months,
    own: (&str, &Month),
    keep: NonZeroUsize,
) -> Result<Result<Rows, String>> {
    let mut order: Vec<(&String, &String)> = months
        .iter()
        .filter_map(|(name, totals)| Some((totals.newest.as_ref()?, name)))
        .collect();
    order.sort_unstable_by(|a, b| b.cmp(a));
    let mut rows = Rows::new();
    for (newest, name) in order {
        if oldest(&rows, keep).is_some_and(|oldest| newest < oldest) {
            break;
        }
        let read;
        let month = if name == own.0 {
            own.1
        } else {
            read = load::<Month>(hub, &month_name(token, name)).await?.1;
            &read
        };
        for row in month.values().flat_map(|sums| &sums.rows) {
            if let Err(why) = Row::merge(&mut rows, row.clone()) {
                return Ok(Err(why));
            }
        }
    }
    Ok(Ok(rows))
}

fn month_name(token: &str, month: &str) -> String {
    format!("doc.usage.turn-days.{token}.{month}")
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
    let parts = Seat::Control {
        name: seat.to_owned(),
    };
    let name = format!(
        "doc.usage.seat.{}",
        parts.key().map_err(anyhow::Error::msg)?
    );
    let token = key_token(seat).map_err(anyhow::Error::msg)?;
    let began = &change.began;
    let own = began.get(..6).context("no month in the day")?;
    let turns_name = format!("doc.usage.turns.{token}.{began}");
    let month_name = month_name(&token, own);
    let months_name = format!("doc.usage.turn-months.{token}");
    loop {
        // The months first: a write of any other month's by another instance shows there.
        let (months_doc, mut months) = load::<Months>(hub, &months_name).await?;
        let (month_doc, mut month) = load::<Month>(hub, &month_name).await?;
        let (turns_doc, mut turns) = load::<Turns>(hub, &turns_name).await?;
        let public = hub.doc_get(&name).await?;
        turns.apply(change);
        // Each level is made anew from the one below, so a late event corrects them all.
        let mut fold = || {
            month.insert(began.clone(), turns.sums(seat)?);
            let totals = Totals::of(month.values().map(|sums| &sums.totals))?;
            months.insert(own.to_owned(), totals);
            Totals::of(months.values())
        };
        let all = match fold() {
            Ok(all) => all,
            Err(why) => return Ok(Err(why)),
        };
        let rows = newest_rows(hub, &token, &months, (own, &month), keep).await?;
        let body = match rows.and_then(|rows| document(seat, &all, &rows, keep)) {
            Ok(body) => body,
            Err(why) => return Ok(Err(why)),
        };
        if put(hub, &turns_name, turns_doc.as_ref(), json!(turns)).await?
            && put(hub, &month_name, month_doc.as_ref(), json!(month)).await?
            && put(hub, &months_name, months_doc.as_ref(), json!(months)).await?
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
