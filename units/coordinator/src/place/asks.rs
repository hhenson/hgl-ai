//! What a person or the controller says of a standing role's place: the operator's
//! `pin-seat` and `release-seat` (override.coordinator.v3), and the controller's
//! `req.coordinator.move`. Each is taken once, by its id, in the write of the document that
//! it changes.
use super::{
    Asked, CONTROLLER, Now, Pin, Record, Taken,
    serve::{At, Facts, current, load, store, tell},
};
use crate::{dispatch::Reading, redact::single_line, schema::accepts};
use anyhow::{Context, Result, bail};
use hgl_ai_kit::{
    Hub, HubError, Message, Reply, Revision, Seat, State,
    clock::utc_stamp,
    hub::is_host,
    way::{Changed, WayOutcome},
};
use serde_json::{Value, json};

const PIN: &str = "pin-seat";
const RELEASE: &str = "release-seat";
pub(crate) const WAYS: [&str; 2] = [PIN, RELEASE];
pub(crate) const MOVE: &str = "req.coordinator.move";
/// The bound of a refusal's text.
const REFUSAL: usize = 1024;

enum Way {
    Pin { account: String, model: String },
    Release { at: u64 },
}

/// An operator's override of a role's place.
struct Ask {
    request: String,
    by: String,
    seat: String,
    way: Way,
    reason: String,
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn read(req: &Message) -> Result<Ask, String> {
    let b = &req.body;
    if req.env.sender != "operator" {
        return Err("only the operator pins or releases a role".into());
    }
    if req.env.v != 3 || !accepts("override.coordinator.v3", b) {
        return Err("not an override.coordinator.v3".into());
    }
    let way = match b["way"].as_str() {
        Some(PIN) => Way::Pin {
            account: text(&b["value"]["account"]),
            model: text(&b["value"]["model"]),
        },
        _ => Way::Release {
            at: b["item"]["at"].as_u64().unwrap_or_default(),
        },
    };
    Ok(Ask {
        request: req.env.id.clone(),
        by: req.env.sender.clone(),
        seat: text(&b["item"]["id"]),
        way,
        reason: text(&b["reason"]),
    })
}

impl Ask {
    fn pin(&self, account: &str, model: &str, at: &str) -> Pin {
        Pin {
            account: account.into(),
            model: model.into(),
            request: self.request.clone(),
            by: self.by.clone(),
            at: at.into(),
            reason: self.reason.clone(),
        }
    }

    fn taken(&self, at: &str, before: Option<Pin>) -> Taken {
        let way = match self.way {
            Way::Pin { .. } => PIN,
            Way::Release { .. } => RELEASE,
        };
        Taken {
            request: self.request.clone(),
            way: way.into(),
            at: at.into(),
            before,
        }
    }

    fn taken_in<'a>(&self, record: &'a Record) -> Option<&'a Taken> {
        record.taken.iter().find(|t| t.request == self.request)
    }

    /// The write that took the pin only followed the account to its new host. The place
    /// is still to say that the pin holds the role there.
    fn half_taken(&self, record: &Record) -> bool {
        let pin = record.pin.as_ref().filter(|p| p.request == self.request);
        pin.is_some_and(|p| p.at == record.since) && record.cause == "rules"
    }

    /// The kit's record is made from this. It is the same each time, whatever pin stands
    /// by then.
    fn changed(&self, taken: &Taken) -> Changed {
        let after = match &self.way {
            Way::Pin { account, model } => Some(json!(self.pin(account, model, &taken.at))),
            Way::Release { .. } => None,
        };
        Changed {
            before: taken.before.as_ref().map(|pin| json!(pin)),
            after,
            ..Changed::default()
        }
    }
}

/// Take a pin or a release. `None`: the outcome is not known, so the kit asks again.
pub(crate) async fn way(
    hub: &dyn Hub,
    reading: impl Fn() -> Reading,
    req: &Message,
    tries: usize,
) -> Option<WayOutcome> {
    let ask = match read(req) {
        Ok(ask) => ask,
        Err(why) => return Some(WayOutcome::Refused(why)),
    };
    // A release is for the document that the operator read. This unit's own writes on the
    // way to it do not make it late.
    let mut read_at = match ask.way {
        Way::Release { at } => Some(Revision(at)),
        Way::Pin { .. } => None,
    };
    for _ in 0..tries {
        match take(hub, reading(), &ask, &mut read_at).await {
            Ok(Ok(changed)) => return Some(WayOutcome::Done(changed)),
            Ok(Err(why)) => return Some(WayOutcome::Refused(single_line(&why, REFUSAL))),
            Err(e) => {
                let why = single_line(&format!("{e:#}"), REFUSAL);
                eprintln!("coordinator: {} is not taken yet: {why}", ask.request);
            }
        }
    }
    None
}

async fn take(
    hub: &dyn Hub,
    reading: Reading,
    ask: &Ask,
    read_at: &mut Option<Revision>,
) -> Result<Result<Changed, String>> {
    let found = load(hub, &ask.seat).await?;
    // What was taken stays so, whatever the rules say by now.
    let mut done = None;
    if let Some((record, _)) = &found
        && let Some(taken) = ask.taken_in(record)
    {
        let changed = ask.changed(taken);
        if !ask.half_taken(record) {
            return Ok(Ok(changed));
        }
        done = Some(changed);
    }
    let facts = Facts::read(hub, reading).await?;
    let (at, next) = match &ask.way {
        // It needs no row: a pin can be ended while the list has a fault.
        Way::Release { .. } => {
            let Some(mut at) = found else {
                return Ok(Err(no_role(&facts, &ask.seat)));
            };
            if let Some(expected) = read_at.filter(|expected| *expected != at.1) {
                return Ok(Err(format!(
                    "the place of {} is at revision {} now, not {}: read it again by \
                     hgl-ai coordinator why --seat {}",
                    ask.seat, at.1.0, expected.0, ask.seat
                )));
            }
            if at.0.pin.is_none() {
                return Ok(Err(format!("{} is not pinned", ask.seat)));
            }
            at = tell(hub, &facts.rules, at).await?;
            *read_at = Some(at.1);
            // The rule chooses again at the next look, from where the role is.
            let mut next = at.0.clone();
            let before = next.pin.take();
            let stamp = utc_stamp(hub.clock().now());
            next.taken.push(ask.taken(&stamp, before));
            (at, next)
        }
        Way::Pin { account, model } => {
            let Some(row) = facts.roles.of(&ask.seat) else {
                return Ok(done.ok_or_else(|| no_role(&facts, &ask.seat)));
            };
            let spots = facts.spots(row);
            let now = facts.now(row, &spots);
            let Some(to) = now.find(account, model) else {
                return Ok(done.ok_or_else(|| no_place(&spots, &ask.seat, account, model)));
            };
            let at = current(hub, &facts, row).await?;
            facts.judge(&at.0)?;
            let at = tell(hub, &facts.rules, at).await?;
            let mut pinned = at.0.clone();
            if ask.taken_in(&pinned).is_none() {
                let stamp = utc_stamp(now.at);
                let before = pinned.pin.replace(ask.pin(account, model, &stamp));
                pinned.taken.push(ask.taken(&stamp, before));
            }
            // The first write has the pin, also where it only follows the account: a wait
            // there is that of the pinned place.
            let at = on_host(hub, &facts, &now, at, &pinned, to).await?;
            let next = if at.0.number == pinned.number {
                pinned
            } else {
                at.0.clone()
            };
            let next = next.taken_to(&now, to, "pin", &ask.reason, &ask.request);
            (at, next)
        }
    };
    let taken = ask.taken_in(&next).cloned();
    let at = store(hub, Some(&at), next).await?;
    // It is taken. What is still to be told is in the document, and the watcher tells it.
    said(tell(hub, &facts.rules, at).await);
    match taken {
        Some(taken) => Ok(Ok(ask.changed(&taken))),
        None => bail!("the override was not added"),
    }
}

/// Where the ask names the place where the role is and its account has another host now,
/// follow it first, as `next`, which is the document with what was asked. That move is the
/// rules' and not the ask's, which then moves nothing.
async fn on_host(
    hub: &dyn Hub,
    facts: &Facts,
    now: &Now<'_>,
    at: At,
    next: &Record,
    to: usize,
) -> Result<At> {
    let there = &now.spots[to].place;
    if !at.0.place.is(&there.account, &there.model) || at.0.place.host == there.host {
        return Ok(at);
    }
    let at = store(hub, Some(&at), next.follows(now, to)).await?;
    tell(hub, &facts.rules, at).await
}

fn said(told: Result<At>) {
    if let Err(e) = told {
        let why = single_line(&format!("{e:#}"), REFUSAL);
        eprintln!("coordinator: a move is not told yet: {why}");
    }
}

fn no_role(facts: &Facts, seat: &str) -> String {
    match facts.roles.faults.get(seat) {
        Some(why) => format!("the row of {seat} in the rules has a fault: {why}"),
        None => format!("there is no standing role {seat} in the rules"),
    }
}

fn no_place(spots: &[super::Spot], seat: &str, account: &str, model: &str) -> String {
    let list: Vec<_> = spots.iter().map(|s| s.place.named()).collect();
    format!(
        "{account} ({model}) is no place of {seat}: its list is {}",
        list.join(", ")
    )
}

/// What the controller asks for.
struct Move {
    request: String,
    seat: String,
    account: String,
    model: String,
    reason: String,
}

fn read_move(m: &Message) -> Result<Move, String> {
    let b = &m.body;
    if m.env.v != 1 || !accepts("req.coordinator.move.v1", b) {
        return Err("not a req.coordinator.move.v1".into());
    }
    let bridge = m.env.sender.strip_prefix("bridge.").is_some_and(is_host);
    let seat = m.env.from_seat();
    let control = matches!(seat, Some(Seat::Control { .. } | Seat::Topic { .. }));
    if !bridge || !control || m.env.role.as_deref() != Some(CONTROLLER) {
        return Err("only the controller asks for the place of a role".into());
    }
    let reason = text(&b["reason"]);
    if reason.trim().is_empty() {
        return Err("it gives no reason".into());
    }
    Ok(Move {
        request: m.env.id.clone(),
        seat: text(&b["seat"]),
        account: text(&b["account"]),
        model: text(&b["model"]),
        reason,
    })
}

/// This unit's own record of what an ask was answered.
fn answer_key(request: &str) -> String {
    format!("doc.coordinator.move.{request}")
}

/// Keep the answer to an ask. The first one stands, and is given.
pub(super) async fn keep(hub: &dyn Hub, request: &str, answer: Value) -> Result<Value> {
    let key = answer_key(request);
    match hub.doc_create(&key, answer.clone()).await {
        Ok(_) => Ok(answer),
        Err(HubError::Conflict { .. }) => {
            let first = hub.doc_get(&key).await?;
            Ok(first.context("the answer to an ask has gone")?.value)
        }
        Err(e) => Err(e.into()),
    }
}

/// Whether the outcome of an ask is not known yet. The kit then gives the request again,
/// and no answer goes out: a refusal could be of a move that was made.
pub(crate) fn open(req: &Message, reply: &Reply) -> bool {
    req.env.kind == MOVE && reply.state == State::Accepted
}

/// `req.coordinator.move`: the controller asks that a role serve at another place. A reply
/// `accepted` is for `open` alone.
pub(crate) async fn request(
    hub: &dyn Hub,
    reading: impl Fn() -> Reading,
    req: &Message,
    tries: usize,
) -> Reply {
    let ask = match read_move(req) {
        Ok(ask) => ask,
        Err(why) => return Reply::refused(why),
    };
    for _ in 0..tries {
        match answered(hub, reading(), &ask).await {
            Ok(reply) => return reply,
            Err(e) => {
                let why = single_line(&format!("{e:#}"), REFUSAL);
                eprintln!("coordinator: {} has no outcome yet: {why}", ask.request);
            }
        }
    }
    Reply::accepted()
}

async fn answered(hub: &dyn Hub, reading: Reading, ask: &Move) -> Result<Reply> {
    // The answer is saved before the document loses the ask or its number. So with none
    // after this read, the document as it was read has the ask, or it was never taken. One
    // that cannot be read stands in the way of no answer that is saved.
    let found = load(hub, &ask.seat).await;
    let (answer, before) = match hub.doc_get(&answer_key(&ask.request)).await? {
        Some(saved) => (saved.value, true),
        None => {
            let (answer, before) = match serve_at(hub, reading, ask, found?).await? {
                Ok((number, before)) => (json!({"number":number}), before),
                Err(why) => (json!({"refused":single_line(&why, REFUSAL)}), false),
            };
            let first = keep(hub, &ask.request, answer.clone()).await?;
            let before = before || first != answer;
            (first, before)
        }
    };
    let reply = match answer["refused"].as_str() {
        Some(why) => Reply::refused(why),
        None => Reply::value(answer),
    };
    Ok(Reply {
        repeated: before,
        ..reply
    })
}

/// The number of the place where the role serves for this ask, and whether it was taken
/// before. Or why it is not.
async fn serve_at(
    hub: &dyn Hub,
    reading: Reading,
    ask: &Move,
    found: Option<At>,
) -> Result<Result<(u64, bool), String>> {
    // What was taken stays so, whatever the rules say by now.
    if let Some((record, _)) = &found
        && let Some(asked) = &record.asked
        && asked.request == ask.request
    {
        return Ok(Ok((record.number, true)));
    }
    let facts = Facts::read(hub, reading).await?;
    let Some(row) = facts.roles.of(&ask.seat) else {
        return Ok(Err(no_role(&facts, &ask.seat)));
    };
    let spots = facts.spots(row);
    let now = facts.now(row, &spots);
    let (account, model) = (&ask.account, &ask.model);
    let Some(to) = now.find(account, model) else {
        return Ok(Err(no_place(&spots, &ask.seat, account, model)));
    };
    let there = &spots[to];
    if !there.open() {
        return Ok(Err(format!("it has no room: {}", there.lacks())));
    }
    if !there.over(now.margins) {
        return Ok(Err(format!("it is near its stop: {}", there.figures())));
    }
    // The write below is for the document as it was read before the answer.
    let at = match found {
        Some(at) => at,
        None => current(hub, &facts, row).await?,
    };
    facts.judge(&at.0)?;
    // A pin to a place that the row no longer has is over.
    let pin = at.0.pin.as_ref();
    if let Some(pin) = pin.filter(|p| now.find(&p.account, &p.model).is_some()) {
        return Ok(Err(format!(
            "{} is pinned to {} ({}) by {}",
            ask.seat, pin.account, pin.model, pin.by
        )));
    }
    let at = tell(hub, &facts.rules, at).await?;
    let next = at.0.clone();
    let at = on_host(hub, &facts, &now, at, &next, to).await?;
    let old = Record {
        pin: None,
        ..at.0.clone()
    };
    let mut next = old.taken_to(&now, to, "asked", &ask.reason, &ask.request);
    next.asked = Some(Asked {
        request: ask.request.clone(),
        at: utc_stamp(hub.clock().now()),
        reason: ask.reason.clone(),
    });
    let number = next.number;
    let at = store(hub, Some(&at), next).await?;
    said(tell(hub, &facts.rules, at).await);
    Ok(Ok((number, false)))
}
