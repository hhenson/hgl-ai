//! A seat's gate, asked of the coordinator (hgl-ai#2471).
//!
//! A seat holds no forge credential (the owner, 2026-12-19, hgl-ai#2471): on a Seatbelt
//! host the profile does not let it read one, and none is put where it can. `hgl-ai build
//! gate` in a seat is a request to the coordinator, which reads the forge with its own
//! credential, starts the gate's builds as `build gate` does and answers with
//! the build ids and verdicts as they stand.
//!
//! The request has the shape v3 gives one (contracts/README.md, `req.<unit>.<name>`): an
//! id the asker picks, kept until the unit has answered it, and an answer on a key of its
//! own that only the unit writes, found again by asking again under the id.
//!
//! - `HGL_STATE/gate.ask.<seat>.<id>` is the [`Ask`]: a repository and a pull request.
//! - `HGL_STATE/gate.ans.<seat>.<id>` is the [`Answer`]: a [`Round`], or why there is none.
//!   Only the coordinator writes these keys, once (create, never replace). A restart
//!   between the answer and anything after it finds the answer and asks nothing again
//!   (PC-10). Two coordinators may look at once: the second create is refused, and the
//!   builds are asked once whoever asks ([`super::GateBuilds`] keeps one dispatch intent
//!   for a head, `main` and recipe) (PC-11).
//! - The seat reads its answer and deletes its ask: that is its acknowledgement. A look
//!   deletes each answer whose ask is gone, and each ask older than [`KEEP`].
//!
//! Notes are not used: a note to a seat starts a turn, and one to the controller starts
//! an agent's.

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{check_build_id, check_repo, may_receive_receipts, new_build_id};
use hgl_ai_proto::{GATE_ANSWER_PREFIX, GATE_ASK_PREFIX, Seat};
use serde::{Deserialize, Serialize};

use super::VerdictState;
use crate::{Error, Result, invalid};

/// The version of [`Ask`] and [`Answer`].
pub const VERSION: u32 = 1;
/// An ask or an answer is refused beyond this many bytes.
const MAX_BYTES: usize = 256 * 1024;
/// What an answer says of an error, after redaction.
const REASON_MAX: usize = 400;
/// An ask, an answer and a key left behind are swept this long after their write.
pub const KEEP: i64 = 3600;
/// The seat gives up on the coordinator after this long with no answer (the builds a
/// later ask finds go on). A watchdog, not an expected wait.
pub const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// A seat's request: the verdicts of one pull request's gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    pub v: u32,
    pub repo: String,
    pub pr: u64,
}

/// One pull request's rows of the gate: what `build gate` prints under its title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub title: String,
    pub states: Vec<(String, VerdictState)>,
}

/// One look at a gate, as `build gate` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Round {
    /// Lines to print before the rows.
    pub lines: String,
    pub rows: Vec<Row>,
    /// Why the queue stopped, if it did.
    pub stopped: Option<String>,
    /// The coordinator can refresh pins or refill builds on a later look.
    pub awaiting_refill: bool,
    /// The landing order the coordinator projected, for the message of a refresh that
    /// does not come (hgl-ai#2463).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<u64>,
}

/// The coordinator's answer: a round, or the reason there is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<Round>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

impl Answer {
    fn of(round: Round) -> Self {
        Self {
            v: VERSION,
            round: Some(round),
            refused: None,
        }
    }

    fn refusing(why: &str) -> Self {
        Self {
            v: VERSION,
            round: None,
            refused: Some(hgl_ai_proto::redact::single_line(why, REASON_MAX)),
        }
    }
}

/// `HGL_STATE` key of a seat's ask.
pub fn ask_key(seat: &Seat, id: &str) -> String {
    format!("{GATE_ASK_PREFIX}{seat}.{id}")
}

/// `HGL_STATE` key of the answer to a seat's ask.
pub fn answer_key(seat: &Seat, id: &str) -> String {
    format!("{GATE_ANSWER_PREFIX}{seat}.{id}")
}

/// The seat and the id of an ask key, if it is one.
fn parsed(key: &str) -> Option<(Seat, String)> {
    let rest = key.strip_prefix(GATE_ASK_PREFIX)?;
    let (seat, id) = rest.split_once('.')?;
    check_build_id(id).ok()?;
    Some((Seat::new(seat).ok()?, id.to_owned()))
}

/// Ask the coordinator for the gate of `repo#pr` and read its answer, giving up at
/// `until` (one deadline for the whole wait, whatever changes on the way). The ask is
/// deleted once its answer is read, or when this gives up. The coordinator not answering
/// is [`Error::Locked`], which the command reports as not ready (exit 3).
pub async fn ask(
    bus: &Bus,
    seat: &Seat,
    repo: &str,
    pr: u64,
    until: tokio::time::Instant,
) -> Result<Round> {
    check_repo(repo).map_err(|e| invalid(e.to_string()))?;
    let id = new_build_id();
    let (asked, answered) = (ask_key(seat, &id), answer_key(seat, &id));
    let body = serde_json::to_string(&Ask {
        v: VERSION,
        repo: repo.to_owned(),
        pr,
    })
    .expect("an ask encodes");
    // Watch before asking, then read: an answer cannot fall between the two.
    let mut watch = bus.state_watch(&[&answered]).await?;
    bus.state_create(&asked, &body).await?;
    let found = loop {
        if let Some(entry) = bus.state_get(&answered).await? {
            break entry.value;
        }
        match tokio::time::timeout_at(until, watch.next()).await {
            Err(_) => {
                let _ = bus.state_del(&asked).await;
                return Err(Error::Locked(format!(
                    "the coordinator has not answered the gate ask {id}; is `gh coord run` up? \
                     Ask the controller to run the gate"
                )));
            }
            Ok(None) => return Err(BusError::Nats("the answer watch ended".into()).into()),
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(Some(Ok(_))) => {}
        }
    };
    // The acknowledgement: a sweep deletes the answer once the ask is gone. A seat never
    // writes an answer key, so only the ask is its to delete; best effort, as a sweep
    // deletes an ask after [`KEEP`] as well.
    let _ = bus.state_del(&asked).await;
    let answer = decode::<Answer>(&found).map_err(|e| invalid(format!("the answer: {e}")))?;
    match (answer.v == VERSION, answer.round, answer.refused) {
        (true, Some(round), None) => Ok(round),
        (true, None, Some(why)) => Err(invalid(format!("the coordinator refused: {why}"))),
        _ => Err(invalid("the answer is not one this command reads")),
    }
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, String> {
    if text.len() > MAX_BYTES {
        return Err("too large".into());
    }
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// What the coordinator needs to answer: the gate of one pull request.
#[allow(async_fn_in_trait)]
pub trait Gate {
    async fn round(&self, bus: &Bus, seat: &Seat, ask: &Ask) -> Result<Round>;
}

/// A key or a value that no answer can mend: a key the hub holds that is no valid state
/// key, or bytes that are no UTF-8. Anything else (the hub failing) is not poison.
fn poison(e: &BusError) -> bool {
    matches!(e, BusError::Undecodable { .. } | BusError::Proto(_))
}

/// The answer to an ask that is valid as read, or why there is none. What no ask may name
/// is refused here, before the gate sees it.
fn vetted(seat: &Seat, text: &str) -> std::result::Result<Ask, String> {
    if !may_receive_receipts(seat) {
        return Err(format!("{seat} is no seat"));
    }
    let ask = decode::<Ask>(text).map_err(|e| format!("the ask is unreadable: {e}"))?;
    if ask.v != VERSION {
        return Err("the ask is of a version unknown here".into());
    }
    check_repo(&ask.repo).map_err(|e| e.to_string())?;
    if ask.pr == 0 {
        return Err("the ask names no pull request".into());
    }
    Ok(ask)
}

/// One look: answer each ask not yet answered, then [`sweep`] at `now` (Unix seconds).
/// Returns the asks it answered. A bus failure ends the look and the ask stays for the
/// next; an ask or a key that can never be read is refused or dropped and the look goes
/// on (one poison key never stops the others); any other error from the gate is the
/// answer.
pub async fn look(bus: &Bus, ports: &impl Gate, now: i64) -> Result<usize> {
    let mut answered = 0;
    for key in bus.state_keys(GATE_ASK_PREFIX).await? {
        let Some((seat, id)) = parsed(&key) else {
            // Not a key an ask can have; the hub may refuse to delete it as well.
            tracing::warn!("a gate ask key is no ask: {}", key.escape_debug());
            if hgl_ai_proto::check_state_key(&key).is_ok() {
                bus.state_del(&key).await?;
            }
            continue;
        };
        let entry = match bus.state_get(&key).await {
            Ok(Some(entry)) => entry,
            Ok(None) => continue,
            Err(e) if poison(&e) => {
                tracing::warn!("a gate ask is unreadable; dropped: {e}");
                bus.state_del(&key).await?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if now - entry.created > KEEP {
            continue;
        }
        let reply = answer_key(&seat, &id);
        if bus.state_exists(&reply).await? {
            // Answered; the seat deletes its ask once it has read the answer.
            continue;
        }
        let answer = match vetted(&seat, &entry.value) {
            Err(why) => Answer::refusing(&why),
            Ok(ask) => match ports.round(bus, &seat, &ask).await {
                Ok(round) => Answer::of(round),
                Err(Error::Bus(e)) => return Err(Error::Bus(e)),
                Err(e) => Answer::refusing(&e.to_string()),
            },
        };
        let text = serde_json::to_string(&answer).expect("an answer encodes");
        match bus.state_create(&reply, &text).await {
            Ok(_) => answered += 1,
            // Another coordinator answered first.
            Err(BusError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    sweep(bus, now).await?;
    Ok(answered)
}

/// Delete at `now` (Unix seconds) each ask older than [`KEEP`], whoever it is from, and
/// each answer whose ask is gone (its seat has read it, or gave up). The coordinator's
/// periodic round calls it, so nothing outlives [`KEEP`] while no one asks.
pub async fn sweep(bus: &Bus, now: i64) -> Result<()> {
    for key in bus.state_keys(GATE_ASK_PREFIX).await? {
        if hgl_ai_proto::check_state_key(&key).is_err() {
            continue;
        }
        match bus.state_get(&key).await {
            Ok(Some(entry)) if now - entry.created > KEEP => bus.state_del(&key).await?,
            Ok(_) => {}
            Err(e) if poison(&e) => bus.state_del(&key).await?,
            Err(e) => return Err(e.into()),
        }
    }
    for key in bus.state_keys(GATE_ANSWER_PREFIX).await? {
        let ask = key.replacen(GATE_ANSWER_PREFIX, GATE_ASK_PREFIX, 1);
        if hgl_ai_proto::check_state_key(&key).is_ok() && !bus.state_exists(&ask).await? {
            bus.state_del(&key).await?;
        }
    }
    Ok(())
}

/// Answer asks as they come, until the bus fails: each look follows a change to an ask
/// key, and the first looks at the asks already there (the watch is open before it). An
/// error ends it; the coordinator that runs it stops with the hub it cannot reach.
pub async fn serve(bus: &Bus, ports: &impl Gate) -> Result<()> {
    let mut watch = bus.state_watch(&[&format!("{GATE_ASK_PREFIX}>")]).await?;
    loop {
        look(bus, ports, chrono::Utc::now().timestamp()).await?;
        match watch.next().await {
            None => return Err(BusError::Nats("the ask watch ended".into()).into()),
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(_)) => {}
        }
    }
}
