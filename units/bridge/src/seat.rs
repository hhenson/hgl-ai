//! A seat as this unit keys it: a control seat by its bare name, a worker or a
//! topic by its seat-parts key. Only a key holds a dot, so the two never meet.
use super::*;
use kit::hub::Seat;
use sha2::{Digest, Sha256};

pub(super) const SEATS: &str = "doc.bridge.seat.";

pub(super) fn is_bound(name: &str) -> bool {
    name.contains('.')
}

pub(super) fn parts(name: &str) -> Result<Seat> {
    let seat = if is_bound(name) {
        Seat::from_key(name).map_err(anyhow::Error::msg)?
    } else {
        Seat::Control { name: name.into() }
    };
    seat.check().map_err(anyhow::Error::msg)?;
    Ok(seat)
}

pub(super) fn key(seat: &Seat) -> Result<String> {
    match seat {
        Seat::Control { name } => Ok(name.clone()),
        _ => seat.key().map_err(anyhow::Error::msg),
    }
}

pub(super) fn document(name: &str) -> String {
    let prefix = if is_bound(name) {
        SEATS
    } else {
        dispatch::CONTROL
    };
    format!("{prefix}{name}")
}

pub(super) fn name_of(document: &str) -> &str {
    document
        .strip_prefix(dispatch::CONTROL)
        .or_else(|| document.strip_prefix(SEATS))
        .unwrap_or(document)
}

/// A file name for local state. A key can be longer than a file name may be.
pub(super) fn file(name: &str) -> String {
    if name.len() <= 128 {
        name.into()
    } else {
        format!("seat-{}", hex::encode(Sha256::digest(name)))
    }
}

/// The name of the lock file that says which bridge of this host acts for the seat. A
/// topic goes by its control seat's.
pub(super) fn lock(seat: &Seat) -> Result<String> {
    Ok(match seat {
        Seat::Control { name } | Seat::Topic { name, .. } => name.clone(),
        Seat::Worker { .. } => file(&key(seat)?),
    })
}

/// A seat's document that cannot be read: the contract or this bridge's own reader
/// refuses it. It holds that seat alone, and only the operator's way rewrites it. One
/// whose turn has another message under its id on the hub holds its seat the same way.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Unread {
    pub name: String,
    /// None where the hub's value is no JSON, which the way does not take.
    at: Option<Revision>,
    why: &'static str,
    /// The turn that the hub has another message of.
    turn: Option<String>,
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", document(&self.name))?;
        if let Some(turn) = &self.turn {
            return write!(f, " keeps the turn {turn}: {}", self.why);
        }
        if let Some(at) = self.at {
            write!(f, " at revision {}", at.0)?;
        }
        write!(f, " cannot be read: {}", self.why)
    }
}

impl std::error::Error for Unread {}

impl Unread {
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref()
    }

    /// The hub's error on a read of `document`, as one of these where it is.
    pub fn undecoded(document: &str, error: kit::HubError) -> anyhow::Error {
        if !matches!(error, kit::HubError::Invalid(_)) {
            return error.into();
        }
        let unread = Self {
            name: name_of(document).to_owned(),
            at: None,
            why: "it is no JSON",
            turn: None,
        };
        unread.into()
    }

    /// The hub's message under the id `turn` is not the start of that turn of `seat`.
    pub fn conflict(seat: &Value, turn: &str) -> Result<anyhow::Error> {
        let unread = Self {
            name: key(&serde_json::from_value(seat.clone())?)?,
            at: None,
            why: "the message that the hub has under its id is not its start",
            turn: Some(turn.to_owned()),
        };
        Ok(unread.into())
    }

    /// Whether it is of a turn, and not of the document ([`Self::conflict`]).
    pub fn conflicts(&self) -> bool {
        self.turn.is_some()
    }

    /// The command that rewrites the document, on `host`.
    fn way(&self, host: &str) -> String {
        if let Some(turn) = &self.turn {
            return format!("no way ends the turn {turn} while the hub has that message");
        }
        let Some(at) = self.at else {
            return format!("no way takes {}, as it is no JSON", document(&self.name));
        };
        let key = parts(&self.name).ok().and_then(|seat| seat.key().ok());
        let key = key.unwrap_or_else(|| self.name.clone());
        format!(
            "`hgl-ai bridge override seat renew {key} --at {} --host {host} --reason TEXT`",
            at.0
        )
    }
}

/// Whether the document `value` of the seat `name` can be read. The error is an
/// [`Unread`].
pub(super) fn check(bus: &Bus, name: &str, at: Option<Revision>, value: &Value) -> Result<()> {
    let stateable = || {
        if is_bound(name) {
            work::readable(bus, value)
        } else {
            completion::readable(bus, value)
        }
    };
    let why = if bus.check("doc.bridge.seat.v3", value).is_err() {
        "it is not by its contract"
    } else if !parts(name).is_ok_and(|seat| value["seat"] == json!(seat)) {
        "it is of another seat"
    } else if !events::pending(value)
        .is_ok_and(|events| events.iter().all(|e| requests::is_sender(&e.sender)))
    {
        "one of its events is malformed"
    } else if !stateable() {
        "one of its turns cannot be stated"
    } else if !is_bound(name) && !topics::own(name, value) {
        "one of its topics is not its own"
    } else if !is_bound(name) && !requests::readable(bus, name, value) {
        "one of its requests cannot be sent"
    } else {
        return Ok(());
    };
    let name = name.to_owned();
    let turn = None;
    Err(Unread {
        name,
        at,
        why,
        turn,
    }
    .into())
}

/// Read the live document of a worker or a topic into its record. One that is not
/// there can be read.
pub(super) async fn read(bus: &Bus, doc: &mut Record) -> Result<()> {
    doc.reload(bus).await?;
    match doc.revision {
        Some(at) => check(bus, name_of(&doc.name), Some(at), &doc.value),
        None => Ok(()),
    }
}

/// The error of a step of the control seat `name`, or, where its live document cannot
/// be read, that: a write on a document that somebody made unreadable is a lost
/// comparison. A lease that another host has is in a document that can be read.
pub(super) async fn cause(bus: &Bus, name: &str, error: anyhow::Error) -> anyhow::Error {
    if Unread::of(&error).is_some() || outage::away(&error) {
        return error;
    }
    match read(bus, &mut Record::unknown(name)).await {
        Err(unread) if Unread::of(&unread).is_some() => unread,
        _ => error,
    }
}

/// For health: the seats that their documents hold, each with its way out.
pub(super) fn health(unread: &[Unread], host: &str) -> kit::Check {
    const NAME: &str = "seat-documents";
    if unread.is_empty() {
        return kit::Check::ok(NAME, "none holds its seat");
    }
    let rows = unread.iter().map(|u| format!("{} is held: {u}", u.name));
    let ways = unread.iter().map(|u| u.way(host));
    kit::Check::warn(
        NAME,
        rows.collect::<Vec<_>>().join("; "),
        ways.collect::<Vec<_>>().join("; "),
    )
}

/// The account and model of a worker's or a topic's binding.
#[derive(Clone, PartialEq, serde::Serialize, Deserialize)]
pub(super) struct Login {
    pub account: String,
    pub model: String,
}

impl Login {
    pub fn of(name: &str, binding: &Value) -> Option<Self> {
        if !is_bound(name) {
            return None;
        }
        Some(Self {
            account: binding["account"].as_str()?.into(),
            model: binding["model"].as_str()?.into(),
        })
    }
}

/// Stamp whose role sent the message. Nothing here comes from the role.
pub(super) fn stamp(draft: Draft, name: &str, role: &str, login: Option<&Login>) -> Result<Draft> {
    if !is_bound(name) {
        return Ok(draft.from_seat(name, role));
    }
    let draft = draft.from_parts(parts(name)?, role);
    Ok(match login {
        Some(l) => draft.binding(&l.account, &l.model),
        None => draft,
    })
}

/// v2's roles, by the role in a worker's name.
pub(super) fn role(worker: &str) -> &'static str {
    match worker {
        "impl" => "implementor",
        "debug" => "debugger",
        "test" => "test-writer",
        "pin" => "pin-updater",
        _ => "reviewer",
    }
}

/// The tree that a worker's turns use: the task's, or its debug or test tree.
pub(super) fn tree(seat: &Seat, host: &str) -> Option<String> {
    let Seat::Worker { role, repo, issue } = seat else {
        return None;
    };
    let tree = task_tree(&json!({"repo":repo,"issue":issue}), host)?;
    Some(match role.as_str() {
        "debug" | "test" => format!("{tree}={role}"),
        _ => tree,
    })
}

/// The task's own tree, as roles names its claim.
pub(super) fn task_tree(task: &Value, host: &str) -> Option<String> {
    let (repo, issue) = (task["repo"].as_str()?, task["issue"].as_u64()?);
    Some(format!("{host}={repo}={issue}"))
}

/// The worker that writes `task`.
#[cfg(test)]
pub(super) fn author(task: &Value) -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: task["repo"].as_str().unwrap().into(),
        issue: task["issue"].as_u64().unwrap(),
    }
}

pub(super) fn task(seat: &Seat) -> Value {
    match seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => {
            json!({"repo":repo,"issue":issue})
        }
        Seat::Control { .. } => Value::Null,
    }
}
