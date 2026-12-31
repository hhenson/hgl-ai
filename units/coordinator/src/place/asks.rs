//! What a person or the controller says of a standing role's place: the operator's
//! `pin-seat` and `release-seat` (override.coordinator.v3), and the controller's
//! `req.coordinator.move`. Each is taken once, by its id, in the write of the document that
//! it changes.
use super::{
    Asked, CONTROLLER, Pin, Record, Taken,
    serve::{At, Facts, current, store, tell},
};
use crate::{dispatch::Reading, redact::single_line, schema::accepts};
use anyhow::{Result, bail};
use hgl_ai_kit::{
    Hub, HubError, Message, Reply, Revision, Seat,
    clock::utc_stamp,
    hub::is_host,
    way::{Changed, WayOutcome},
};
use serde_json::{Value, json};

const PIN: &str = "pin-seat";
const RELEASE: &str = "release-seat";
pub(crate) const WAYS: [&str; 2] = [PIN, RELEASE];
pub(crate) const MOVE: &str = "req.coordinator.move";
/// Writes that the rules can call for before an ask is taken, at most.
const WRITES: usize = 4;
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
    let facts = Facts::read(hub, reading).await?;
    let Some(row) = facts.roles.of(&ask.seat) else {
        return Ok(Err(no_role(&ask.seat)));
    };
    let mut at = current(hub, &facts, row).await?;
    if let Some(taken) = at.0.taken.iter().find(|t| t.request == ask.request) {
        return Ok(Ok(ask.changed(taken)));
    }
    if let Some(expected) = *read_at {
        if at.1 != expected {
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
    }
    let now = utc_stamp(hub.clock().now());
    let next = match &ask.way {
        Way::Release { .. } => {
            // The rule chooses again at the next look, from where the role is.
            let mut next = at.0.clone();
            next.taken.push(ask.taken(&now, next.pin.take()));
            next
        }
        Way::Pin { account, model } => {
            let spots = facts.spots(row)?;
            let rule = facts.now(&spots);
            at = follow(hub, &facts, at, &rule, false).await?;
            let Some(to) = rule.find(account, model) else {
                return Ok(Err(no_place(&spots, &ask.seat, account, model)));
            };
            let mut next = at.0.clone();
            let before = next.pin.replace(ask.pin(account, model, &now));
            next.taken.push(ask.taken(&now, before));
            if next.place.is(account, model) {
                next.asked = None;
                next.stays("pin", &ask.reason, &ask.request, rule.rules);
                if let Some(waits) = &next.waits {
                    next.waits = Some(rule.wait(next.pin.as_ref(), waits.since.clone()));
                }
            } else {
                let closed = spots[to].closed();
                next = next.moved(&rule, to, "pin", &ask.reason, closed);
                next.request = Some(ask.request.clone());
            }
            next
        }
    };
    let taken = next.taken.last().cloned();
    at = store(hub, Some(&at), next).await?;
    // It is taken. What is still to be told is in the document, and the watcher tells it.
    said(tell(hub, &facts.rules, at).await);
    match taken {
        Some(taken) => Ok(Ok(ask.changed(&taken))),
        None => bail!("the override was not added"),
    }
}

/// Bring the document to what the rules say of the place where the role is, before an ask
/// changes it: a move that only follows the account has a cause of its own. With `waits`
/// also end a wait that has room.
async fn follow(
    hub: &dyn Hub,
    facts: &Facts,
    mut at: At,
    now: &super::Now<'_>,
    waits: bool,
) -> Result<At> {
    for _ in 0..WRITES {
        at = tell(hub, &facts.rules, at).await?;
        let next = at.0.next(now).filter(|next| {
            let moves = next.number != at.0.number;
            let ends = at.0.waits.is_some() && (moves || next.waits.is_none());
            (moves && next.cause == "rules") || (waits && ends)
        });
        match next {
            Some(next) => at = store(hub, Some(&at), next).await?,
            None => return Ok(at),
        }
    }
    bail!("the place of {} does not settle", at.0.seat)
}

fn said(told: Result<At>) {
    if let Err(e) = told {
        let why = single_line(&format!("{e:#}"), REFUSAL);
        eprintln!("coordinator: a move is not told yet: {why}");
    }
}

fn no_role(seat: &str) -> String {
    format!("there is no standing role {seat} in the rules")
}

fn no_place(spots: &[super::Spot], seat: &str, account: &str, model: &str) -> String {
    let list: Vec<_> = spots.iter().map(|s| s.place.named()).collect();
    format!(
        "{account} ({model}) is no place of {seat}: its list is {}",
        list.join(", ")
    )
}

impl Record {
    /// A pin or an ask took the place where the role is already: no move and no event.
    fn stays(&mut self, cause: &str, reason: &str, request: &str, rules: u64) {
        self.cause = cause.into();
        self.reason = single_line(reason, super::REASON);
        self.request = Some(request.into());
        self.rules = rules;
    }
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

/// Keep the answer to an ask. The first one stands.
pub(super) async fn keep(hub: &dyn Hub, request: &str, answer: Value) -> Result<()> {
    match hub.doc_create(&answer_key(request), answer).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// `req.coordinator.move`: the controller asks that a role serve at another place.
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
    let mut last = String::new();
    for _ in 0..tries {
        match answered(hub, reading(), &ask).await {
            Ok(reply) => return reply,
            Err(e) => last = single_line(&format!("{e:#}"), REFUSAL),
        }
    }
    Reply::refused(format!(
        "no outcome after {tries} tries: {last}. Ask again under the id {}",
        ask.request
    ))
}

async fn answered(hub: &dyn Hub, reading: Reading, ask: &Move) -> Result<Reply> {
    if let Some(before) = hub.doc_get(&answer_key(&ask.request)).await? {
        let reply = match before.value["refused"].as_str() {
            Some(why) => Reply::refused(why),
            None => Reply::value(json!({"number":before.value["number"]})),
        };
        return Ok(Reply {
            repeated: true,
            ..reply
        });
    }
    match serve_at(hub, reading, ask).await? {
        Ok((number, repeated)) => {
            let value = json!({"number":number});
            keep(hub, &ask.request, value.clone()).await?;
            Ok(Reply {
                repeated,
                ..Reply::value(value)
            })
        }
        Err(why) => {
            let why = single_line(&why, REFUSAL);
            keep(hub, &ask.request, json!({"refused":why})).await?;
            Ok(Reply::refused(why))
        }
    }
}

/// The number of the place where the role serves for this ask, and whether it was taken
/// before. Or why it is not.
async fn serve_at(
    hub: &dyn Hub,
    reading: Reading,
    ask: &Move,
) -> Result<Result<(u64, bool), String>> {
    let facts = Facts::read(hub, reading).await?;
    let Some(row) = facts.roles.of(&ask.seat) else {
        return Ok(Err(no_role(&ask.seat)));
    };
    let mut at = current(hub, &facts, row).await?;
    let mine = |a: &Asked| a.request == ask.request;
    if at.0.asked.as_ref().is_some_and(mine) {
        return Ok(Ok((at.0.number, true)));
    }
    let spots = facts.spots(row)?;
    let now = facts.now(&spots);
    let (account, model) = (&ask.account, &ask.model);
    let Some(to) = now.find(account, model) else {
        return Ok(Err(no_place(&spots, &ask.seat, account, model)));
    };
    let there = &spots[to];
    if !there.open() {
        return Ok(Err(format!("it has no room: {}", there.lacks())));
    }
    if !there.over(now.margins.leave_pct) {
        return Ok(Err(format!("it is near its stop: {}", there.figures())));
    }
    at = follow(hub, &facts, at, &now, true).await?;
    if let Some(pin) = &at.0.pin {
        return Ok(Err(format!(
            "{} is pinned to {} ({}) by {}",
            ask.seat, pin.account, pin.model, pin.by
        )));
    }
    let mut next = at.0.clone();
    if next.place.is(account, model) {
        next.stays("asked", &ask.reason, &ask.request, now.rules);
    } else {
        next = next.moved(&now, to, "asked", &ask.reason, false);
        next.request = Some(ask.request.clone());
    }
    next.asked = Some(Asked {
        request: ask.request.clone(),
        at: utc_stamp(hub.clock().now()),
        reason: ask.reason.clone(),
    });
    let number = next.number;
    at = store(hub, Some(&at), next).await?;
    said(tell(hub, &facts.rules, at).await);
    Ok(Ok((number, false)))
}
